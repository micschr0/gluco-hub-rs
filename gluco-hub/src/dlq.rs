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
//! corrupts the file. Persisted entries are bounded by `max_entries` —
//! on overflow the oldest readings (lowest timestamps) are evicted and
//! counted in `cgm_dlq_evicted_total`. The cap is applied only when
//! entries are persisted after a failed push; a batch being delivered is
//! never trimmed.
//!
//! # Failure classification & poison entries
//!
//! Push errors are split into **retryable** (transport, 5xx/429, auth
//! `[NS002]`/`[NS006]`, MQTT — enqueue and retry next cycle) and
//! **fatal** (Nightscout rejected the payload terminally: `[NS003]`
//! unexpected status such as 400). Classification is by the `[code]`
//! prefix of `CoreError::Sink::message` — the same convention `main.rs`
//! and the dryrun exit tables rely on — because the `Sink` trait's error
//! type carries no structured retryable flag. On a fatal failure:
//!
//! - the incoming batch is **not** enqueued. Nothing is silently lost:
//!   the `SinkRouter` watermark does not advance on error, so the same
//!   readings are replayed from the in-memory cache on the next cycle.
//! - entries that were already queued are kept. A fatal rejection of a
//!   fresh batch does not increment their failed-attempt streak, and
//!   after [`FATAL_PARK_THRESHOLD`] consecutive rejections of fresh
//!   batches those fresh readings are isolated into
//!   `<queue>.poison.jsonl` and the push returns `Ok` so the watermark
//!   advances past them; healthy queued entries stay active.
//! - when the failed set contains only already-queued entries, after
//!   [`FATAL_PARK_THRESHOLD`] consecutive fatal push failures they are
//!   parked into `<queue>.poison.jsonl` next to the queue file and
//!   removed from the active queue (`cgm_dlq_poisoned_total`).
//!
//! The poison file is an operator artifact — never read back by the
//! service; on Unix it is created and kept owner-only (`0600`) because
//! entries contain patient IDs and glucose readings. The fatal-failure
//! streaks are in-memory only; a restart grants another
//! `FATAL_PARK_THRESHOLD` attempts, which is harmless.
//!
//! # Chunked, cancellation-safe drain
//!
//! `inner.push` is called with at most [`DRAIN_CHUNK_SIZE`] readings per
//! call, and the shrunk remainder is re-persisted after every successful
//! chunk. The poll loop cancels slow pushes via a timeout (dropping this
//! future at an `.await` point). Queue memory is updated before each
//! storage job is dispatched; every dispatch gets a monotonic generation
//! and applies under one lock only if it is still the newest generation.
//! A cancelled push's in-flight operation still finishes, but a newer
//! snapshot/delete/poison supersedes it, so stale work cannot overwrite
//! newer on-disk state. Whatever the persisted state is at any await
//! point, no undelivered reading is lost (queued entries are on disk;
//! batch entries are replayed via the watermark; re-pushing an
//! already-delivered chunk is safe because sinks are idempotent).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use gluco_hub_core::{CoreError, Reading, Sink};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::metrics;

/// Max readings handed to the inner sink per `push` call while draining.
/// Keeps each chunk comfortably inside the poll loop's per-sink timeout
/// so a large queue makes persisted progress every cycle instead of
/// timing out on one giant POST.
const DRAIN_CHUNK_SIZE: usize = 500;

/// Consecutive fatal push failures tolerated while entries are queued
/// before the queue is parked into the poison file.
const FATAL_PARK_THRESHOLD: u32 = 3;

/// Dedup key: `(timestamp, source_id, patient_id)` — same key
/// `merge_dedup` builds, owned so it can live in a set across awaits.
type EntryKey = (gluco_hub_core::Timestamp, String, String);

/// Bounds + serialization wrapper for one persisted reading entry.
/// Versioned via `v` so a future schema bump can deserialize old files
/// while reading; for now this is plain `v: 1`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct DlqEntry {
    v: u8,
    reading: Reading,
}

/// Mutable queue state, guarded by one tokio mutex so disk and memory
/// can only be observed in sync with each other.
struct DlqState {
    /// In-memory mirror of the on-disk queue, sorted oldest-first.
    queue: Vec<Reading>,
    /// Consecutive push cycles that ended in a *fatal* error while only
    /// previously-queued entries were present. Reset on success or after
    /// parking. Not persisted across restarts (see module docs).
    fatal_streak: u32,
    /// Consecutive fatal rejections of a fresh batch while queued entries
    /// were preserved. Reset on success, when only queued entries fail,
    /// or after isolating the batch into poison.
    rejected_batch_streak: u32,
}

