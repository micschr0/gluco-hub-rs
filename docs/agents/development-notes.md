# Development notes

- Source wiring in [main.rs](../../gluco-hub/src/main.rs) starts a separate `poll_loop_single` task for each source.
- When building MQTT test configurations, populate `per_source`, `client_cert_file`, and `client_key_file`. The [sink tests](../../gluco-hub/src/sinks/mqtt/sink.rs) show the expected defaults.
- [Renovate](../../renovate.json) disables Cargo manifest pin updates to preserve version ranges. Exact Cargo resolutions stay in `Cargo.lock`; keep Docker digests and GitHub Actions pinned.
- Lockfile maintenance PRs do not automerge (`renovate.json` sets `automerge: false`); they go through the normal review/merge gate. For a stale lockfile PR, use Renovate's rebase checkbox to refresh it.
- See [the release guide](releases.md) for branch policy, versioning, and image channels.
