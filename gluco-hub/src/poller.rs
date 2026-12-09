// SPDX-License-Identifier: AGPL-3.0-or-later

//! Single-source poll loop, per-sink fan-out and the liveness heartbeat.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gluco_hub_core::{Reading, ReadingCache, Source};
use tracing::{error, info, warn};

use crate::api;
use crate::metrics;
use crate::poll_status;
use crate::sink_router;

/// Touch the liveness heartbeat file. Called after every poll iteration
/// (success, fetch error, AND timeout) so liveness reflects "the polling
/// task is alive and ticking", not "LLU is reachable". Atomic write via
/// `tempfile::NamedTempFile::persist` so a reader (the HA Supervisor
/// healthcheck script via `stat -c %Y`) never sees a half-written file.
/// Failure to write is logged but does not stop the loop — heartbeat is
/// observability, not a correctness requirement of the poller itself.
fn write_heartbeat(path: &std::path::Path) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "heartbeat path has no parent",
        )
    })?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(tmp, "{now}")?;
    tmp.persist(path).map_err(std::io::Error::other)?;
    Ok(())
}

/// Drive a single source: poll on `interval`, update `cache`, push to
/// `sinks`, and touch the heartbeat file. Errors are logged; the loop
/// never exits except via process shutdown.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn poll_loop_single(
    name: String,
    source: Arc<dyn Source>,
    cache: Option<ReadingCache>,
    sinks: Vec<Arc<sink_router::SinkRouter>>,
    interval: Duration,
    heartbeat_path: Option<PathBuf>,
    poll_status_tx: std::sync::Arc<tokio::sync::watch::Sender<poll_status::PollStatus>>,
    clock_sink: api::ClockSink,
) {
    // Select by configured poller name: the mock fixture's ID is "mock"
    // while its poller is named "default". Watermarks still use the source ID.
    let sinks: Vec<_> = sinks
        .into_iter()
        .filter(|sink| sink.accepts_source(&name))
        .collect();
    let source_id = source.id().as_str().to_string();
    let sink_timeout = sink_push_timeout(interval);
    let poll_interval_secs = interval.as_secs();
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Track across iterations so partial updates preserve previous values.
    // `last_successful_reading_at` stays `None` until the first successful
    // fetch; `last_poll_attempt_at` is set unconditionally each iteration.
    // `last_poll_failed_at` is set on error/timeout and cleared on success so
    // `llu.connected` reflects the most recent poll outcome.
    let mut last_poll_attempt_at;
    let mut last_successful_reading_at = None;
    let mut last_poll_failed_at = None;

    // Previous glucose value (mg/dL), retained across iterations so the Clock
    // View SSE event can carry a delta. The single-slot `ReadingCache` keeps
    // no history, so this is the only place a delta can be derived.
    let mut prev_glucose_mgdl: Option<f64> = None;

    loop {
        ticker.tick().await;

        // Record attempt timestamp before the fetch.
        last_poll_attempt_at = Some(gluco_hub_core::Timestamp::now());

        let fetch_result = tokio::time::timeout(sink_timeout, source.fetch_latest()).await;
        match fetch_result {
            Err(_elapsed) => {
                ::metrics::counter!(
                    metrics::COUNTER_FETCH_ERRORS,
                    "error_code" => "TIMEOUT",
                )
                .increment(1);
                warn!(
                    source = %name,
                    source_id = %source_id,
                    timeout_secs = sink_timeout.as_secs(),
                    "source fetch timed out",
                );
                last_poll_failed_at = Some(gluco_hub_core::Timestamp::now());
            }
            Ok(Err(e)) => {
                ::metrics::counter!(
                    metrics::COUNTER_FETCH_ERRORS,
                    "error_code" => e.error_code(),
                )
                .increment(1);
                error!(
                    source = %name,
                    error_code = e.error_code(),
                    source_id = %source_id,
                    "source fetch failed",
                );
                last_poll_failed_at = Some(gluco_hub_core::Timestamp::now());
            }
            Ok(Ok(batch)) => {
                let count = batch.len();
                ::metrics::counter!(
                    metrics::COUNTER_FETCH_SUCCESS,
                    "source_id" => source_id.clone(),
                )
                .increment(1);
                let newest = cache.as_ref().and_then(|cache| {
                    if batch.is_empty() {
                        return None;
                    }
                    cache.update(&batch);
                    ::metrics::counter!(metrics::COUNTER_CACHE_UPDATES).increment(1);
                    cache.latest()
                });
                info!(count, "source fetched");

                // Only advance last_successful_reading_at when the batch
                // was non-empty — an empty Ok(vec![]) means the source
                // responded but had no measurements to report.
                if !batch.is_empty() {
                    last_successful_reading_at = Some(gluco_hub_core::Timestamp::now());
                    // Clear the failure flag so llu.connected recovers
                    // after transient errors.
                    last_poll_failed_at = None;
                }

                // Publish the newest reading to Clock View SSE subscribers.
                // The delta is computed against the previous iteration's value
                // (the cache holds a single slot, so it has no history). The
                // broadcast event uses the Clock View defaults (mg/dL, lo=70,
                // hi=180); the client re-zones against its own CLOCK_CONFIG and
                // `/clock/state` re-derives the zone from query params.
                if let Some(latest) = newest.as_ref() {
                    let value_mgdl = latest.glucose.get();
                    let event = api::build_reading_event(
                        value_mgdl,
                        latest.trend,
                        latest.timestamp.unix_millis(),
                        prev_glucose_mgdl,
                        "mgdl",
                        70.0,
                        180.0,
                    );
                    // Publish to Clock View: broadcast the SSE event AND append
                    // to the bounded sparkline history, so the live value and
                    // the chart share one source of truth. No subscribers is an
                    // expected, harmless case (channel held open by AppState).
                    clock_sink.publish(event);
                    prev_glucose_mgdl = Some(value_mgdl);
                }

                if !sinks.is_empty() {
                    fan_out_to_sinks(&sinks, &source_id, &batch, sink_timeout).await;
                }
            }
        }

        // `tokio::time::Interval` does not expose the next deadline directly.
        // Use the configured interval as the best-effort estimate; the HTTP
        // handler interprets this as "approximately when the next poll fires".
        let next_poll_in_secs = poll_interval_secs;

        // Publish updated poll status. Errors are ignored — if all
        // receivers have been dropped the write channel is logically closed,
        // but that shouldn't happen in normal operation.
        if cache.is_some() {
            let _ = poll_status_tx.send(poll_status::PollStatus {
                last_poll_attempt_at,
                last_successful_reading_at,
                last_poll_failed_at,
                next_poll_in_secs,
                poll_interval_secs,
            });
        }

        if let Some(path) = heartbeat_path.as_deref()
            && let Err(e) = write_heartbeat(path)
        {
            warn!(
                heartbeat_path = %path.display(),
                error = %e,
                "heartbeat write failed (non-fatal)",
            );
        }
    }
}

