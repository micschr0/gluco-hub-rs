# Contributing to gluco-hub-rs

## Before you open a PR

Read [DISCLAIMER.md](./DISCLAIMER.md) first. We decline PRs that add clinical features, hosted services, or medical decision logic — those uses are out of scope.

For security-sensitive reports (credential leaks, auth bypass), use [SECURITY.md](./SECURITY.md); do not open a public issue.

## Development setup

You need only Rust ≥ 1.95 (edition 2024) and Cargo.

```bash
git clone https://github.com/micschr0/gluco-hub-rs.git
cd gluco-hub-rs
cargo build --all-features
```

Optional: [go-task](https://taskfile.dev) — run `task` to list the shortcuts.

Run `task setup` once to install the git hooks (`core.hooksPath` → `.githooks`):
a **pre-commit** hook rejects unformatted Rust (`cargo fmt --all --check`) and a
**pre-push** hook runs `task check`. This Docker-free gate checks formatting without
editing files, runs clippy with warnings-as-errors, and tests production features
and the minimal build. Editors that honour `.editorconfig` / `.vscode/settings.json`
also format Rust on save.

## Architecture

`gluco-hub-core/src/` holds domain types, `Source` and `Sink` traits, errors, and the reading cache. Source pollers populate the cache and fan out to sinks; the HTTP API reads from the cache.

- `gluco-hub/src/api/` — axum routes, authentication, and Clock View.
- `gluco-hub/src/sources/llu/` and `gluco-hub/src/sinks/` — LibreLink Up, Nightscout, and MQTT integrations.
- `gluco-hub/src/{main,config,metrics,dlq,sink_router,poll_status}.rs` — binary wiring, configuration, and runtime state.
- `gluco-hub/src/e2e_tests.rs` and `gluco-hub/src/integration_tests/` — wiremock tests and container-backed tests, respectively.
- `scripts/*-dryrun.sh` and `config.example.toml` — probes without an image build and configuration reference.
- `docs/ARCHITECTURE.md` and `docs/OPERATIONS.md` — data flow and runbook.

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

## Smoke-test before submitting

No LibreLink Up credentials needed:

```bash
bash scripts/smoke.sh
```

It starts the binary with a mock source, hits all three endpoints, verifies the 503-on-empty-cache path, and confirms graceful shutdown.

## Pre-PR checklist

```bash
task check:full                                         # local gate, all-feature tests and dependency audit
bash scripts/smoke.sh                                   # end-to-end binary test
```

Both must pass. `task check:full` requires `cargo-deny`; its container tests
(`task test-all`) require a working Docker daemon with writable storage.

## Commit style

[Conventional Commits](https://www.conventionalcommits.org/) — `type(scope): subject`.

Types used here: `feat`, `fix`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`.  
Scopes match the changed area: `llu`, `mqtt`, `nightscout`, `api`, `config`, `metrics`, `core`.

## Pull requests

- Branch from `main` and open PRs into `main`; never push directly to `main`.
- Keep changes focused. Run `task lint` and the affected tests after changing Rust code, Cargo manifests or the lockfile, or the toolchain; also check custom feature combinations.
- Add an entry under `## [Unreleased]` in `CHANGELOG.md` for user-visible behavior changes.
- PRs are squash-merged after review and passing CI.

## Code conventions

- **Errors:** Use `thiserror` in libraries, with named fields and error codes, and `anyhow` only in `main.rs`. Propagate expected failures with `Result` and `?`. Outside tests, avoid `unwrap()`; use `expect()` only for a locally provable invariant, and explain it in the message.
- **Types:** Use newtypes for domain IDs (`PatientId`, `SourceId`) and enums for fixed sets (`Region`, `Trend`, `AuthMode`).
- **Files and state:** Use `PathBuf` and atomic writes via `tempfile`. Perform the operation and handle its result instead of checking first.
- **Logs and CLI:** Use structured `tracing` logs, with JSON in production. Reserve stdout for deliberate CLI results such as dry-run JSON. Never log secrets, tokens, or identifiable personal or health data, including patient IDs and glucose readings.
- **Secrets:** Use `SecretString` from `secrecy`. Inject values through `GLUCO_HUB__<SECTION>__<KEY>` overrides or supported secret-file settings such as `password_file`. Never put secret values in TOML.
- **Transport and dependencies:** Use rustls. Renovate maintains Cargo dependencies; use version ranges in manifests and exact resolutions in `Cargo.lock`. Pin toolchains, CI tools, and GitHub Actions. Run `task audit` for new dependencies.
- **Async:** Use `Arc` for shared ownership. Choose locks for the access pattern. Release synchronous lock guards before `.await`; move blocking I/O or substantial CPU work off async executor threads.
- **Validation:** Validate external input at the boundary. Configuration uses `validator`; enforce domain invariants with checked constructors or conversions.
