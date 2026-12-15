# gluco-hub-rs

## Overview

Rust service: polls LibreLink Up, exposes glucose via HTTP, and pushes to Nightscout and MQTT.
Rust stable, edition 2024. Tokio + axum; config + serde (TOML and environment overrides); clap for CLI.
`workspace.package.rust-version` in `Cargo.toml` sets the MSRV; `rust-toolchain.toml` selects the local toolchain. CI checks the MSRV separately. The `mock-source` feature supplies an in-memory fixture for credential-free tests.

## Commands

Use `task <name>` for project commands. `Taskfile.yml` defines the feature matrix; `task --list` lists the shortcuts.
The check-on-push hook runs `task check`, or `bash scripts/check.sh` with the same commands when go-task is not installed.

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

`gluco-hub-core/src/` holds domain types, `Source` and `Sink` traits, errors, and the reading cache. Source pollers populate the cache and fan out to sinks; the HTTP API reads from the cache.

- `gluco-hub/src/api/` — axum routes, authentication, and Clock View.
- `gluco-hub/src/sources/llu/` and `gluco-hub/src/sinks/` — LibreLink Up, Nightscout, and MQTT integrations.
- `gluco-hub/src/{main,config,metrics,dlq,sink_router,poll_status}.rs` — binary wiring, configuration, and runtime state.
- `gluco-hub/src/e2e_tests.rs` and `gluco-hub/src/integration_tests/` — wiremock tests and container-backed tests, respectively.
- `scripts/*-dryrun.sh` and `config.example.toml` — probes without an image build and configuration reference.
- `docs/ARCHITECTURE.md` and `docs/OPERATIONS.md` — data flow and runbook.

## Conventions

- **Issues:** Write GitHub issue titles, bodies, and agent-authored comments in English.
- **Errors:** Use `thiserror` in libraries, with named fields and error codes, and `anyhow` only in `main.rs`. Propagate expected failures with `Result` and `?`. Outside tests, avoid `unwrap()`; use `expect()` only for a locally provable invariant, and explain it in the message.
- **Types:** Use newtypes for domain IDs (`PatientId`, `SourceId`) and enums for fixed sets (`Region`, `Trend`, `AuthMode`).
- **Files and state:** Use `PathBuf` and atomic writes via `tempfile`. Perform the operation and handle its result instead of checking first.
- **Logs and CLI:** Use structured `tracing` logs, with JSON in production. Reserve stdout for deliberate CLI results such as dry-run JSON. Never log secrets, tokens, or identifiable personal or health data, including patient IDs and glucose readings.
- **Secrets:** Use `SecretString` from `secrecy`. Inject values through `GLUCO_HUB__<SECTION>__<KEY>` overrides or supported secret-file settings such as `password_file`. Never put secret values in TOML.
- **Transport and dependencies:** Use rustls. Renovate maintains Cargo dependencies; use version ranges in manifests and exact resolutions in `Cargo.lock`. Pin toolchains, CI tools, and GitHub Actions. Run `task audit` for new dependencies.
- **Async:** Use `Arc` for shared ownership. Choose locks for the access pattern. Release synchronous lock guards before `.await`; move blocking I/O or substantial CPU work off async executor threads.
- **Validation:** Validate external input at the boundary. Configuration uses `validator`; enforce domain invariants with checked constructors or conversions.

## Validation and delivery

- After changing Rust code, Cargo manifests or lockfile, or the toolchain, run `task lint` and the affected tests before handoff. Lint covers default, all-feature, and minimal builds without running containers.
- For custom feature combinations, also lint and test the affected combination. Test error paths and rerun affected checks after changes. Preserve complete failure output.
- Use `task check` for the standard local gate and `task check:full` for full pre-PR verification. Documentation-only and read-only tasks do not require Clippy. For workflow or task changes, validate syntax and exercise the changed commands.
- Keep changes focused. Deliver via feature branches and PRs into `main`; never push directly to `main` or `master`. `main` is the only integration branch: there is no promotion branch and no `staging` remote.
- After a merge, run `task clean` to delete local branches whose work is already in `origin/main` and to prune stale worktrees. It keeps `main`, `staging` (a leftover protected until the owner removes it), the current branch and checked-out worktrees, and only reports dirty ones.
- Add an entry under `## [Unreleased]` in `CHANGELOG.md` for user-visible behavior changes. Keep this guide and its referenced docs with changes to the `CLAUDE.md` import.

## Read when relevant

- **New source or sink:** Read [the extension guide](docs/EXTENDING.md) before adding a module, Cargo feature, and binary wiring.
- **External API contract:** Check claims against current official docs for LibreLink Up or Nightscout before changing the integration.
- **CI workflows:** Follow [CI conventions](docs/agents/ci.md).
- **Feature scope:** Check [the roadmap](docs/agents/roadmap.md) for shipped and deferred integrations.
- **Source wiring, MQTT test config, or Renovate:** Read [development notes](docs/agents/development-notes.md).
- **Releases and versioning:** Follow [the release guide](docs/agents/releases.md); let `cargo release` update version numbers.
- **Tracking work:** Follow [the issue format](docs/agents/issue-tracker.md).
- **Project board:** Load the `projektboard` skill when the user explicitly requests it.
