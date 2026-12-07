// SPDX-License-Identifier: AGPL-3.0-or-later

//! Persistent per-sink dead-letter queue (V3).
//!
//! Wraps an inner `Sink` so that failed pushes accumulate on disk and
//! retry automatically on the next successful push, surviving process
//! restarts and arbitrary sink-side outages (beyond LLU's 24 h
//! `graphData` replay window covered by `SinkRouter`).
//!
//! Layering: `SinkRouter (watermark)` → `DlqSink (persistence)` → real
//! sink (NS / MQTT). `SinkRouter` advances its watermark only on a
//! successful `DlqSink::push`, which means the watermark reflects "all
//! readings up to here are confirmed delivered" — including any drained
//! DLQ entries.
//!
//! On-disk format: one JSON-encoded `Reading` per line at
//! `<state_dir>/dlq/<sink>.jsonl` for shared destinations, or
//! `<sink>-source-<hex-configured-name>.jsonl` for selected destinations. Atomic writes via
//! `tempfile::NamedTempFile::persist` so a crash mid-write never
//! corrupts the file. Bounded by `max_entries` — on overflow the oldest
//! readings (lowest timestamps) are evicted and counted in
//! `cgm_dlq_evicted_total`.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use gluco_hub_core::{CoreError, Reading, Sink};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::metrics;

/// Bounds + serialization wrapper for one persisted reading entry.
/// Versioned via `v` so a future schema bump can deserialize old files
/// while reading; for now this is plain `v: 1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DlqEntry {
    v: u8,
    reading: Reading,
}

pub struct DlqSink {
    inner: Arc<dyn Sink>,
    name: &'static str,
    file_path: PathBuf,
    max_entries: usize,
    delivery_timeout: Option<std::time::Duration>,
    /// In-memory queue, locked through delivery and the on-disk update.
    state: Arc<Mutex<Vec<Reading>>>,
    /// Optional shared counter updated after every push so the HTTP
    /// status endpoint can report the current queue depth without
    /// reading metrics. `None` when wired without a status endpoint.
    shared_depth: Option<Arc<AtomicU64>>,
    #[cfg(test)]
    before_queue_update: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl DlqSink {
    /// Open (or create-empty) the DLQ for `inner`. Existing on-disk
    /// entries are loaded into memory so the first `push` already
    /// includes them in the retry attempt.
    pub fn open(
        inner: Arc<dyn Sink>,
        state_dir: &std::path::Path,
        max_entries: usize,
    ) -> std::io::Result<Self> {
        Self::open_with_shared_depth(inner, state_dir, max_entries, None, None)
    }

    /// Like `open`, but also keeps `shared_depth` updated after every push
    /// so the HTTP status endpoint can expose the live queue depth.
    /// A selected source uses its own file; legacy queues have unknown ownership
    /// and are only loaded for shared destinations.
    pub fn open_with_shared_depth(
        inner: Arc<dyn Sink>,
        state_dir: &std::path::Path,
        max_entries: usize,
        shared_depth: Option<Arc<AtomicU64>>,
        source: Option<&gluco_hub_core::SourceId>,
    ) -> std::io::Result<Self> {
        let name = inner.name();
        let dlq_dir = state_dir.join("dlq");
        std::fs::create_dir_all(&dlq_dir)?;
        // Hex encoding keeps arbitrary configured names distinct and path-safe.
        let file_name = match source {
            Some(source) => {
                let encoded: String = source
                    .as_str()
                    .as_bytes()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                format!("{name}-source-{encoded}.jsonl")
            }
            None => format!("{name}.jsonl"),
        };
        let file_path = dlq_dir.join(file_name);

        let queue = if file_path.exists() {
            load_queue(&file_path)?
        } else {
            Vec::new()
        };
        if !queue.is_empty() {
            info!(
                sink = name,
                size = queue.len(),
                path = %file_path.display(),
                "dlq: loaded persisted entries"
            );
        }
        ::metrics::gauge!(metrics::GAUGE_DLQ_SIZE, "sink" => name).set(queue.len() as f64);
        // Initialise shared counter with the loaded queue depth.
        if let Some(ref counter) = shared_depth {
            counter.fetch_add(queue.len() as u64, Ordering::Relaxed);
        }

        Ok(Self {
            inner,
            name,
            file_path,
            max_entries,
            delivery_timeout: None,
            state: Arc::new(Mutex::new(queue)),
            shared_depth,
            #[cfg(test)]
            before_queue_update: std::sync::Mutex::new(None),
        })
    }

    pub fn with_delivery_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.delivery_timeout = Some(timeout);
        self
    }