pub struct DlqSink {
    inner: Arc<dyn Sink>,
    name: &'static str,
    file_path: PathBuf,
    /// Sidecar file for entries parked after repeated fatal rejections.
    poison_path: PathBuf,
    max_entries: usize,
    delivery_timeout: Option<std::time::Duration>,
    /// In-memory mirror of the on-disk queue. Sorted oldest-first; held
    /// under a tokio mutex because every operation crosses an `.await`.
    /// `Arc` so the guard can be held across the blocking storage task.
    state: Arc<Mutex<DlqState>>,
    /// Optional shared counter updated after every push so the HTTP
    /// status endpoint can report the current queue depth without
    /// reading metrics. `None` when wired without a status endpoint.
    shared_depth: Option<Arc<AtomicU64>>,
    /// Monotonic generation assigned to each dispatched disk operation.
    /// Storage jobs check it under `storage_apply` so an older operation
    /// whose caller was cancelled cannot overwrite a newer snapshot,
    /// delete or poison append.
    storage_generation: Arc<AtomicU64>,
    /// Serializes generation checks and disk applies per sink.
    storage_apply: Arc<std::sync::Mutex<()>>,
    /// Test hook: runs inside the blocking storage task, so a test can
    /// hold storage pending and observe whether the runtime keeps going.
    #[cfg(test)]
    before_queue_update: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// Test hook: runs after the storage job (including a stale skip)
    /// finishes, with `storage_apply` already released.
    #[cfg(test)]
    after_queue_update: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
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
        let queue_name = match source {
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
        let file_path = dlq_dir.join(&queue_name);
        let poison_path = dlq_dir.join(format!(
            "{}.poison.jsonl",
            queue_name.trim_end_matches(".jsonl")
        ));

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
            poison_path,
            max_entries,
            delivery_timeout: None,
            state: Arc::new(Mutex::new(DlqState {
                queue,
                fatal_streak: 0,
                rejected_batch_streak: 0,
            })),
            shared_depth,
            storage_generation: Arc::new(AtomicU64::new(0)),
            storage_apply: Arc::new(std::sync::Mutex::new(())),
            #[cfg(test)]
            before_queue_update: std::sync::Mutex::new(None),
            #[cfg(test)]
            after_queue_update: std::sync::Mutex::new(None),
        })
    }

    pub fn with_delivery_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.delivery_timeout = Some(timeout);
        self
    }

    /// Visible for tests.
    #[cfg(test)]
    pub(crate) async fn current_size(&self) -> usize {
        self.state.lock().await.queue.len()
    }

    /// Run one disk update on the blocking pool and wait for it.
    ///
    /// The caller keeps the queue lock across the `.await`, so in-memory
    /// state is updated before a job is dispatched and only one caller can
    /// dispatch at a time. Each job receives a monotonic generation and
    /// applies its disk change under one lock only while that generation
    /// is still current. If a caller is cancelled while waiting, a newer
    /// snapshot, delete or poison append gets a higher generation and
    /// supersedes the stale in-flight job.
    async fn run_storage<T, F>(&self, work: F) -> Option<T>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let generation = self.storage_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let current_generation = Arc::clone(&self.storage_generation);
        let apply = Arc::clone(&self.storage_apply);
        let name = self.name;
        #[cfg(test)]
        let before_hook = self
            .before_queue_update
            .lock()
            .ok()
            .and_then(|mut pending| pending.take());
        #[cfg(test)]
        let after_hook = self
            .after_queue_update
            .lock()
            .ok()
            .and_then(|mut pending| pending.take());
        let job = move || {
            #[cfg(test)]
            if let Some(hook) = before_hook {
                hook();
            }
            let value = {
                let _apply_guard = apply
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if current_generation.load(Ordering::SeqCst) == generation {
                    Some(work())
                } else {
                    debug!(sink = name, "dlq: skipping stale storage operation");
                    None
                }
            };
            #[cfg(test)]
            if let Some(hook) = after_hook {
                hook();
            }
            value
        };
        match tokio::task::spawn_blocking(job).await {
            Ok(Some(value)) => Some(value),
            Ok(None) => None,
            Err(error) => {
                warn!(
                    sink = self.name,
                    cancelled = error.is_cancelled(),
                    "dlq: queue storage task failed"
                );
                None
            }
        }
    }

    /// Remove the queue file, tolerating "already gone".
    async fn remove_queue_file(&self) {
        let path = self.file_path.clone();
        let name = self.name;
        self.run_storage(move || remove_file_best_effort(&path, name))
            .await;
    }

    /// Update gauge + shared depth counter from `pre` to `new` entries.
    fn update_depth(&self, pre: usize, new: usize) {
        ::metrics::gauge!(metrics::GAUGE_DLQ_SIZE, "sink" => self.name).set(new as f64);
        if let Some(ref counter) = self.shared_depth {
            let (old, new) = (pre as u64, new as u64);
            if new >= old {
                counter.fetch_add(new - old, Ordering::Relaxed);
            } else {
                counter.fetch_sub(old - new, Ordering::Relaxed);
            }
        }
    }

    /// Failure bookkeeping. The in-memory queue is updated before the
    /// storage task starts, so a cancelled caller still leaves memory and
    /// disk describing the same snapshot.
    async fn handle_failed_push(
        &self,
        state: &mut DlqState,
        err: CoreError,
        remaining: Vec<Reading>,
        pre_queue_len: usize,
        pre_keys: &std::collections::HashSet<EntryKey>,
    ) -> Result<(), CoreError> {
        let fatal = is_fatal_sink_error(&err);
        let (mut new_queue, fresh_batch) = if fatal {
            // Never enqueue a terminally-rejected batch. Keep already queued
            // entries apart from fresh batch readings so a rejected fresh
            // batch cannot poison healthy queued entries.
            let (queued, fresh): (Vec<Reading>, Vec<Reading>) = remaining
                .into_iter()
                .partition(|r| pre_keys.contains(&entry_key(r)));
            (queued, fresh)
        } else {
            (remaining, Vec::new())
        };

        let capped = enforce_cap(new_queue, self.max_entries);
        let evicted = capped.1;
        new_queue = capped.0;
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

        let mut isolated_rejected_batch = false;
        if fatal && !fresh_batch.is_empty() {
            // The fresh batch was rejected. Leave healthy queued entries
            // and their fatal streak alone; after repeated rejections park
            // only the fresh batch and return Ok so the router watermark
            // advances instead of replaying it forever.
            state.rejected_batch_streak += 1;
            if state.rejected_batch_streak >= FATAL_PARK_THRESHOLD {
                let parked = fresh_batch.len();
                let poison_path = self.poison_path.clone();
                let entries = fresh_batch;
                let appended = self
                    .run_storage(move || append_poison(&poison_path, &entries))
                    .await
                    .unwrap_or_else(|| {
                        Err(std::io::Error::other("dlq poison storage task failed"))
                    });
                match appended {
                    Ok(()) => {
                        warn!(
                            sink = self.name,
                            parked,
                            fatal_attempts = state.rejected_batch_streak,
                            path = %self.poison_path.display(),
                            "dlq: isolated repeatedly rejected batch into poison file"
                        );
                        ::metrics::counter!(metrics::COUNTER_DLQ_POISONED, "sink" => self.name)
                            .increment(parked as u64);
                        state.rejected_batch_streak = 0;
                        isolated_rejected_batch = true;
                    }
                    Err(io_err) => {
                        warn!(
                            sink = self.name,
                            error = %io_err,
                            "dlq: failed to write poison file, keeping rejected batch for retry"
                        );
                    }
                }
            }
        } else if fatal {
            state.rejected_batch_streak = 0;
            if new_queue.is_empty() {
                state.fatal_streak = 0;
            } else {
                state.fatal_streak += 1;
                if state.fatal_streak >= FATAL_PARK_THRESHOLD {
                    let parked = new_queue.len();
                    let poison_path = self.poison_path.clone();
                    let entries = new_queue.clone();
                    let appended = self
                        .run_storage(move || append_poison(&poison_path, &entries))
                        .await
                        .unwrap_or_else(|| {
                            Err(std::io::Error::other("dlq poison storage task failed"))
                        });
                    match appended {
                        Ok(()) => {
                            warn!(
                                sink = self.name,
                                parked,
                                fatal_attempts = state.fatal_streak,
                                path = %self.poison_path.display(),
                                "dlq: parked entries into poison file after repeated fatal rejections"
                            );
                            ::metrics::counter!(metrics::COUNTER_DLQ_POISONED, "sink" => self.name)
                                .increment(parked as u64);
                            new_queue = Vec::new();
                            state.fatal_streak = 0;
                        }
                        Err(io_err) => {
                            // Keep the entries queued rather than dropping
                            // them silently; parking is retried next cycle.
                            warn!(
                                sink = self.name,
                                error = %io_err,
                                "dlq: failed to write poison file, keeping entries queued"
                            );
                        }
                    }
                }
            }
        }
        // Retryable errors leave the streaks untouched: an intermittent 503
        // between fatal rejections must not reset progress toward parking.

        state.queue = new_queue;
        if state.queue.is_empty() {
            self.remove_queue_file().await;
        } else {
            let path = self.file_path.clone();
            let queue = state.queue.clone();
            if let Some(Err(io_err)) = self.run_storage(move || persist_queue(&path, &queue)).await
            {
                warn!(
                    sink = self.name,
                    error = %io_err,
                    "dlq: failed to persist queue after sink failure"
                );
            }
        }

        let new_len = state.queue.len();
        let newly_enqueued = new_len.saturating_sub(pre_queue_len);
        if newly_enqueued > 0 {
            ::metrics::counter!(metrics::COUNTER_DLQ_ENQUEUED, "sink" => self.name)
                .increment(newly_enqueued as u64);
        }
        self.update_depth(pre_queue_len, new_len);
        debug!(
            sink = self.name,
            queue_size = new_len,
            newly_enqueued,
            fatal,
            "dlq: sink failed, queue persisted"
        );
        if isolated_rejected_batch {
            Ok(())
        } else {
            Err(err)
        }
    }
}

