// SPDX-License-Identifier: AGPL-3.0-or-later

use gluco_hub_core::Timestamp;

/// Snapshot of the poll-loop's most recent timing state.
///
/// Written by the poll task via `tokio::sync::watch::Sender<PollStatus>`
/// after every iteration (attempt and success/failure). Read by the
/// `GET /api/v1/status` handler via a cloned `Receiver`.
///
/// Two separate timestamps let caregivers distinguish:
/// - **poll failures** (attempt advances but success does not), vs.
/// - **sensor transmission gaps** (neither advances).
#[derive(Debug, Clone, Default)]
pub struct PollStatus {
    /// Set at the start of every `source.fetch_latest()` call,
    /// including iterations that end in a timeout or error.
    pub last_poll_attempt_at: Option<Timestamp>,

    /// Set only when `source.fetch_latest()` returns a
    /// non-empty `Ok(batch)` — i.e. the upstream API was reached and
    /// returned at least one measurement.
    pub last_successful_reading_at: Option<Timestamp>,

    /// Set when a poll attempt fails (error or timeout).
    /// Cleared (set to `None`) on the next successful reading.
    /// Used to derive `llu.connected` in `GET /api/v1/status`:
    /// `connected = last_poll_failed_at.is_none()` once a reading has been
    /// seen, so a single error after a long run correctly shows disconnected.
    pub last_poll_failed_at: Option<Timestamp>,

    /// Seconds until the next scheduled poll tick fires (best-effort
    /// estimate written after each tick).
    pub next_poll_in_secs: u64,

    /// Configured poll interval in seconds. Constant after startup;
    /// included in the response so clients need not read config separately.
    pub poll_interval_secs: u64,
}
