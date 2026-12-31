# Development guide

This guide covers the project layout, commands, and conventions for
contributors. For first-time setup and the pull-request checklist, see
[CONTRIBUTING.md](../CONTRIBUTING.md).

## Overview

Rust service: polls LibreLink Up, exposes glucose via HTTP, and pushes to
Nightscout and MQTT. Rust stable, edition 2024. Tokio + axum; config + serde
(TOML and environment overrides); clap for CLI.

`workspace.package.rust-version` in [Cargo.toml](../Cargo.toml) sets the
MSRV; `rust-toolchain.toml` selects the local toolchain. CI checks the MSRV
separately. The `mock-source` feature supplies an in-memory fixture for
credential-free tests.

## Commands

Use `task <name>` for project commands. [Taskfile.yml](../Taskfile.yml)
defines the feature matrix; `task --list` lists the shortcuts. The
check-on-push hook runs `task check`, or `bash scripts/check.sh` with the
same commands when go-task is not installed.

| Task | Purpose |
|---|---|
| `task setup` | Install fmt-on-commit and check-on-push hooks |
| `task clean` | Delete merged or remote-backed local branches (including squash-merged PRs when `gh` is available) and prune worktrees; reports dirty ones; needs go-task |
| `task build` / `task build-release` | Build with an embedded SBOM via cargo-auditable |
| `task build-all` | Build with LibreLink Up, Nightscout, and MQTT |
| `task test` | Run tests |
| `task test-production` | Run production-feature and minimal-build tests without Docker |
| `task test-all` | Run tests with all features (includes integration tests; needs Docker) |
| `task test-verbose` | Run tests with output |
| `task lint` | Lint default, all-feature, and minimal builds (warnings as errors; no Docker) |
| `task fmt` | Apply Rust formatting |
| `task fmt-check` | Check formatting without applying |
| `task audit` | Check dependencies with cargo-deny |
| `task check` | Check formatting, lint, and test production and minimal builds without Docker; leaves source files unchanged (`scripts/check.sh`) |
| `task check:full` | Full pre-PR gate with container tests and dependency audit; needs Docker and cargo-deny |
| `task run` / `task run-config` | Run with defaults or `config.toml` |
| `task docker` | Build container image `gluco-hub:dev` |
| `task release:dry` | Preview today's CalVer release (dry-run, no tag/push) |
| `task release` | Cut today's CalVer release (commits, tags, pushes) |
| `task release:patch` | Same-day hotfix release |

## Architecture

`gluco-hub-core/src/` holds domain types, `Source` and `Sink` traits, errors,
and the reading cache. Source pollers populate the cache and fan out to sinks;
the HTTP API reads from the cache.

- `gluco-hub/src/api/` — axum routes, authentication, and Clock View.
- `gluco-hub/src/sources/llu/` and `gluco-hub/src/sinks/` — LibreLink Up,
  Nightscout, and MQTT integrations.
- `gluco-hub/src/{main,config,metrics,dlq,sink_router,poll_status}.rs` —
  binary wiring, configuration, and runtime state.
- `gluco-hub/src/e2e_tests.rs` and `gluco-hub/src/integration_tests/` —
  wiremock tests and container-backed tests, respectively.
- `scripts/*-dryrun.sh` and `config.example.toml` — probes without an image
  build and configuration reference.
- `docs/ARCHITECTURE.md` and `docs/OPERATIONS.md` — data flow and runbook.

## Conventions

- **Issues:** Write GitHub issue titles, bodies, and comments in English.
- **Errors:** Use `thiserror` in libraries, with named fields and error codes,
  and `anyhow` only in `main.rs`. Propagate expected failures with `Result`
  and `?`. Outside tests, avoid `unwrap()`; use `expect()` only for a
  locally provable invariant, and explain it in the message.
- **Types:** Use newtypes for domain IDs (`PatientId`, `SourceId`) and enums
  for fixed sets (`Region`, `Trend`, `AuthMode`).
- **Files and state:** Use `PathBuf` and atomic writes via `tempfile`.
  Perform the operation and handle its result instead of checking first.
- **Logs and CLI:** Use structured `tracing` logs, with JSON in production.
  Reserve stdout for deliberate CLI results such as dry-run JSON. Never log
  secrets, tokens, or identifiable personal or health data, including patient
  IDs and glucose readings.
- **Secrets:** Use `SecretString` from `secrecy`. Inject values through
  `GLUCO_HUB__<SECTION>__<KEY>` overrides or supported secret-file settings
  such as `password_file`. Never put secret values in TOML.
- **Transport and dependencies:** Use rustls. Renovate maintains Cargo
  dependencies; use version ranges in manifests and exact resolutions in
  `Cargo.lock`. Pin toolchains, CI tools, and GitHub Actions. Run `task audit`
  for new dependencies.
- **Async:** Use `Arc` for shared ownership. Choose locks for the access
  pattern. Release synchronous lock guards before `.await`; move blocking I/O
  or substantial CPU work off async executor threads.
- **Validation:** Validate external input at the boundary. Configuration uses
  `validator`; enforce domain invariants with checked constructors or
  conversions.