#[async_trait]
impl Sink for DlqSink {
    fn name(&self) -> &'static str {
        self.name
    }

    async fn push(&self, batch: &[Reading]) -> Result<(), CoreError> {
        let mut guard = Arc::clone(&self.state).lock_owned().await;

        // Merge: queued + new batch, deduplicated by
        // (timestamp, source_id, patient_id). Pre-merge size and keys let
        // us emit the right enqueued/evicted counts when the push fails
        // and tell "was already queued" apart from "arrived in this batch".
        // The cap is enforced only when persisting after a failure; the
        // batch delivered in this cycle is never trimmed.
        let pre_queue_len = guard.queue.len();
        let pre_keys: std::collections::HashSet<EntryKey> =
            guard.queue.iter().map(entry_key).collect();
        let final_set = merge_dedup(&guard.queue, batch);

        // If the merged set is empty, there's nothing to push and
        // nothing to write — fast path for the steady state where DLQ
        // is empty and the SinkRouter filter happened to drop everything.
        if final_set.is_empty() {
            guard.queue = Vec::new();
            guard.fatal_streak = 0;
            guard.rejected_batch_streak = 0;
            // Best-effort cleanup of any stale file from a prior run.
            self.remove_queue_file().await;
            return Ok(());
        }

        // Chunked drain. The tokio Mutex stays held across the awaits on
        // purpose — ordering must be deterministic. Cancellation-safety:
        // queue memory is updated before each storage task starts, and the
        // storage task finishes even if this future is dropped, so queue
        // file + in-memory queue stay consistent with each other and only
        // ever re-deliver (idempotent sinks), never lose.
        let total = final_set.len();
        guard.queue = final_set;
        while !guard.queue.is_empty() {
            let n = guard.queue.len().min(DRAIN_CHUNK_SIZE);
            let push = self.inner.push(&guard.queue[..n]);
            let result = if let Some(timeout) = self.delivery_timeout {
                tokio::time::timeout(timeout, push)
                    .await
                    .unwrap_or_else(|_| {
                        Err(CoreError::Sink {
                            message: "[TIMEOUT] sink delivery timed out".into(),
                        })
                    })
            } else {
                push.await
            };
            if let Err(e) = result {
                let remaining = std::mem::take(&mut guard.queue);
                return self
                    .handle_failed_push(&mut guard, e, remaining, pre_queue_len, &pre_keys)
                    .await;
            }
            // Chunk delivered — persist the shrunk remainder before the
            // next delivery await so cancellation cannot roll progress back.
            guard.queue.drain(..n);
            if guard.queue.is_empty() {
                self.remove_queue_file().await;
            } else {
                let path = self.file_path.clone();
                let remainder = guard.queue.clone();
                let name = self.name;
                if let Some(Err(io_err)) = self
                    .run_storage(move || persist_queue(&path, &remainder))
                    .await
                {
                    warn!(
                        sink = name,
                        error = %io_err,
                        "dlq: failed to persist remainder after drained chunk"
                    );
                }
            }
            ::metrics::counter!(metrics::COUNTER_DLQ_DRAINED, "sink" => self.name)
                .increment(n as u64);
        }

        debug!(
            sink = self.name,
            drained = total,
            "dlq: push succeeded, queue clear"
        );
        guard.fatal_streak = 0;
        guard.rejected_batch_streak = 0;
        self.update_depth(pre_queue_len, 0);
        Ok(())
    }
}

