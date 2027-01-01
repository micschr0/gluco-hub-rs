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
//! Push errors are classified from the explicit HTTP status on
//! `CoreError::Sink` (set by `NightscoutSink`; transport, timeouts and
//! MQTT errors carry no status):
//!
//! - **HTTP 400/422 — content rejection.** A rejected multi-reading
//!   packet counts nobody: its readings stay queued and the packet size
//!   remembered for every unchanged reading version in it is halved for
//!   later polls. A singleton rejection counts once for that reading
//!   version `(timestamp, source_id, patient_id, glucose, trend)`; after
//!   [`REJECTION_THRESHOLD`] singleton rejections the reading is appended
//!   to `<queue>.poison.jsonl` (`cgm_dlq_poisoned_total`) and removed
//!   from the active queue. If the failed set is fully resolved by that
//!   discard the push returns `Ok` so the watermark advances; otherwise
//!   it returns `Err`. A poison write failure keeps the reading queued.
//! - **HTTP 413 — packet too large.** Never counted and never discarded:
//!   a multi-reading packet shrinks like a content rejection; a singleton
//!   is deferred with a warning and the run returns `Err`.
//! - **Everything else** (redirects 3xx, auth 401/403 `[NS002]`/`[NS006]`,
//!   404, 5xx, 429, transport, timeout, other statuses) is
//!   retryable/transient: readings stay queued with no rejection count and
//!   no packet shrink.
//!
//! A corrected reading (same timestamp/source/patient, different glucose
//! or trend) replaces the old queued version and starts with fresh
//! counters and packet size. Counters and packet-size split progress are
//! in-memory only and pruned for delivered, discarded and corrected
//! versions; they are lost on restart.
//!
//! The poison file is an operator artifact — never read back by the
//! service; on Unix it is created and kept owner-only (`0600`) because
//! entries contain patient IDs and glucose readings.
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

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use gluco_hub_core::{CoreError, Reading, Sink, Trend};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

use crate::metrics;

/// Max readings handed to the inner sink per `push` call while draining.
/// Keeps each chunk comfortably inside the poll loop's per-sink timeout
/// so a large queue makes persisted progress every cycle instead of
/// timing out on one giant POST.
const DRAIN_CHUNK_SIZE: usize = 500;

/// Individual singleton content rejections before an unchanged reading
/// version is discarded into the poison file.
const REJECTION_THRESHOLD: u32 = 3;

/// Identity plus content of one reading version. Corrected content is a
/// fresh version with its own rejection count and packet-size progress.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VersionKey {
    timestamp: gluco_hub_core::Timestamp,
    source_id: String,
    patient_id: String,
    glucose_bits: u64,
    trend: Trend,
}