## Validation and delivery

- After changing Rust code, Cargo manifests or lockfile, or the toolchain, run
  `task lint` and the affected tests before handoff. Lint covers default,
  all-feature, and minimal builds without running containers.
- For custom feature combinations, also lint and test the affected
  combination. Test error paths and rerun affected checks after changes.
  Preserve complete failure output.
- Use `task check` for the standard local gate and `task check:full` for full
  pre-PR verification. Documentation-only and read-only changes do not require
  Clippy. For workflow or task changes, validate syntax and exercise the
  changed commands.
- Keep changes focused. Deliver via feature branches and pull requests into
  `main`; never push directly to `main` or `master`. `main` is the only
  integration branch: there is no promotion branch and no `staging` remote.
- After a merge, run `task clean` to delete local branches whose work is
  already in `origin/main` and to prune stale worktrees. It keeps `main`, the
  current branch and checked-out worktrees, and only reports dirty ones.
- Add an entry under `## [Unreleased]` in [CHANGELOG.md](../CHANGELOG.md) for
  user-visible behavior changes.

## CI conventions

- **Timeouts:** Set `timeout-minutes` on every job. Use 5 minutes for format
  and static checks, 10 for MSRV, 15 for lint or unit tests, 20 for builds or
  scans, and 30 for container or multi-arch builds as starting points.
- **Egress:** Prefer `harden-runner` with `egress-policy: block` and explicit
  endpoints. Document why broader `audit` mode is needed, for example when
  jobs pull external container images. Typical Rust endpoints are
  `github.com:443`, `api.github.com:443`, `objects.githubusercontent.com:443`,
  `index.crates.io:443`, `static.crates.io:443`, `crates.io:443`, and
  `static.rust-lang.org:443`. Rust caches may also require
  `*.actions.githubusercontent.com:443` and `*.blob.core.windows.net:443`.
- **Grype:** Keep the `anchore/scan-action` severity cutoff aligned with
  `fail-on-severity` in [the Grype policy](../.grype.yaml).
- **zizmor:** Use bare workflow filenames in [ignore rules](../zizmor.yml).
- **Release tags:** Match the CalVer tags from
  [the release configuration](../release.toml). The
  [release workflow](../.github/workflows/release.yml) expects tags without a
  `v` prefix.
- **Test coverage:** The [CI workflow](../.github/workflows/ci.yml) tests
  production and minimal features, checks all-feature compilation, and runs
  container tests on PRs to `main`. Cover new production features in the
  production test matrix and all-feature build; keep container-dependent tests
  in the integration lane.
- **Tool versions:** Pin installed tools to specific versions and pin GitHub
  Actions to commit SHAs.

## Development notes

- Source wiring in [main.rs](../gluco-hub/src/main.rs) starts a separate
  `poll_loop_single` task for each source.
- When building MQTT test configurations, populate `per_source`,
  `client_cert_file`, and `client_key_file`. The
  [sink tests](../gluco-hub/src/sinks/mqtt/sink.rs) show the expected defaults.
- [Renovate](../renovate.json) disables Cargo manifest pin updates to preserve
  version ranges. Exact Cargo resolutions stay in `Cargo.lock`; keep Docker
  digests and GitHub Actions pinned.
- Lockfile maintenance PRs do not automerge (`renovate.json` sets
  `automerge: false`); they go through the normal review/merge gate. For a
  stale lockfile PR, use Renovate's rebase checkbox to refresh it.
- See [the release guide](RELEASING.md) for branch policy, versioning, and
  image channels.

## Feature scope

### Shipped

- **V1:** LibreLink Up source, Nightscout sink, and HTTP API with optional
  Bearer authentication.
- **V2:** MQTT v5 sink with Last Will, schema `v: 1`, and `_health` and
  `_stats` topics.
- **V3:** Home Assistant MQTT discovery, per-sink backfill, and a persistent
  dead-letter queue. See [the real-infrastructure checklist](V3_VALIDATION.md).
- **V4:** Clock View at `/` and `/clock`, clock state at `/clock/state`, and
  `/api/v1/status` for runtime status.
- **V5:** MQTT mTLS, JWT-as-password, and Tailscale MagicDNS via the local
  `tailscaled` HTTP API.

### Deferred

- Nightscout Socket.IO upstream (V6). The stub was removed; see
  [the extension guide](EXTENDING.md) for the verified wire contract.
- MQTT `_patients` publishing, TUI, webhook sink, parallel LibreLink Up and
  Nightscout upstreams, and Nightscout API v1 fallback.

## Read when relevant

- **New source or sink:** Read [the extension guide](EXTENDING.md) before
  adding a module, Cargo feature, and binary wiring.
- **External API contract:** Check claims against current official docs for
  LibreLink Up or Nightscout before changing the integration.
- **Releases and versioning:** Follow [the release guide](RELEASING.md); let
  `cargo release` update version numbers.
- **Configuration and operations:** See [ARCHITECTURE.md](ARCHITECTURE.md) and
  [OPERATIONS.md](OPERATIONS.md).