    /// Visible for tests.
    #[cfg(test)]
    async fn current_size(&self) -> usize {
        self.state.lock().await.len()
    }
}

#[async_trait]
impl Sink for DlqSink {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn push(&self, batch: &[Reading]) -> Result<(), CoreError> {
        let mut guard = Arc::clone(&self.state).lock_owned().await;

        // Merge the queued and new readings, deduplicating by source, patient and timestamp.
        // Pre-merge size lets us emit the right enqueued/evicted counts
        // when the push fails.
        let pre_queue_len = guard.len();
        let merged = merge_dedup(&guard, batch);
        let pre_cap_len = merged.len();
        let (final_set, evicted) = enforce_cap(merged, self.max_entries);

        if evicted > 0 {
            warn!(
                sink = self.name,
                evicted,
                cap = self.max_entries,
                "dlq: cap exceeded, evicted oldest entries"
            );
            ::metrics::counter!(metrics::COUNTER_DLQ_EVICTED, "sink" => self.name)
                .increment(evicted as u64);
        }

        let push_result = if final_set.is_empty() {
            Ok(())
        } else {
            let push = self.inner.push(&final_set);
            if let Some(timeout) = self.delivery_timeout {
                tokio::time::timeout(timeout, push)
                    .await
                    .unwrap_or_else(|_| {
                        Err(CoreError::Sink {
                            message: "[TIMEOUT] sink delivery timed out".into(),
                        })
                    })
            } else {
                push.await
            }
        };

        let file_path = self.file_path.clone();
        let name = self.name;
        let shared_depth = self.shared_depth.clone();
        #[cfg(test)]
        let before_update = self.before_queue_update.lock().unwrap().take();

        // The blocking task owns the lock until both disk and memory are updated,
        // even if the caller stops awaiting the result.
        tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(before_update) = before_update {
                before_update();
            }

            if final_set.is_empty() {
                *guard = Vec::new();
                // Best-effort cleanup of any stale file from a prior run.
                let _ = std::fs::remove_file(&file_path);
                return Ok(());
            }

            match push_result {
                Ok(()) => {
                    let drained = final_set.len();
                    debug!(sink = name, drained, "dlq: push succeeded, clearing queue");
                    *guard = Vec::new();
                    if let Err(e) = std::fs::remove_file(&file_path)
                        && e.kind() != std::io::ErrorKind::NotFound
                    {
                        warn!(sink = name, error = %e, "dlq: failed to remove queue file after drain");
                    }
                    ::metrics::gauge!(metrics::GAUGE_DLQ_SIZE, "sink" => name).set(0.0);
                    if let Some(ref counter) = shared_depth {
                        counter.fetch_sub(pre_queue_len as u64, Ordering::Relaxed);
                    }
                    ::metrics::counter!(metrics::COUNTER_DLQ_DRAINED, "sink" => name)
                        .increment(drained as u64);
                    Ok(())
                }
                Err(e) => {
                    let final_set_len = final_set.len();
                    if let Err(io_err) = persist_queue(&file_path, &final_set) {
                        warn!(
                            sink = name,
                            error = %io_err,
                            "dlq: failed to persist queue after sink failure"
                        );
                    }
                    let newly_enqueued = final_set_len.saturating_sub(pre_queue_len);
                    if newly_enqueued > 0 {
                        ::metrics::counter!(metrics::COUNTER_DLQ_ENQUEUED, "sink" => name)
                            .increment(newly_enqueued as u64);
                    }
                    ::metrics::gauge!(metrics::GAUGE_DLQ_SIZE, "sink" => name)
                        .set(final_set_len as f64);
                    if let Some(ref counter) = shared_depth {
                        let old = pre_queue_len as u64;
                        let new = final_set_len as u64;
                        if new >= old {
                            counter.fetch_add(new - old, Ordering::Relaxed);
                        } else {
                            counter.fetch_sub(old - new, Ordering::Relaxed);
                        }
                    }
                    debug!(
                        sink = name,
                        queue_size = final_set_len,
                        newly_enqueued,
                        pre_cap_len,
                        "dlq: sink failed, queue persisted"
                    );
                    *guard = final_set;
                    Err(e)
                }
            }
        })
        .await
        .map_err(|error| {
            warn!(
                sink = name,
                cancelled = error.is_cancelled(),
                "dlq: queue update task failed"
            );
            CoreError::Sink {
                message: "DLQ queue update task failed".into(),
            }
        })?
    }
}