/// Dedup key for one reading — see `merge_dedup` for why `source_id`
/// is part of the key.
fn entry_key(r: &Reading) -> EntryKey {
    (
        r.timestamp,
        r.source_id.as_str().to_string(),
        r.patient_id.as_str().to_string(),
    )
}

/// Remove the queue file, tolerating "already gone".
fn remove_file_best_effort(path: &std::path::Path, name: &'static str) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(sink = name, error = %e, "dlq: failed to remove queue file");
    }
}

/// `true` when the sink rejected the push payload terminally — retrying
/// the same payload can never succeed. Matched on the `[code]` message
/// prefix (see module docs): only `NS003` (unexpected status, e.g. 400
/// for a rejected payload). Everything else — transport, auth (`NS002`,
/// `NS006`), 5xx/429 (`NS004`), MQTT errors, timeouts, unknown codes —
/// stays retryable, the safe default for a queue whose job is to survive
/// outages and operator credential fixes.
fn is_fatal_sink_error(err: &CoreError) -> bool {
    let CoreError::Sink { message } = err else {
        return false;
    };
    message.starts_with("[NS003]")
}

/// Append parked entries to the poison file. Plain append (not
/// atomic-rename): the file is an operator artifact that is never read
/// back by the service, so a torn last line after a crash is acceptable
/// and appending keeps previously parked entries intact.
fn append_poison(path: &std::path::Path, entries: &[Reading]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    for r in entries {
        let entry = DlqEntry {
            v: 1,
            reading: r.clone(),
        };
        let line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::other(format!("serialise poison entry: {e}")))?;
        writeln!(file, "{line}")?;
    }
    Ok(())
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

    fn retryable_err() -> Result<(), CoreError> {
        Err(CoreError::Sink {
            message: "[NS004] 5xx".into(),
        })
    }

    fn fatal_err() -> Result<(), CoreError> {
        Err(CoreError::Sink {
            message: "[NS003] unexpected status 400".into(),
        })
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

    /// Hold the next storage task until the test releases it, and report
    /// from which thread it ran.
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

    /// Like `pause_next_queue_update`, plus a receiver that fires after
    /// the held storage job has finished its check/apply work.
    fn pause_next_queue_update_with_completion(
        dlq: &mut DlqSink,
    ) -> (
        tokio::sync::oneshot::Receiver<bool>,
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (storage_started, resume) = pause_next_queue_update(dlq);
        let (finished, completion) = tokio::sync::oneshot::channel();
        *dlq.after_queue_update.get_mut().unwrap() = Some(Box::new(move || {
            let _ = finished.send(());
        }));
        (storage_started, resume, completion)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pending_persistence_leaves_the_runtime_free() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", vec![retryable_err()]);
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
    async fn cancelled_older_persist_cannot_overwrite_newer_queue() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("race", vec![retryable_err(), retryable_err()]);
        let mut dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        let (mut storage_started, resume, old_finished) =
            pause_next_queue_update_with_completion(&mut dlq);

        let first_batch = [reading_at(100)];
        let mut first = Box::pin(dlq.push(&first_batch));
        let off_runtime = tokio::select! {
            started = &mut storage_started => started.unwrap(),
            result = first.as_mut() => {
                panic!("first push finished before persistence: {result:?}")
            }
        };
        assert!(off_runtime, "DLQ storage must run off the async runtime");
        drop(first);

        // The newer push must finish while the older canceled storage job
        // is still held pending. On the pre-fix spawn_blocking code both
        // jobs run concurrently and releasing the stale job later
        // overwrites this snapshot.
        assert!(matches!(
            dlq.push(&[reading_at(200)]).await,
            Err(CoreError::Sink { .. })
        ));
        let path = dir.path().join("dlq/race.jsonl");
        let timestamps = |path: &std::path::Path| -> Vec<i64> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| {
                    serde_json::from_str::<DlqEntry>(line)
                        .unwrap()
                        .reading
                        .timestamp
                        .unix_seconds()
                })
                .collect()
        };
        assert_eq!(timestamps(&path), [100, 200]);

        resume.send(()).unwrap();
        old_finished.await.unwrap();

        assert_eq!(dlq.current_size().await, 2);
        assert_eq!(
            timestamps(&path),
            [100, 200],
            "stale persist must not overwrite newer snapshot"
        );
    }

    #[tokio::test]
    async fn cancelled_older_persist_cannot_resurrect_deleted_queue() {
        let dir = TempDir::new().unwrap();
        // First call fails (seeds the queue), second succeeds and drains it.
        let inner = ScriptedSink::new("race_del", vec![Ok(()), retryable_err()]);
        let mut dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        let (mut storage_started, resume, old_finished) =
            pause_next_queue_update_with_completion(&mut dlq);

        let first_batch = [reading_at(100)];
        let mut first = Box::pin(dlq.push(&first_batch));
        let off_runtime = tokio::select! {
            started = &mut storage_started => started.unwrap(),
            result = first.as_mut() => {
                panic!("first push finished before persistence: {result:?}")
            }
        };
        assert!(off_runtime, "DLQ storage must run off the async runtime");
        drop(first);

        // The newer push completes its delete while the older canceled
        // persist is still held pending. On the pre-fix spawn_blocking
        // code releasing the stale job later resurrects the file.
        dlq.push(&[]).await.unwrap();

        let path = dir.path().join("dlq/race_del.jsonl");
        assert!(
            !path.exists(),
            "delete must win while stale persist is held"
        );

        resume.send(()).unwrap();
        old_finished.await.unwrap();

        assert_eq!(dlq.current_size().await, 0);
        assert!(
            !path.exists(),
            "stale persist must not resurrect deleted queue"
        );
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
    async fn successful_push_delivers_batch_larger_than_cap() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("capok", vec![Ok(())]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 3).unwrap();
        let batch: Vec<Reading> = (1..=5).map(|i| reading_at(i * 100)).collect();
        dlq.push(&batch).await.unwrap();
        let pushes = inner.pushes();
        assert_eq!(pushes.len(), 1);
        let delivered: Vec<i64> = pushes[0]
            .iter()
            .map(|r| r.timestamp.unix_seconds())
            .collect();
        assert_eq!(delivered, vec![100, 200, 300, 400, 500]);
        assert_eq!(dlq.current_size().await, 0);
        assert!(!dir.path().join("dlq/capok.jsonl").exists());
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

    #[tokio::test]
    async fn shared_depth_tracks_failure_enqueue_and_drain() {
        let dir = TempDir::new().unwrap();
        let depth = Arc::new(AtomicU64::new(0));
        let inner = ScriptedSink::new("depth", vec![Ok(()), retryable_err()]);
        let dlq = DlqSink::open_with_shared_depth(
            inner,
            dir.path(),
            1000,
            Some(Arc::clone(&depth)),
            None,
        )
        .unwrap();
        assert_eq!(depth.load(Ordering::Relaxed), 0);

        assert!(dlq.push(&[reading_at(100), reading_at(200)]).await.is_err());
        assert_eq!(dlq.current_size().await, 2);
        assert_eq!(depth.load(Ordering::Relaxed), 2);

        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert_eq!(depth.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn shared_depth_counts_loaded_entries_on_open() {
        let dir = TempDir::new().unwrap();
        let seed = ScriptedSink::new("loaded", vec![retryable_err()]);
        {
            let dlq = DlqSink::open(seed, dir.path(), 1000).unwrap();
            assert!(
                dlq.push(&[reading_at(100), reading_at(200), reading_at(300)])
                    .await
                    .is_err()
            );
        }

        // Start with another sink's depth already in the shared counter.
        let depth = Arc::new(AtomicU64::new(5));
        let inner = ScriptedSink::new("loaded", vec![Ok(())]);
        let dlq = DlqSink::open_with_shared_depth(
            inner,
            dir.path(),
            1000,
            Some(Arc::clone(&depth)),
            None,
        )
        .unwrap();
        assert_eq!(dlq.current_size().await, 3);
        assert_eq!(depth.load(Ordering::Relaxed), 8);

        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert_eq!(depth.load(Ordering::Relaxed), 5);
    }

    #[tokio::test]
    async fn shared_depth_tracks_cap_eviction() {
        let dir = TempDir::new().unwrap();
        let depth = Arc::new(AtomicU64::new(0));
        let inner = ScriptedSink::new("capdepth", vec![retryable_err(), retryable_err()]);
        let dlq =
            DlqSink::open_with_shared_depth(inner, dir.path(), 3, Some(Arc::clone(&depth)), None)
                .unwrap();

        assert!(
            dlq.push(&[
                reading_at(100),
                reading_at(200),
                reading_at(300),
                reading_at(400),
                reading_at(500),
            ])
            .await
            .is_err()
        );
        assert_eq!(dlq.current_size().await, 3);
        assert_eq!(depth.load(Ordering::Relaxed), 3);

        // Evicting an existing oldest entry while adding a newer one keeps
        // the net depth unchanged.
        assert!(dlq.push(&[reading_at(600)]).await.is_err());
        assert_eq!(dlq.current_size().await, 3);
        assert_eq!(depth.load(Ordering::Relaxed), 3);
        let contents = std::fs::read_to_string(dir.path().join("dlq/capdepth.jsonl")).unwrap();
        assert_eq!(contents.lines().count(), 3);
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

    // ---- Fatal errors / poison entries ----------------------------------

    #[tokio::test]
    async fn fatal_error_does_not_enqueue_batch() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", vec![fatal_err()]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let result = dlq.push(&[reading_at(100)]).await;
        assert!(result.is_err(), "fatal error still propagates");
        assert_eq!(
            dlq.current_size().await,
            0,
            "terminally rejected batch must not be enqueued"
        );
        assert!(!dir.path().join("dlq/ns.jsonl").exists());
    }

    #[tokio::test]
    async fn poison_queue_is_parked_after_three_fatal_failures() {
        let dir = TempDir::new().unwrap();
        // Results are popped from the END of the vec: seed with one
        // retryable failure, then three fatal rejections, then recovery.
        let inner = ScriptedSink::new(
            "ns",
            vec![
                Ok(()),          // call 5: healthy again
                fatal_err(),     // call 4: fatal #3 → park
                fatal_err(),     // call 3: fatal #2
                fatal_err(),     // call 2: fatal #1
                retryable_err(), // call 1: seeds the queue
            ],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();

        // Seed the queue with a (later poisonous) reading.
        let _ = dlq.push(&[reading_at(100)]).await;
        assert_eq!(dlq.current_size().await, 1);

        // Fatal failures with only queued entries: retained for two
        // attempts, then the poisonous queued entry is parked on the 3rd.
        for attempt in 1..=2 {
            let _ = dlq.push(&[]).await;
            assert_eq!(dlq.current_size().await, 1, "attempt {attempt}");
            assert!(!dir.path().join("dlq/ns.poison.jsonl").exists());
        }
        let _ = dlq.push(&[]).await;
        assert_eq!(dlq.current_size().await, 0, "queue cleared after parking");
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        let contents = std::fs::read_to_string(&poison).unwrap();
        let lines: Vec<&str> = contents.lines().collect();
        assert_eq!(lines.len(), 1, "exactly the seeded entry parked");
        let parked: DlqEntry = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(parked.reading.timestamp.unix_seconds(), 100);
        assert!(
            !dir.path().join("dlq/ns.jsonl").exists(),
            "active queue file removed after parking"
        );

        // Next cycle: sink healthy — fresh readings flow, poison entry
        // is not re-pushed.
        dlq.push(&[reading_at(500)]).await.unwrap();
        let last = inner.pushes().pop().unwrap();
        assert_eq!(last.len(), 1);
        assert_eq!(last[0].timestamp.unix_seconds(), 500);
    }

    #[tokio::test]
    async fn rejected_fresh_batch_is_isolated_without_parking_healthy_queue() {
        let dir = TempDir::new().unwrap();
        // Seed healthy old entry, then three fatal rejections of the same
        // fresh batch, then a successful cycle delivering old + new.
        let inner = ScriptedSink::new(
            "ns",
            vec![
                Ok(()),          // call 5: healthy again
                fatal_err(),     // call 4: 3rd fatal fresh → isolated
                fatal_err(),     // call 3: 2nd fatal fresh
                fatal_err(),     // call 2: 1st fatal fresh
                retryable_err(), // call 1: seeds healthy old queue
            ],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let _ = dlq.push(&[reading_at(100)]).await;
        assert_eq!(dlq.current_size().await, 1);
        let poison = dir.path().join("dlq/ns.poison.jsonl");

        for attempt in 1..=2 {
            assert!(dlq.push(&[reading_at(200)]).await.is_err());
            assert_eq!(dlq.current_size().await, 1, "attempt {attempt}");
            assert!(!poison.exists(), "not isolated before threshold");
        }
        // Third rejection isolates only the fresh batch and returns Ok so
        // SinkRouter advances its watermark past it.
        dlq.push(&[reading_at(200)]).await.unwrap();
        assert_eq!(
            dlq.current_size().await,
            1,
            "healthy queued entry stays active"
        );
        let poison_contents = std::fs::read_to_string(&poison).unwrap();
        let parked: Vec<DlqEntry> = poison_contents
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].reading.timestamp.unix_seconds(), 200);

        // Next healthy reading drains the preserved old entry too.
        dlq.push(&[reading_at(300)]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        let last = inner.pushes().pop().unwrap();
        let timestamps: Vec<i64> = last.iter().map(|r| r.timestamp.unix_seconds()).collect();
        assert_eq!(timestamps, vec![100, 300]);
    }

    #[tokio::test]
    async fn three_401_auth_errors_do_not_poison_queue_then_201_drains() {
        let dir = TempDir::new().unwrap();
        // Results are popped from the END: NS002, NS002, NS002, then Ok.
        let unauthorized = || {
            Err(CoreError::Sink {
                message: "[NS002] unauthorized".into(),
            })
        };
        let inner = ScriptedSink::new(
            "ns",
            vec![Ok(()), unauthorized(), unauthorized(), unauthorized()],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        // Three consecutive 401s are retryable: the batch stays queued and
        // is never poisoned, then the next healthy push drains it.
        for attempt in 1..=3 {
            let result = if attempt == 1 {
                dlq.push(&[reading_at(100), reading_at(200)]).await
            } else {
                dlq.push(&[]).await
            };
            assert!(result.is_err(), "attempt {attempt}");
            assert_eq!(dlq.current_size().await, 2, "attempt {attempt}");
            assert!(!dir.path().join("dlq/ns.poison.jsonl").exists());
        }
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        let last = inner.pushes().pop().unwrap();
        assert_eq!(last.len(), 2);
    }

    #[tokio::test]
    async fn three_403_ns006_auth_errors_do_not_poison_queue_then_201_drains() {
        let dir = TempDir::new().unwrap();
        // Results are popped from the END: NS006, NS006, NS006, then Ok.
        let forbidden = || {
            Err(CoreError::Sink {
                message: "[NS006] forbidden".into(),
            })
        };
        let inner = ScriptedSink::new("ns", vec![Ok(()), forbidden(), forbidden(), forbidden()]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        for attempt in 1..=3 {
            let result = if attempt == 1 {
                dlq.push(&[reading_at(100), reading_at(200)]).await
            } else {
                dlq.push(&[]).await
            };
            assert!(result.is_err(), "attempt {attempt}");
            assert_eq!(dlq.current_size().await, 2, "attempt {attempt}");
            assert!(!dir.path().join("dlq/ns.poison.jsonl").exists());
        }
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        let last = inner.pushes().pop().unwrap();
        assert_eq!(last.len(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn poison_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new().unwrap();
        let existing = dir.path().join("existing.poison.jsonl");
        std::fs::write(&existing, "").unwrap();
        std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_poison(&existing, &[reading_at(100)]).unwrap();
        assert_eq!(
            std::fs::metadata(&existing).unwrap().permissions().mode() & 0o777,
            0o600,
            "existing poison file must be tightened to 0600"
        );

        let fresh = dir.path().join("fresh.poison.jsonl");
        append_poison(&fresh, &[reading_at(200)]).unwrap();
        assert_eq!(
            std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777,
            0o600,
            "new poison file must be created owner-only"
        );
    }

    // ---- Chunked, cancellation-safe drain -------------------------------

    #[tokio::test]
    async fn drain_is_chunked_and_persists_progress_between_chunks() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new(
            "ns",
            vec![
                Ok(()),          // call 5: 3rd cycle, chunk 2 (200)
                Ok(()),          // call 4: 3rd cycle, chunk 1 (500)
                retryable_err(), // call 3: 2nd cycle, chunk 2 fails
                Ok(()),          // call 2: 2nd cycle, chunk 1 (500) succeeds
                retryable_err(), // call 1: seeds the queue with 1200
            ],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 10_000).unwrap();
        let batch: Vec<Reading> = (0..1200).map(|i| reading_at(1_000 + i)).collect();

        let _ = dlq.push(&batch).await;
        assert_eq!(dlq.current_size().await, 1200);

        // 2nd cycle: chunk 1 delivered, chunk 2 fails → progress kept.
        let result = dlq.push(&[]).await;
        assert!(result.is_err());
        assert_eq!(dlq.current_size().await, 700, "500 drained, 700 remain");
        let contents = std::fs::read_to_string(dir.path().join("dlq/ns.jsonl")).unwrap();
        assert_eq!(contents.lines().count(), 700, "remainder persisted");
        let pushes = inner.pushes();
        assert_eq!(pushes[0].len(), 500, "seed push chunked too");
        assert_eq!(pushes[1].len(), 500);
        assert_eq!(pushes[2].len(), 500);
        // Oldest-first: the delivered chunk was ts 1000..1499.
        assert_eq!(pushes[1][0].timestamp.unix_seconds(), 1_000);
        assert_eq!(pushes[2][0].timestamp.unix_seconds(), 1_500);

        // 3rd cycle: remaining 700 drain in chunks of 500 + 200.
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert!(!dir.path().join("dlq/ns.jsonl").exists());
        let pushes = inner.pushes();
        assert_eq!(pushes[3].len(), 500);
        assert_eq!(pushes[4].len(), 200);
    }

    /// Inner sink for the cancellation test: call 1 fails retryably
    /// (seeds the queue), call 2 succeeds, call 3+ never resolves and
    /// signals that the drain reached it.
    struct HangingSink {
        calls: StdMutex<u32>,
        stalled: tokio::sync::Notify,
    }

    #[async_trait]
    impl Sink for HangingSink {
        fn name(&self) -> &'static str {
            "hang"
        }
        async fn push(&self, _readings: &[Reading]) -> Result<(), CoreError> {
            let n = {
                let mut c = self.calls.lock().unwrap();
                *c += 1;
                *c
            };
            match n {
                1 => retryable_err(),
                2 => Ok(()),
                _ => {
                    // Chunk 1 is delivered and persisted before the next
                    // chunk starts, so this is a well-defined cancel point.
                    self.stalled.notify_one();
                    std::future::pending().await
                }
            }
        }
    }

    #[tokio::test]
    async fn cancelled_drain_keeps_chunk_progress_persisted() {
        let dir = TempDir::new().unwrap();
        let inner = Arc::new(HangingSink {
            calls: StdMutex::new(0),
            stalled: tokio::sync::Notify::new(),
        });
        let dlq = DlqSink::open(inner.clone(), dir.path(), 10_000).unwrap();
        let batch: Vec<Reading> = (0..1200).map(|i| reading_at(1_000 + i)).collect();
        let _ = dlq.push(&batch).await; // seed: 1200 queued
        assert_eq!(dlq.current_size().await, 1200);

        // 2nd cycle: chunk 1 succeeds, chunk 2 stalls — drop the push
        // future there, like the poll loop's per-sink timeout does.
        let mut push = Box::pin(dlq.push(&[]));
        tokio::select! {
            () = inner.stalled.notified() => {}
            result = &mut push => panic!("push finished instead of stalling: {result:?}"),
        }
        drop(push);

        // Progress from chunk 1 survived the cancellation, on disk and
        // in memory.
        assert_eq!(dlq.current_size().await, 700);
        let contents = std::fs::read_to_string(dir.path().join("dlq/hang.jsonl")).unwrap();
        assert_eq!(contents.lines().count(), 700);
    }
}