/// Per-sink push timeout: never longer than the poll interval, capped
/// at 20 s so a stuck sink can't starve the next tick.
pub(crate) fn sink_push_timeout(interval: Duration) -> Duration {
    interval.min(Duration::from_secs(20))
}

/// Push `batch` to every sink concurrently, with a per-sink timeout.
/// Routing is delegated to `SinkRouter::push_filtered` so each sink only
/// sees readings strictly newer than its watermark — see
/// `sink_router::SinkRouter` for the backfill / recovery semantics.
/// Errors are logged + counted; a failing sink never propagates and never
/// blocks the next poll tick.
pub(crate) async fn fan_out_to_sinks(
    sinks: &[Arc<sink_router::SinkRouter>],
    source_id: &str,
    batch: &[Reading],
    timeout: Duration,
) {
    use futures::future::join_all;

    let pushes = sinks.iter().map(|router| {
        let router = Arc::clone(router);
        let batch_owned: Vec<Reading> = batch.to_vec();
        async move {
            let name = router.name();
            let push = router.push_filtered(source_id, &batch_owned);
            // A durable sink must observe the timeout before this task returns.
            let result = if router.persists_timeouts() {
                Ok(push.await)
            } else {
                tokio::time::timeout(timeout, push).await
            };
            match result {
                Ok((outcome, Ok(()))) => {
                    if outcome.filtered > 0 {
                        ::metrics::counter!(
                            metrics::COUNTER_SINK_FILTERED,
                            "sink" => name,
                        )
                        .increment(outcome.filtered as u64);
                    }
                    if outcome.replayed > 0 {
                        ::metrics::counter!(
                            metrics::COUNTER_SINK_REPLAYED,
                            "sink" => name,
                        )
                        .increment(outcome.replayed as u64);
                    }
                    if outcome.pushed > 0 {
                        ::metrics::counter!(
                            metrics::COUNTER_SINK_SUCCESS,
                            "sink" => name,
                        )
                        .increment(1);
                    }
                }
                Ok((outcome, Err(e))) => {
                    if outcome.filtered > 0 {
                        ::metrics::counter!(
                            metrics::COUNTER_SINK_FILTERED,
                            "sink" => name,
                        )
                        .increment(outcome.filtered as u64);
                    }
                    let code = extract_error_code(&format!("{e}"));
                    ::metrics::counter!(
                        metrics::COUNTER_SINK_ERRORS,
                        "sink" => name,
                        "error_code" => code.clone(),
                    )
                    .increment(1);
                    warn!(
                        sink = name,
                        error_code = %code,
                        "sink push failed",
                    );
                }
                Err(_elapsed) => {
                    ::metrics::counter!(
                        metrics::COUNTER_SINK_ERRORS,
                        "sink" => name,
                        "error_code" => "TIMEOUT",
                    )
                    .increment(1);
                    warn!(
                        sink = name,
                        timeout_secs = timeout.as_secs(),
                        "sink push timed out"
                    );
                }
            }
        }
    });
    join_all(pushes).await;
}