/// Merge `existing` and `batch` into a single set keyed by
/// `(timestamp, source_id, patient_id)`, sorted oldest-first —
/// `timestamp` leads the tuple so the `BTreeMap`'s ascending-key
/// order is chronological across every source/patient, not grouped by
/// `source_id` first. Later occurrences (from `batch`) win on collisions
/// — important when LLU later returns a trend-corrected version of the
/// same timestamp.
///
/// `source_id` and `patient_id` stay in the key (as tie-breakers) to
/// prevent silent data loss in multi-patient / multi-source deployments
/// where two different sources could produce readings with the same
/// patient_id + timestamp combination.
fn merge_dedup(existing: &[Reading], batch: &[Reading]) -> Vec<Reading> {
    use std::collections::BTreeMap;
    let mut map = BTreeMap::new();
    for r in existing.iter().chain(batch.iter()) {
        map.insert(
            (r.timestamp, r.source_id.as_str(), r.patient_id.as_str()),
            r.clone(),
        );
    }
    map.into_values().collect()
}

/// Drop the oldest entries when over the cap. Returns the trimmed set
/// and the number of dropped entries.
///
/// Relies on the BTreeMap ascending-key-order invariant in `merge_dedup`:
/// entries are sorted oldest-first (smallest timestamp first), so
/// `drain(..evicted)` removes the chronologically oldest readings.
fn enforce_cap(mut set: Vec<Reading>, max: usize) -> (Vec<Reading>, usize) {
    if set.len() <= max {
        return (set, 0);
    }
    let evicted = set.len() - max;
    set.drain(..evicted);
    (set, evicted)
}

fn load_queue(path: &std::path::Path) -> std::io::Result<Vec<Reading>> {
    use std::io::BufRead;
    let file = std::fs::File::open(path)?;
    let reader = std::io::BufReader::new(file);
    let mut out: Vec<Reading> = Vec::new();
    for (lineno, line) in reader.lines().enumerate() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<DlqEntry>(&line) {
            Ok(entry) => out.push(entry.reading),
            Err(e) => {
                warn!(
                    path = %path.display(),
                    line = lineno + 1,
                    error = %e,
                    "dlq: skipping malformed line"
                );
            }
        }
    }
    Ok(out)
}

