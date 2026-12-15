# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

### Changed

- Load MQTT client certificates and private keys with the maintained rustls PEM parser.

### Fixed

- **`task clean`: recognize squash-merged branches** — `scripts/clean-git.sh`
  now also deletes a local branch when a merged PR for its head ref has a merge
  commit in `origin/main`, falling back to the existing rules if `gh` fails.
- **Git hooks: push gate works without go-task** — `.githooks/pre-push` runs
  `task check` when go-task is available and otherwise runs the same gate
  through `scripts/check.sh`, so the check is never skipped.
- **LLU: unusable authentication headers are rejected, not dropped** — a bearer
  token or account-id that cannot become an HTTP header value now fails with
  `[LLU011]` before any request is sent and triggers one token refresh, instead
  of sending the request without those headers.
- **DLQ: fatal sink errors no longer poison the queue** — terminally rejected
  pushes (`[NS002]`/`[NS003]`, e.g. HTTP 400/401) no longer enqueue the batch;
  already-queued entries are parked into `dlq/<sink>.poison.jsonl` after 3
  consecutive fatal failures (counted in `cgm_dlq_poisoned_total`), so fresh
  readings keep flowing.
- **DLQ: chunked, cancellation-safe drain** — large queues drain in chunks of
  500 with the remainder re-persisted after every chunk, so the poll loop's
  per-sink push timeout can no longer starve a big DLQ of all progress.
- **DLQ: persistence leaves the async runtime free** — snapshot writes,
  deletes and poison appends run on the blocking pool while the queue lock
  stays with the caller, so a slow or paused filesystem no longer occupies a
  Tokio worker; a cancelled push still finishes its started update in order.

## [2026.1206.1] - 2026-12-06

### Fixed

- Update the `latest` and `stable` container aliases after signing a final CalVer release.

## [2026.1206.0] - 2026-12-06

### Changed

- **Rust API:** `Reading::timestamp` now uses `gluco_hub_core::Timestamp`.
  The service preserves HTTP and DLQ timestamp strings and the existing
  MQTT/Nightscout epoch-millisecond fields.