/// Extract a `[CODE]` prefix from an error's `Display` representation.
/// Returns `"UNKNOWN"` when the message is not in our `[XXNNN] ...` shape
/// — that's defensive: a future variant without a code shouldn't crash.
fn extract_error_code(message: &str) -> String {
    if let Some(rest) = message.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        return rest[..end].to_string();
    }
    "UNKNOWN".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dlq;
    use gluco_hub_core::Sink;
    use gluco_hub_core::Timestamp;
    use gluco_hub_core::{CoreError, GlucoseMgDl, PatientId, Reading, SourceId, Trend};
    use std::sync::Mutex as StdMutex;

    /// Test sink that records every push and can be set to fail.
    struct RecorderSink {
        name: &'static str,
        calls: Arc<StdMutex<usize>>,
        fail_with: Option<&'static str>,
        delay: Option<Duration>,
    }

    #[async_trait::async_trait]
    impl Sink for RecorderSink {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn push(&self, _: &[Reading]) -> Result<(), CoreError> {
            if let Some(d) = self.delay {
                tokio::time::sleep(d).await;
            }
            *self.calls.lock().expect("calls mutex") += 1;
            if let Some(code) = self.fail_with {
                return Err(CoreError::Sink {
                    message: format!("[{}] simulated failure", code),
                });
            }
            Ok(())
        }
    }

    fn one_reading() -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::from_unix_seconds(1_700_000_000).unwrap(),
            glucose: GlucoseMgDl::new(120.0).unwrap(),
            trend: Trend::Flat,
        }
    }

    #[test]
    fn extract_error_code_handles_known_and_unknown_shapes() {
        assert_eq!(extract_error_code("[NS004] retry me"), "NS004");
        assert_eq!(extract_error_code("CORE004 something"), "UNKNOWN");
        assert_eq!(extract_error_code("[unterminated"), "UNKNOWN");
        assert_eq!(extract_error_code(""), "UNKNOWN");
    }

    fn wrap_router(sink: Arc<dyn Sink>) -> Arc<sink_router::SinkRouter> {
        Arc::new(sink_router::SinkRouter::new(sink))
    }

    #[tokio::test]
    async fn fan_out_calls_every_sink_on_success() {
        let calls_a = Arc::new(StdMutex::new(0));
        let calls_b = Arc::new(StdMutex::new(0));
        let sinks: Vec<Arc<sink_router::SinkRouter>> = vec![
            wrap_router(Arc::new(RecorderSink {
                name: "a",
                calls: calls_a.clone(),
                fail_with: None,
                delay: None,
            })),
            wrap_router(Arc::new(RecorderSink {
                name: "b",
                calls: calls_b.clone(),
                fail_with: None,
                delay: None,
            })),
        ];
        fan_out_to_sinks(&sinks, "llu", &[one_reading()], Duration::from_secs(5)).await;
        assert_eq!(*calls_a.lock().unwrap(), 1);
        assert_eq!(*calls_b.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn fan_out_isolates_sink_failures() {
        let calls_ok = Arc::new(StdMutex::new(0));
        let calls_bad = Arc::new(StdMutex::new(0));
        let sinks: Vec<Arc<sink_router::SinkRouter>> = vec![
            wrap_router(Arc::new(RecorderSink {
                name: "good",
                calls: calls_ok.clone(),
                fail_with: None,
                delay: None,
            })),
            wrap_router(Arc::new(RecorderSink {
                name: "bad",
                calls: calls_bad.clone(),
                fail_with: Some("NS004"),
                delay: None,
            })),
        ];
        // The function returns `()`; failures are absorbed.
        fan_out_to_sinks(&sinks, "llu", &[one_reading()], Duration::from_secs(5)).await;
        assert_eq!(*calls_ok.lock().unwrap(), 1);
        assert_eq!(*calls_bad.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn fan_out_times_out_slow_sink_without_blocking_others() {
        let calls_fast = Arc::new(StdMutex::new(0));
        let calls_slow = Arc::new(StdMutex::new(0));
        let sinks: Vec<Arc<sink_router::SinkRouter>> = vec![
            wrap_router(Arc::new(RecorderSink {
                name: "fast",
                calls: calls_fast.clone(),
                fail_with: None,
                delay: None,
            })),
            wrap_router(Arc::new(RecorderSink {
                name: "slow",
                calls: calls_slow.clone(),
                fail_with: None,
                delay: Some(Duration::from_secs(5)),
            })),
        ];
        let started = std::time::Instant::now();
        fan_out_to_sinks(&sinks, "llu", &[one_reading()], Duration::from_millis(50)).await;
        // Total wall time bounded by the timeout, not by the slow sink.
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(*calls_fast.lock().unwrap(), 1);
        // The slow sink never finished its body before the timeout fired,
        // so its `calls` counter was not incremented.
        assert_eq!(*calls_slow.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn fan_out_persists_a_timed_out_batch_for_restart() {
        let directory = tempfile::tempdir().unwrap();
        let calls = Arc::new(StdMutex::new(0));
        let slow_sink = Arc::new(RecorderSink {
            name: "test-sink",
            calls: calls.clone(),
            fail_with: None,
            delay: Some(Duration::from_secs(5)),
        });
        let deadline = Duration::from_millis(20);
        let queue = dlq::DlqSink::open(slow_sink, directory.path(), 50)
            .unwrap()
            .with_delivery_timeout(deadline);
        let router = sink_router::SinkRouter::new(Arc::new(queue)).with_persisted_timeouts();
        fan_out_to_sinks(&[Arc::new(router)], "llu", &[one_reading()], deadline).await;
        assert_eq!(*calls.lock().unwrap(), 0);
        assert!(directory.path().join("dlq/test-sink.jsonl").is_file());

        let recovered = Arc::new(RecorderSink {
            name: "test-sink",
            calls: calls.clone(),
            fail_with: None,
            delay: None,
        });
        let reopened = dlq::DlqSink::open(recovered, directory.path(), 50).unwrap();
        reopened.push(&[]).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), 1);
        assert!(!directory.path().join("dlq/test-sink.jsonl").exists());
    }

    #[test]
    fn sink_push_timeout_caps_at_20_secs() {
        assert_eq!(
            sink_push_timeout(Duration::from_secs(60)),
            Duration::from_secs(20)
        );
        assert_eq!(
            sink_push_timeout(Duration::from_secs(5)),
            Duration::from_secs(5)
        );
    }

    /// Helper-level liveness test: a fresh write succeeds and the file
    /// content is an ASCII UNIX-seconds value within a couple of seconds
    /// of "now". Atomic-write means no leftover `.tmp*` neighbours.
    #[test]
    fn write_heartbeat_creates_file_with_recent_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".alive");
        write_heartbeat(&path).expect("write");
        let body = std::fs::read_to_string(&path).expect("read");
        let stamp: u64 = body.trim().parse().expect("ascii unix seconds");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(now >= stamp, "clock went backwards in same test?");
        assert!(now - stamp < 5, "stamp too old: now={now} stamp={stamp}");
        // No leftover temp neighbours from `NamedTempFile::persist`.
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != "" && e.path() != path)
            .collect();
        assert!(
            leftovers.is_empty(),
            "unexpected leftover files: {leftovers:?}"
        );
    }

    /// Calling twice in a row overwrites cleanly; the second timestamp
    /// is >= the first (no atomicity glitch leaves stale content).
    #[test]
    fn write_heartbeat_overwrites_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".alive");
        write_heartbeat(&path).unwrap();
        let first: u64 = std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        // sleep 1s so the second timestamp definitely differs in seconds
        std::thread::sleep(Duration::from_millis(1_100));
        write_heartbeat(&path).unwrap();
        let second: u64 = std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(second > first, "second={second} first={first}");
    }

    /// Failing source: each poll iteration must still touch the
    /// heartbeat file, because liveness reports "the polling task is
    /// alive" — not "the upstream API is reachable". HA Supervisor and
    /// docker healthchecks rely on this.
    #[tokio::test]
    async fn heartbeat_is_touched_even_when_source_errors() {
        struct FailingSource {
            id: SourceId,
        }
        #[async_trait::async_trait]
        impl Source for FailingSource {
            fn id(&self) -> &SourceId {
                &self.id
            }
            async fn fetch_latest(&self) -> Result<Vec<Reading>, CoreError> {
                Err(CoreError::Source {
                    message: "[LLU003] simulated".into(),
                })
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let heartbeat = dir.path().join(".alive");
        let source: Arc<dyn Source> = Arc::new(FailingSource {
            id: SourceId::new("llu").unwrap(),
        });
        let cache = ReadingCache::new();
        let (tx, _rx) = tokio::sync::watch::channel(poll_status::PollStatus::default());
        let (clock_tx, _clock_rx) = tokio::sync::broadcast::channel(16);
        let clock_sink = api::ClockSink {
            tx: std::sync::Arc::new(clock_tx),
            history: api::new_history(),
        };
        let handle = tokio::spawn(poll_loop_single(
            "default".to_string(),
            source,
            Some(cache),
            Vec::new(),
            // 10 ms interval => first tick fires almost immediately
            Duration::from_millis(10),
            Some(heartbeat.clone()),
            std::sync::Arc::new(tx),
            clock_sink,
        ));
        // Poll for the file with a generous overall timeout so flaky CI
        // schedulers don't surface as test failures.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if heartbeat.exists() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                handle.abort();
                panic!("heartbeat file never appeared at {}", heartbeat.display());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.abort();
    }
}