fn persist_queue(path: &std::path::Path, queue: &[Reading]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .ok_or_else(|| std::io::Error::other("dlq path has no parent dir"))?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    for r in queue {
        let entry = DlqEntry {
            v: 1,
            reading: r.clone(),
        };
        let line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::other(format!("serialise dlq entry: {e}")))?;
        writeln!(tmp, "{line}")?;
    }
    tmp.persist(path)
        .map_err(|e| std::io::Error::other(format!("persist dlq file: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use gluco_hub_core::Timestamp;
    use gluco_hub_core::{GlucoseMgDl, PatientId, SourceId, Trend};
    use std::sync::Mutex as StdMutex;
    use tempfile::TempDir;

    fn reading_at(secs: i64) -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::from_unix_seconds(secs).unwrap(),
            glucose: GlucoseMgDl::new(110.0).unwrap(),
            trend: Trend::Flat,
        }
    }

    fn reading_for(source_id: &str, secs: i64) -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new(source_id).unwrap(),
            timestamp: Timestamp::from_unix_seconds(secs).unwrap(),
            glucose: GlucoseMgDl::new(110.0).unwrap(),
            trend: Trend::Flat,
        }
    }

    struct ScriptedSink {
        name: &'static str,
        pushes: StdMutex<Vec<Vec<Reading>>>,
        next_results: StdMutex<Vec<Result<(), CoreError>>>,
    }

    impl ScriptedSink {
        fn new(name: &'static str, results: Vec<Result<(), CoreError>>) -> Arc<Self> {
            Arc::new(Self {
                name,
                pushes: StdMutex::new(Vec::new()),
                next_results: StdMutex::new(results),
            })
        }
        fn pushes(&self) -> Vec<Vec<Reading>> {
            self.pushes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Sink for ScriptedSink {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn push(&self, readings: &[Reading]) -> Result<(), CoreError> {
            self.pushes.lock().unwrap().push(readings.to_vec());
            self.next_results
                .lock()
                .unwrap()
                .pop()
                .unwrap_or(Err(CoreError::Sink {
                    message: "test: unscripted call".into(),
                }))
        }
    }

    fn pause_next_queue_update(
        dlq: &mut DlqSink,
    ) -> (
        tokio::sync::oneshot::Receiver<bool>,
        std::sync::mpsc::Sender<()>,
    ) {
        let runtime_thread = std::thread::current().id();
        let (entered, storage_started) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *dlq.before_queue_update.get_mut().unwrap() = Some(Box::new(move || {
            let off_runtime = std::thread::current().id() != runtime_thread;
            entered.send(off_runtime).unwrap();
            // A regression to inline I/O must fail the test without deadlocking it.
            if off_runtime {
                let _ = paused.recv();
            }
        }));
        (storage_started, resume)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_persistence_leaves_the_runtime_free() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", vec![]);
        let mut dlq = DlqSink::open(inner, dir.path(), 50).unwrap();
        let (storage_started, resume) = pause_next_queue_update(&mut dlq);

        let push = tokio::spawn(async move { dlq.push(&[reading_at(100)]).await });
        tokio::spawn(async move {
            assert!(
                storage_started.await.unwrap(),
                "DLQ persistence ran on the only async worker"
            );
            assert!(!push.is_finished(), "persistence should still be paused");
            resume.send(()).unwrap();
            assert!(matches!(push.await.unwrap(), Err(CoreError::Sink { .. })));
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn storage_task_panic_returns_sink_error() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", vec![Ok(())]);
        let mut dlq = DlqSink::open(inner, dir.path(), 50).unwrap();
        *dlq.before_queue_update.get_mut().unwrap() =
            Some(Box::new(|| panic!("test storage task panic")));

        assert!(matches!(
            dlq.push(&[reading_at(100)]).await,
            Err(CoreError::Sink { .. })
        ));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancelled_updates_do_not_get_overtaken() {
        let offline = || {
            Err(CoreError::Sink {
                message: "offline".into(),
            })
        };
        for (older_result, older_depth, expected) in
            [(offline(), 2, &[200, 300][..]), (Ok(()), 0, &[300][..])]
        {
            let dir = TempDir::new().unwrap();
            let inner = ScriptedSink::new("ns", vec![offline(), older_result, offline()]);
            let depth = Arc::new(AtomicU64::new(7)); // Entries from other queues.
            let mut dlq = DlqSink::open_with_shared_depth(
                inner.clone(),
                dir.path(),
                2,
                Some(depth.clone()),
                None,
            )
            .unwrap();
            assert!(matches!(
                dlq.push(&[reading_at(100)]).await,
                Err(CoreError::Sink { .. })
            ));

            let (storage_started, resume) = pause_next_queue_update(&mut dlq);
            let dlq = Arc::new(dlq);
            let mut older = tokio::spawn({
                let dlq = dlq.clone();
                async move { dlq.push(&[reading_at(200)]).await }
            });
            tokio::select! {
                started = storage_started => assert!(started.unwrap()),
                result = &mut older => panic!("push completed before storage paused: {result:?}"),
            }
            older.abort();
            assert!(older.await.unwrap_err().is_cancelled());

            // Queue the completion observer before the newer push so it can inspect the older snapshot.
            let mut older_done = Box::pin(dlq.current_size());
            assert!(futures::poll!(&mut older_done).is_pending());
            let newer_batch = [reading_at(300)];
            let mut newer = dlq.push(&newer_batch);
            assert!(futures::poll!(&mut newer).is_pending());
            assert_eq!(
                inner.pushes().len(),
                2,
                "newer delivery overtook paused storage"
            );
            resume.send(()).unwrap();
            older_done.await;
            let persisted_depth = DlqSink::open(ScriptedSink::new("ns", vec![]), dir.path(), 2)
                .unwrap()
                .current_size()
                .await;
            assert_eq!(persisted_depth, older_depth, "snapshot after cancellation");

            assert!(
                matches!(newer.await, Err(CoreError::Sink { message }) if message == "offline")
            );
            assert_eq!(depth.load(Ordering::Relaxed), 7 + expected.len() as u64);
            drop(dlq);

            let recovered = ScriptedSink::new("ns", vec![Ok(())]);
            let reopened = DlqSink::open(recovered.clone(), dir.path(), 2).unwrap();
            reopened.push(&[]).await.unwrap();
            let replayed: Vec<_> = recovered.pushes()[0]
                .iter()
                .map(|r| r.timestamp.unix_seconds())
                .collect();
            assert_eq!(replayed, expected);
        }
    }

    #[tokio::test]
    async fn source_queues_survive_restart_without_cross_replay() {
        let dir = TempDir::new().unwrap();
        let a = gluco_hub_core::SourceId::new("a/../b").unwrap();
        let b = gluco_hub_core::SourceId::new("b").unwrap();
        let failed = ScriptedSink::new(
            "mqtt",
            vec![Err(CoreError::Sink {
                message: "offline".into(),
            })],
        );
        let queue =
            DlqSink::open_with_shared_depth(failed, dir.path(), 1000, None, Some(&a)).unwrap();
        assert!(queue.push(&[reading_at(100)]).await.is_err());
        drop(queue);

        let target_b = ScriptedSink::new("mqtt", vec![Ok(())]);
        let queue_b =
            DlqSink::open_with_shared_depth(target_b.clone(), dir.path(), 1000, None, Some(&b))
                .unwrap();
        queue_b.push(&[reading_at(200)]).await.unwrap();
        assert_eq!(target_b.pushes()[0].len(), 1);
        assert_eq!(target_b.pushes()[0][0].timestamp.unix_seconds(), 200);

        let target_a = ScriptedSink::new("mqtt", vec![Ok(())]);
        let queue_a =
            DlqSink::open_with_shared_depth(target_a.clone(), dir.path(), 1000, None, Some(&a))
                .unwrap();
        queue_a.push(&[reading_at(300)]).await.unwrap();
        let replay = target_a.pushes();
        assert_eq!(
            replay[0]
                .iter()
                .map(|r| r.timestamp.unix_seconds())
                .collect::<Vec<_>>(),
            [100, 300]
        );
    }

    #[test]
    fn legacy_jsonl_timestamp_preserves_precision_and_epoch_millis() {
        let directory = TempDir::new().unwrap();
        let file = directory.path().join("legacy.jsonl");
        let legacy = serde_json::json!({
            "v": 1,
            "reading": {
                "patient_id": "p1",
                "source_id": "llu",
                "timestamp": "1969-12-31T23:59:59.999999Z",
                "glucose": 125.0,
                "trend": "Flat"
            }
        });
        std::fs::write(&file, format!("{legacy}\n")).unwrap();
        let queued = load_queue(&file).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].timestamp.unix_seconds(), -1);
        assert_eq!(queued[0].timestamp.unix_millis(), -1);
        persist_queue(&file, &queued).unwrap();
        let rewritten: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(rewritten, legacy);
    }

    #[test]
    fn legacy_leap_second_remains_distinct_in_the_queue() {
        let ordinary: Timestamp = serde_json::from_str("\"2016-12-31T23:59:59.999Z\"").unwrap();
        let leap = "\"2016-12-31T23:59:60.125Z\"";
        let leap_timestamp: Timestamp = serde_json::from_str(leap).unwrap();
        let next: Timestamp = serde_json::from_str("\"2017-01-01T00:00:00Z\"").unwrap();
        assert!(ordinary < leap_timestamp && leap_timestamp < next);
        assert_eq!(leap_timestamp.unix_seconds(), ordinary.unix_seconds());
        assert_eq!(leap_timestamp.unix_millis(), 1_483_228_800_125);
        assert_eq!(serde_json::to_string(&leap_timestamp).unwrap(), leap);
        let mut first = reading_at(0);
        first.timestamp = ordinary;
        let mut second = first.clone();
        second.timestamp = leap_timestamp;
        let merged = merge_dedup(&[second], &[first]);
        assert_eq!(
            merged
                .iter()
                .map(|reading| reading.timestamp)
                .collect::<Vec<_>>(),
            [ordinary, leap_timestamp]
        );
    }

    #[tokio::test]
    async fn successful_push_does_not_create_file() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ok", vec![Ok(())]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        dlq.push(&[reading_at(100)]).await.unwrap();
        assert!(!dir.path().join("dlq/ok.jsonl").exists());
        assert_eq!(inner.pushes()[0].len(), 1);
        assert_eq!(dlq.current_size().await, 0);
    }

    #[tokio::test]
    async fn failed_push_persists_queue_to_disk() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new(
            "ns",
            vec![Err(CoreError::Sink {
                message: "[NS004] 5xx".into(),
            })],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let result = dlq.push(&[reading_at(100), reading_at(200)]).await;
        assert!(result.is_err());
        assert_eq!(dlq.current_size().await, 2);
        let path = dir.path().join("dlq/ns.jsonl");
        assert!(path.exists(), "queue must be persisted on failure");
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            contents.lines().count(),
            2,
            "two readings expected, got: {contents:?}"
        );
    }

    #[tokio::test]
    async fn recovery_drains_queue_into_next_push() {
        let dir = TempDir::new().unwrap();
        // Sequence: first call fails, second call succeeds.
        let inner = ScriptedSink::new(
            "mqtt",
            vec![
                Ok(()),
                Err(CoreError::Sink {
                    message: "fail".into(),
                }),
            ],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();

        let _ = dlq.push(&[reading_at(100), reading_at(200)]).await;
        assert_eq!(dlq.current_size().await, 2);

        // Cycle 2 — sink recovers, new reading arrives.
        dlq.push(&[reading_at(300)]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);

        let pushes = inner.pushes();
        assert_eq!(pushes.len(), 2);
        // Recovery push contained 100 + 200 (drained) + 300 (new).
        assert_eq!(pushes[1].len(), 3);
        assert_eq!(pushes[1][0].timestamp.unix_seconds(), 100);
        assert_eq!(pushes[1][2].timestamp.unix_seconds(), 300);
        assert!(!dir.path().join("dlq/mqtt.jsonl").exists());
    }

    #[tokio::test]
    async fn cap_evicts_oldest_when_overflow() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new(
            "cap",
            vec![Err(CoreError::Sink {
                message: "fail".into(),
            })],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 3).unwrap();
        // 5 readings, cap = 3 → drop oldest 2 (timestamps 100, 200).
        let _ = dlq
            .push(&[
                reading_at(100),
                reading_at(200),
                reading_at(300),
                reading_at(400),
                reading_at(500),
            ])
            .await;
        assert_eq!(dlq.current_size().await, 3);
    }

    #[tokio::test]
    async fn restart_loads_persisted_queue() {
        let dir = TempDir::new().unwrap();
        // First instance: write 3 entries via a failed push.
        {
            let inner = ScriptedSink::new(
                "ns",
                vec![Err(CoreError::Sink {
                    message: "fail".into(),
                })],
            );
            let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
            let _ = dlq
                .push(&[reading_at(100), reading_at(200), reading_at(300)])
                .await;
            assert_eq!(dlq.current_size().await, 3);
        } // first DlqSink dropped — file remains on disk

        // Second instance: load existing queue.
        let inner2 = ScriptedSink::new("ns", vec![Ok(())]);
        let dlq2 = DlqSink::open(inner2.clone(), dir.path(), 1000).unwrap();
        assert_eq!(dlq2.current_size().await, 3, "queue restored from disk");

        // Next push (with no new readings) should drain the queue.
        dlq2.push(&[]).await.unwrap();
        assert_eq!(dlq2.current_size().await, 0);
        assert_eq!(
            inner2.pushes()[0].len(),
            3,
            "drained queue went to inner sink"
        );
    }

    #[test]
    fn merge_dedup_keeps_one_per_timestamp_and_sorts_oldest_first() {
        let a = reading_at(200);
        let b = reading_at(100);
        let c = reading_at(200); // duplicate timestamp
        let merged = merge_dedup(&[a.clone(), b.clone()], std::slice::from_ref(&c));
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].timestamp.unix_seconds(), 100);
        assert_eq!(merged[1].timestamp.unix_seconds(), 200);
    }

    #[test]
    fn enforce_cap_drops_oldest_when_over_limit() {
        let set: Vec<Reading> = (1..=5).map(|i| reading_at(i * 100)).collect();
        let (kept, evicted) = enforce_cap(set, 3);
        assert_eq!(evicted, 2);
        assert_eq!(kept.len(), 3);
        assert_eq!(kept[0].timestamp.unix_seconds(), 300);
        assert_eq!(kept[2].timestamp.unix_seconds(), 500);
    }

    #[test]
    fn enforce_cap_evicts_chronologically_oldest_across_sources() {
        // Source "a" sorts before "b" alphabetically but its readings are
        // NEWER — a prior bug keyed the merge map (source_id, patient_id,
        // timestamp), so the BTreeMap grouped by source_id first and
        // `drain(..evicted)` dropped ALL of source "a"'s entries (even the
        // newest) while source "b"'s genuinely-oldest entries survived.
        let set = merge_dedup(
            &[
                reading_for("a", 400),
                reading_for("a", 500),
                reading_for("b", 100),
                reading_for("b", 200),
            ],
            &[reading_for("b", 300)],
        );
        let (kept, evicted) = enforce_cap(set, 3);
        assert_eq!(evicted, 2);
        assert_eq!(kept.len(), 3);
        // The two chronologically oldest (b@100, b@200) must be dropped;
        // a@400, a@500, and b@300 survive regardless of source_id.
        let kept_secs: Vec<i64> = kept.iter().map(|r| r.timestamp.unix_seconds()).collect();
        assert_eq!(kept_secs, vec![300, 400, 500]);
    }

    #[tokio::test]
    async fn malformed_line_in_persisted_file_is_skipped() {
        let dir = TempDir::new().unwrap();
        let dlq_dir = dir.path().join("dlq");
        std::fs::create_dir_all(&dlq_dir).unwrap();
        let path = dlq_dir.join("partial.jsonl");
        // One valid + one garbage line.
        let valid = serde_json::to_string(&DlqEntry {
            v: 1,
            reading: reading_at(123),
        })
        .unwrap();
        std::fs::write(&path, format!("{valid}\nNOT-JSON\n")).unwrap();

        let inner = ScriptedSink::new("partial", vec![Ok(())]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        assert_eq!(
            dlq.current_size().await,
            1,
            "garbage line skipped, valid kept"
        );
    }
}