fn version_key(r: &Reading) -> VersionKey {
    VersionKey {
        timestamp: r.timestamp,
        source_id: r.source_id.as_str().to_string(),
        patient_id: r.patient_id.as_str().to_string(),
        glucose_bits: r.glucose.get().to_bits(),
        trend: r.trend,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SinkFailureKind {
    Retryable,
    ContentRejected,
    PacketTooLarge,
}

fn classify_sink_error(err: &CoreError) -> SinkFailureKind {
    let CoreError::Sink {
        status: Some(status),
        ..
    } = err
    else {
        return SinkFailureKind::Retryable;
    };
    match status {
        400 | 422 => SinkFailureKind::ContentRejected,
        413 => SinkFailureKind::PacketTooLarge,
        _ => SinkFailureKind::Retryable,
    }
}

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
    /// Singleton 400/422 rejection count per unchanged reading version.
    rejections: HashMap<VersionKey, u32>,
    /// Maximum packet size reached per unchanged reading version after a
    /// rejected multi-reading packet. In-memory only (see module docs).
    packet_limits: HashMap<VersionKey, usize>,
}

impl DlqState {
    /// Drop counters and split progress for versions no longer waiting in
    /// the active queue (delivered, discarded, corrected or evicted).
    fn prune_version_state(&mut self) {
        let active: HashSet<VersionKey> = self.queue.iter().map(version_key).collect();
        self.rejections.retain(|key, _| active.contains(key));
        self.packet_limits.retain(|key, _| active.contains(key));
    }
}

pub struct DlqSink {
    inner: Arc<dyn Sink>,
    name: &'static str,
    file_path: PathBuf,
    /// Sidecar file for readings discarded after repeated content rejections.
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
                rejections: HashMap::new(),
                packet_limits: HashMap::new(),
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
        failed_packet_len: usize,
        pre_queue_len: usize,
    ) -> Result<(), CoreError> {
        let kind = classify_sink_error(&err);
        state.queue = remaining;
        state.prune_version_state();
        let mut resolved_by_discard = false;
        match kind {
            SinkFailureKind::Retryable => {}
            SinkFailureKind::PacketTooLarge if failed_packet_len == 1 => {
                warn!(
                    sink = self.name,
                    "dlq: singleton reading rejected as too large (413), keeping for retry"
                );
            }
            SinkFailureKind::PacketTooLarge => {
                shrink_packet_limits(&mut state.packet_limits, &state.queue[..failed_packet_len]);
                warn!(
                    sink = self.name,
                    packet_len = failed_packet_len,
                    "dlq: packet rejected as too large (413), retrying later in smaller packets"
                );
            }
            SinkFailureKind::ContentRejected if failed_packet_len > 1 => {
                shrink_packet_limits(&mut state.packet_limits, &state.queue[..failed_packet_len]);
                warn!(
                    sink = self.name,
                    packet_len = failed_packet_len,
                    "dlq: multi-reading packet rejected, retrying later in smaller packets"
                );
            }
            SinkFailureKind::ContentRejected => {
                let reading = state.queue[0].clone();
                let key = version_key(&reading);
                let rejections = {
                    let count = state.rejections.entry(key.clone()).or_insert(0);
                    *count = (*count + 1).min(REJECTION_THRESHOLD);
                    *count
                };
                if rejections >= REJECTION_THRESHOLD {
                    let poison_path = self.poison_path.clone();
                    let entry = reading.clone();
                    let appended = self
                        .run_storage(move || append_poison(&poison_path, &[entry]))
                        .await
                        .unwrap_or_else(|| {
                            Err(std::io::Error::other("dlq poison storage task failed"))
                        });
                    match appended {
                        Ok(()) => {
                            warn!(
                                sink = self.name,
                                rejections,
                                path = %self.poison_path.display(),
                                "dlq: discarded repeatedly rejected reading into poison file"
                            );
                            ::metrics::counter!(metrics::COUNTER_DLQ_POISONED, "sink" => self.name)
                                .increment(1);
                            state.rejections.remove(&key);
                            state.packet_limits.remove(&key);
                            state.queue.remove(0);
                            resolved_by_discard = true;
                        }
                        Err(io_err) => {
                            warn!(
                                sink = self.name,
                                error = %io_err,
                                "dlq: failed to write poison file, keeping reading for retry"
                            );
                        }
                    }
                } else {
                    debug!(
                        sink = self.name,
                        rejections, "dlq: singleton reading rejected"
                    );
                }
            }
        }

        let capped = enforce_cap(std::mem::take(&mut state.queue), self.max_entries);
        let evicted = capped.1;
        state.queue = capped.0;
        state.prune_version_state();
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
            failure = ?kind,
            "dlq: sink failed, queue persisted"
        );
        if resolved_by_discard {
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
        let final_set = merge_dedup(&guard.queue, batch);

        // If the merged set is empty, there's nothing to push and
        // nothing to write — fast path for the steady state where DLQ
        // is empty and the SinkRouter filter happened to drop everything.
        if final_set.is_empty() {
            guard.queue = Vec::new();
            guard.rejections.clear();
            guard.packet_limits.clear();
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
        guard.prune_version_state();
        while !guard.queue.is_empty() {
            let n = next_packet_len(&guard.queue, &guard.packet_limits);
            let push = self.inner.push(&guard.queue[..n]);
            let result = if let Some(timeout) = self.delivery_timeout {
                tokio::time::timeout(timeout, push)
                    .await
                    .unwrap_or_else(|_| {
                        Err(CoreError::Sink {
                            message: "[TIMEOUT] sink delivery timed out".into(),
                            status: None,
                        })
                    })
            } else {
                push.await
            };
            if let Err(e) = result {
                let remaining = std::mem::take(&mut guard.queue);
                return self
                    .handle_failed_push(&mut guard, e, remaining, n, pre_queue_len)
                    .await;
            }
            // Chunk delivered — persist the shrunk remainder before the
            // next delivery await so cancellation cannot roll progress back.
            guard.queue.drain(..n);
            guard.prune_version_state();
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
        self.update_depth(pre_queue_len, 0);
        Ok(())
    }
}

/// Remove the queue file, tolerating "already gone".
fn remove_file_best_effort(path: &std::path::Path, name: &'static str) {
    if let Err(e) = std::fs::remove_file(path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(sink = name, error = %e, "dlq: failed to remove queue file");
    }
}

/// Next packet size: at most `DRAIN_CHUNK_SIZE` and never above the
/// remembered split limit of any reading included in the packet.
fn next_packet_len(queue: &[Reading], limits: &HashMap<VersionKey, usize>) -> usize {
    let mut n = queue.len().min(DRAIN_CHUNK_SIZE);
    let mut checked = 0;
    while checked < n {
        if let Some(limit) = limits.get(&version_key(&queue[checked])) {
            n = n.min((*limit).max(1));
        }
        checked += 1;
    }
    n.max(1)
}

/// Remember half the rejected packet size for every reading version in it.
fn shrink_packet_limits(limits: &mut HashMap<VersionKey, usize>, packet: &[Reading]) {
    let next = (packet.len() / 2).max(1);
    for reading in packet {
        limits
            .entry(version_key(reading))
            .and_modify(|limit| *limit = (*limit).min(next))
            .or_insert(next);
    }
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

    fn reading_with(secs: i64, glucose: f64, trend: Trend) -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::from_unix_seconds(secs).unwrap(),
            glucose: GlucoseMgDl::new(glucose).unwrap(),
            trend,
        }
    }

    fn sink_err(message: &str, status: Option<u16>) -> Result<(), CoreError> {
        Err(CoreError::Sink {
            message: message.to_string(),
            status,
        })
    }

    fn retryable_err() -> Result<(), CoreError> {
        sink_err("[NS004] 5xx", Some(503))
    }

    fn status_err(status: u16) -> Result<(), CoreError> {
        sink_err(&format!("[NS003] unexpected status {status}"), Some(status))
    }

    fn metric_value(
        handle: &metrics_exporter_prometheus::PrometheusHandle,
        name: &str,
        sink: &str,
    ) -> f64 {
        let prefix = format!("{name}{{sink=\"{sink}\"}}");
        handle
            .render()
            .lines()
            .find_map(|line| {
                let rest = line.strip_prefix(&prefix)?;
                rest.split_whitespace().next()?.parse::<f64>().ok()
            })
            .unwrap_or(0.0)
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
                    status: None,
                }))
        }
    }

    /// Rejects any packet containing the designated bad reading with 400.
    struct ContentRejectingSink {
        name: &'static str,
        bad: VersionKey,
        pushes: StdMutex<Vec<Vec<Reading>>>,
    }

    impl ContentRejectingSink {
        fn new(name: &'static str, bad: &Reading) -> Arc<Self> {
            Arc::new(Self {
                name,
                bad: version_key(bad),
                pushes: StdMutex::new(Vec::new()),
            })
        }

        fn pushes(&self) -> Vec<Vec<Reading>> {
            self.pushes.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Sink for ContentRejectingSink {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn push(&self, readings: &[Reading]) -> Result<(), CoreError> {
            self.pushes.lock().unwrap().push(readings.to_vec());
            if readings.iter().any(|r| version_key(r) == self.bad) {
                status_err(400)
            } else {
                Ok(())
            }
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
                status: None,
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
                status: Some(503),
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
                    status: None,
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
                status: None,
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
                    status: None,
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

    // ---- Content rejection, packet splitting & poison entries -----------

    #[tokio::test]
    async fn mixed_packet_isolates_only_bad_reading_after_three_singleton_rejections() {
        let dir = TempDir::new().unwrap();
        let handle = crate::metrics::init_recorder().expect("metrics recorder");
        let good_old = reading_at(100);
        let bad = reading_at(200);
        let good_new = reading_at(300);
        let inner = ContentRejectingSink::new("mixed", &bad);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/mixed.poison.jsonl");
        let batch = [good_old.clone(), bad.clone(), good_new.clone()];

        // First poll: 3-reading packet rejected → shrink to singletons, no count.
        assert!(dlq.push(&batch).await.is_err());
        assert_eq!(dlq.current_size().await, 3);
        assert!(!poison.exists());
        {
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
            assert_eq!(state.packet_limits.len(), 3);
            assert!(state.packet_limits.values().all(|&limit| limit == 1));
        }

        // Second poll: oldest good singleton delivers, then bad singleton counts 1.
        assert!(dlq.push(&[]).await.is_err());
        assert_eq!(dlq.current_size().await, 2);
        assert!(!poison.exists());
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.values().sum::<u32>(), 1);
        }

        // Third poll: bad singleton counts 2.
        assert!(dlq.push(&[]).await.is_err());
        assert_eq!(dlq.current_size().await, 2);
        assert!(!poison.exists());
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.values().sum::<u32>(), 2);
        }

        // Fourth poll: bad singleton counts 3 → discarded, push Ok despite good_new queued.
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 1);
        let parked: Vec<DlqEntry> = std::fs::read_to_string(&poison)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].reading.timestamp.unix_seconds(), 200);
        assert_eq!(
            metric_value(&handle, metrics::COUNTER_DLQ_POISONED, "mixed"),
            1.0
        );

        // Fifth poll drains good_new; poison entry is never re-sent.
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        let delivered: Vec<Vec<i64>> = inner
            .pushes()
            .iter()
            .map(|packet| packet.iter().map(|r| r.timestamp.unix_seconds()).collect())
            .collect();
        assert_eq!(
            delivered,
            vec![
                vec![100, 200, 300],
                vec![100],
                vec![200],
                vec![200],
                vec![200],
                vec![300],
            ]
        );
    }

    #[tokio::test]
    async fn third_singleton_rejection_writes_poison_metric_and_removes_reading() {
        let dir = TempDir::new().unwrap();
        let handle = crate::metrics::init_recorder().expect("metrics recorder");
        let inner = ScriptedSink::new(
            "third",
            vec![status_err(400), status_err(400), status_err(400)],
        );
        let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/third.poison.jsonl");

        assert!(dlq.push(&[reading_at(100)]).await.is_err());
        assert_eq!(dlq.current_size().await, 1);
        assert!(!poison.exists());
        assert!(dlq.push(&[]).await.is_err());
        assert_eq!(dlq.current_size().await, 1);
        assert!(!poison.exists());
        assert_eq!(
            metric_value(&handle, metrics::COUNTER_DLQ_POISONED, "third"),
            0.0
        );

        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert!(!dir.path().join("dlq/third.jsonl").exists());
        assert_eq!(std::fs::read_to_string(&poison).unwrap().lines().count(), 1);
        assert_eq!(
            metric_value(&handle, metrics::COUNTER_DLQ_POISONED, "third"),
            1.0
        );
    }

    #[tokio::test]
    async fn http_400_and_422_singleton_rejections_count_together() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new(
            "ns",
            vec![status_err(400), status_err(422), status_err(400)],
        );
        let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");

        assert!(dlq.push(&[reading_at(100)]).await.is_err());
        assert!(dlq.push(&[]).await.is_err());
        assert_eq!(dlq.current_size().await, 1);
        assert!(!poison.exists());

        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert_eq!(std::fs::read_to_string(poison).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn http_413_shrinks_packets_without_counting_and_never_discards_singleton() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", (0..6).map(|_| status_err(413)).collect());
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        let batch: Vec<Reading> = (0..4).map(|i| reading_at(100 + i)).collect();

        assert!(dlq.push(&batch).await.is_err());
        {
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
            assert!(state.packet_limits.values().all(|&limit| limit == 2));
        }
        assert!(dlq.push(&[]).await.is_err());
        {
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
        }
        let sizes: Vec<usize> = inner.pushes().iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![4, 2], "multi-reading 413 packets shrink");

        for _ in 0..3 {
            assert!(dlq.push(&[]).await.is_err());
            assert_eq!(dlq.current_size().await, 4);
            assert!(!poison.exists());
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
        }
        let sizes: Vec<usize> = inner.pushes().iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![4, 2, 1, 1, 1]);
    }

    #[tokio::test]
    async fn other_ns003_statuses_are_retryable_and_never_count() {
        for status in [302, 404] {
            let dir = TempDir::new().unwrap();
            let inner = ScriptedSink::new(
                "ns",
                vec![
                    Ok(()),
                    status_err(status),
                    status_err(status),
                    status_err(status),
                ],
            );
            let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
            let poison = dir.path().join("dlq/ns.poison.jsonl");

            assert!(
                dlq.push(&[reading_at(100)]).await.is_err(),
                "status {status}"
            );
            for attempt in 2..=3 {
                assert!(
                    dlq.push(&[]).await.is_err(),
                    "status {status} attempt {attempt}"
                );
            }
            assert_eq!(dlq.current_size().await, 1);
            assert!(!poison.exists(), "status {status} must never poison");
            {
                let state = dlq.state.lock().await;
                assert!(state.rejections.is_empty());
                assert!(state.packet_limits.is_empty());
            }
            dlq.push(&[]).await.unwrap();
            assert_eq!(dlq.current_size().await, 0);
        }
    }

    #[tokio::test]
    async fn transient_500_429_and_transport_failures_never_count_or_shrink() {
        let cases = [
            ("500", Some(500), "[NS004] transient"),
            ("429", Some(429), "[NS004] transient"),
            ("transport", None, "[NS001] transport"),
        ];
        for (name, status, message) in cases {
            let dir = TempDir::new().unwrap();
            let inner = ScriptedSink::new(
                "ns",
                vec![
                    Ok(()),
                    sink_err(message, status),
                    sink_err(message, status),
                    sink_err(message, status),
                ],
            );
            let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
            let poison = dir.path().join("dlq/ns.poison.jsonl");

            assert!(
                dlq.push(&[reading_at(100), reading_at(200)]).await.is_err(),
                "{name}"
            );
            assert!(dlq.push(&[]).await.is_err(), "{name}");
            assert!(dlq.push(&[]).await.is_err(), "{name}");
            assert_eq!(dlq.current_size().await, 2, "{name}");
            assert!(!poison.exists(), "{name}");
            {
                let state = dlq.state.lock().await;
                assert!(state.rejections.is_empty(), "{name}");
                assert!(state.packet_limits.is_empty(), "{name}");
            }
            dlq.push(&[]).await.unwrap();
            assert_eq!(dlq.current_size().await, 0, "{name}");
        }
    }

    #[tokio::test]
    async fn halving_progresses_across_polls_and_counts_at_most_one_reading_per_run() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new(
            "ns",
            vec![status_err(400), status_err(400), status_err(400)],
        );
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        let batch: Vec<Reading> = (0..4).map(|i| reading_at(100 + i)).collect();

        assert!(dlq.push(&batch).await.is_err()); // 4 → limit 2
        {
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
            assert!(state.packet_limits.values().all(|&limit| limit == 2));
        }
        assert!(dlq.push(&[]).await.is_err()); // 2 → limit 1 for first two
        {
            let state = dlq.state.lock().await;
            assert!(state.rejections.is_empty());
        }
        assert!(dlq.push(&[]).await.is_err()); // singleton → count only first
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.len(), 1);
            assert_eq!(state.rejections.values().sum::<u32>(), 1);
        }
        assert_eq!(dlq.current_size().await, 4);
        assert!(!poison.exists());
        let sizes: Vec<usize> = inner.pushes().iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![4, 2, 1]);
    }

    #[test]
    fn version_key_distinguishes_glucose_and_trend_corrections() {
        let base = reading_with(100, 110.0, Trend::Flat);
        let glucose_changed = reading_with(100, 120.0, Trend::Flat);
        let trend_changed = reading_with(100, 110.0, Trend::SingleUp);
        assert_ne!(version_key(&base), version_key(&glucose_changed));
        assert_ne!(version_key(&base), version_key(&trend_changed));
        assert_eq!(version_key(&base), version_key(&base.clone()));
    }

    #[tokio::test]
    async fn content_correction_resets_rejection_count() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", (0..5).map(|_| status_err(400)).collect());
        let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        let old = reading_with(100, 110.0, Trend::Flat);
        let corrected = reading_with(100, 120.0, Trend::SingleUp);

        assert!(dlq.push(std::slice::from_ref(&old)).await.is_err());
        assert!(dlq.push(&[]).await.is_err());
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.get(&version_key(&old)), Some(&2));
        }
        assert!(dlq.push(std::slice::from_ref(&corrected)).await.is_err());
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.len(), 1);
            assert_eq!(state.rejections.get(&version_key(&corrected)), Some(&1));
            assert!(!state.rejections.contains_key(&version_key(&old)));
        }
        assert!(!poison.exists());
        assert!(dlq.push(&[]).await.is_err());
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        let parked: Vec<DlqEntry> = std::fs::read_to_string(&poison)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(parked.len(), 1);
        assert_eq!(parked[0].reading.glucose.get(), 120.0);
        assert_eq!(parked[0].reading.trend, Trend::SingleUp);
    }

    #[tokio::test]
    async fn content_correction_resets_packet_split_state() {
        let dir = TempDir::new().unwrap();
        let inner = ScriptedSink::new("ns", vec![Ok(()), status_err(400)]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        let old = [
            reading_with(100, 110.0, Trend::Flat),
            reading_with(200, 110.0, Trend::Flat),
        ];
        assert!(dlq.push(&old).await.is_err());
        {
            let state = dlq.state.lock().await;
            assert!(state.packet_limits.values().all(|&limit| limit == 1));
        }

        let corrected = [
            reading_with(100, 120.0, Trend::Flat),
            reading_with(200, 120.0, Trend::Flat),
        ];
        dlq.push(&corrected).await.unwrap();
        let sizes: Vec<usize> = inner.pushes().iter().map(Vec::len).collect();
        assert_eq!(
            sizes,
            vec![2, 2],
            "corrected versions start at normal packet size"
        );
        assert_eq!(dlq.current_size().await, 0);
        let state = dlq.state.lock().await;
        assert!(state.rejections.is_empty());
        assert!(state.packet_limits.is_empty());
    }

    #[tokio::test]
    async fn restart_clears_rejection_counters() {
        let dir = TempDir::new().unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        {
            let inner = ScriptedSink::new("ns", (0..2).map(|_| status_err(400)).collect());
            let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
            assert!(dlq.push(&[reading_at(100)]).await.is_err());
            assert!(dlq.push(&[]).await.is_err());
            assert_eq!(dlq.current_size().await, 1);
        }

        let inner = ScriptedSink::new("ns", (0..3).map(|_| status_err(400)).collect());
        let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
        assert_eq!(dlq.current_size().await, 1);
        for attempt in 1..=2 {
            assert!(
                dlq.push(&[]).await.is_err(),
                "post-restart attempt {attempt}"
            );
            assert!(!poison.exists(), "post-restart attempt {attempt}");
        }
        {
            let state = dlq.state.lock().await;
            assert_eq!(state.rejections.values().sum::<u32>(), 2);
        }
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert_eq!(std::fs::read_to_string(&poison).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn restart_clears_packet_split_state() {
        let dir = TempDir::new().unwrap();
        {
            let inner = ScriptedSink::new("ns", vec![status_err(400)]);
            let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();
            assert!(dlq.push(&[reading_at(100), reading_at(200)]).await.is_err());
            let state = dlq.state.lock().await;
            assert!(state.packet_limits.values().all(|&limit| limit == 1));
        }

        let inner = ScriptedSink::new("ns", vec![Ok(())]);
        let dlq = DlqSink::open(inner.clone(), dir.path(), 1000).unwrap();
        dlq.push(&[]).await.unwrap();
        let sizes: Vec<usize> = inner.pushes().iter().map(Vec::len).collect();
        assert_eq!(sizes, vec![2], "restart starts at normal packet size");
    }

    #[tokio::test]
    async fn poison_write_failure_keeps_reading_for_retry() {
        let dir = TempDir::new().unwrap();
        let poison = dir.path().join("dlq/ns.poison.jsonl");
        std::fs::create_dir_all(&poison).unwrap();
        let inner = ScriptedSink::new("ns", (0..4).map(|_| status_err(400)).collect());
        let dlq = DlqSink::open(inner, dir.path(), 1000).unwrap();

        assert!(dlq.push(&[reading_at(100)]).await.is_err());
        assert!(dlq.push(&[]).await.is_err());
        assert!(
            dlq.push(&[]).await.is_err(),
            "poison write failure still returns Err"
        );
        assert_eq!(
            dlq.current_size().await,
            1,
            "reading retained after poison write failure"
        );
        let queue = dir.path().join("dlq/ns.jsonl");
        assert_eq!(std::fs::read_to_string(&queue).unwrap().lines().count(), 1);

        std::fs::remove_dir(&poison).unwrap();
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert_eq!(std::fs::read_to_string(&poison).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn three_401_auth_errors_do_not_poison_queue_then_201_drains() {
        let dir = TempDir::new().unwrap();
        // Results are popped from the END: NS002, NS002, NS002, then Ok.
        let unauthorized = || {
            Err(CoreError::Sink {
                message: "[NS002] unauthorized".into(),
                status: Some(401),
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
                status: Some(403),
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
