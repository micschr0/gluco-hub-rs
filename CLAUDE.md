# gluco-hub

Rust service: polls LibreLink Up, exposes glucose via HTTP, pushes to Nightscout.

## Stack

Rust stable, edition 2024. Tokio + axum. reqwest with rustls (no OpenSSL). thiserror in libraries, anyhow at the binary boundary. tracing + tracing-subscriber (JSON logs). config + serde (TOML + ENV overrides). secrecy for secret strings. validator for boundary checks. clap for CLI.

Always latest minor versions via Renovate. No exact pins outside `Cargo.lock`.

MSRV 1.95 (`Cargo.toml` workspace `rust-version`, checked in CI via `cargo +1.95 check`); the local dev channel is pinned to 1.97 in `rust-toolchain.toml`. Both must move together. Optional `mock-source` feature replaces LLU with an in-memory fixture for offline tests.

## Architecture

Workspace, two crates:

- `gluco-hub-core` — domain types, `Source`/`Sink` traits, errors
- `gluco-hub` — binary, axum API, config, wiring

Flow: LibreLink Up → Source poller → in-memory reading cache → fan-out to Nightscout sink and HTTP API.

Trait-based design — adding a source or sink means one new file and a Cargo feature. V1 shipped LLU source + Nightscout sink; V2 added MQTT v5. See Roadmap below for what's next.

## Commands

Use `task <name>` (Taskfile.yml) for the canonical workflow shortcuts:

- One-time setup: `task setup` — installs `.githooks` (fmt on commit, `task check` on push)
- Local gate: `task check` — checks formatting without edits, lints, and runs production-feature and minimal-build tests without Docker
- Full gate: `task check:full` — adds all-feature tests and the dependency audit; requires `cargo-deny`
- Test all features: `task test-all` (`cargo test --all-features`). Both `task test-all` and `task check:full` need a working Docker daemon with writable storage.
- Build: `cargo auditable build` / `--release` (Taskfile default; plain `cargo build` skips the SBOM)
- Build with all sinks: `cargo build --features "source-llu sink-nightscout sink-mqtt"`
- Test: `cargo test`
- Lint: `cargo clippy --all-targets -- -D warnings`
- Format: `cargo fmt --all`
- Run: `cargo run -- run`
- Run with config: `cargo run -- run -c config.toml`
- Audit: `cargo deny check`
- Container build: `docker build -t gluco-hub:dev .`

## Conventions

**Errors**: `thiserror` in libraries with named fields and error codes. `anyhow` only in `main.rs`. Never `unwrap()` outside `#[cfg(test)]` — use `expect("reason")` or `?`.

**Types**: Newtypes for all IDs (`PatientId`, `SourceId`, `ApiToken`). Enums for fixed sets (`Region`, `Trend`, `AuthMode`). Never raw `String` for domain IDs, never magic strings for fixed sets.

**Files & state**: Atomic writes via `tempfile`. Paths as `PathBuf`, not `String`. No check-then-act patterns (TOCTOU).

**Logs**: `tracing` only — no `println!` outside `main`. JSON output in production with structured fields like `error_code`. Never log secrets, tokens, or PII.

**Secrets**: Wrap in `SecretString` from `secrecy` crate. Secrets are injected via `GLUCO_HUB__<SECTION>__<KEY>` env vars (e.g. `GLUCO_HUB__SOURCE__LLU__PASSWORD=secret`) or via `password_file`. Never embed secret values in TOML.

**Config ENV overrides**: Any TOML key can be overridden at runtime with `GLUCO_HUB__<SECTION>__<KEY>` (double-underscore delimited), e.g. `GLUCO_HUB__HTTP__BIND=0.0.0.0:9090`. Useful in containers without mounted config files.

**Async**: `Arc<RwLock<...>>` for read-heavy state (cache), `Arc<Mutex<...>>` for write-heavy. No blocking calls inside async functions.

**Validation**: All config and external input validated at the boundary with `validator`.

## Files map

- `gluco-hub-core/src/{model,source,sink,error,cache,mock}.rs` — domain layer
- `gluco-hub/src/{main,config,metrics,dlq,sink_router,poll_status}.rs` — binary, routing, DLQ
- `gluco-hub/src/api/{mod,health,glucose,auth,metrics,status,clock}.rs` — axum routes
- `gluco-hub/src/sources/llu/` — LibreLink Up source impl
- `gluco-hub/src/sinks/{nightscout,mqtt}/` — Nightscout and MQTT sink impls
- `gluco-hub/src/e2e_tests.rs` — integration tests (wiremock)
- `gluco-hub/src/integration_tests/` — container-backed tests (`--features integration-tests`)
- `scripts/*-dryrun.sh` — offline LLU/NS verification, no image build
- `config.example.toml` — config schema reference
- `docs/ARCHITECTURE.md` — Mermaid data-flow and sequence diagrams
- `docs/EXTENDING.md` — how to add a new Source or Sink (read before scaffolding)
- `docs/OPERATIONS.md` — runbook for deployment, backup, monitoring

## Don'ts

- No `unwrap()` outside tests
- No `println!` for output — use `tracing`
- No OpenSSL — rustls everywhere
- No new dependencies without `cargo deny check` passing
- No secrets in TOML — only ENV variable names referenced
- No PII in logs — IDs only

## Roadmap

- **V1** ✓: LLU source + Nightscout sink + HTTP API + optional Bearer
- **V2** ✓: MQTT sink (v5, LWT, schema `v: 1`, topics `_health` and `_stats`)
- **V3** ✓: HA MQTT auto-discovery, per-sink watermark backfill (SinkRouter), persistent DLQ (DlqSink). Pre-merge gate: `docs/V3_VALIDATION.md` checklist run against real infrastructure with the `:main` image (or a `:sha-<short>` snapshot).
- **V4** ✓: Clock View (`GET /` serves `clock.html` directly — no redirect, HA Ingress-safe; plus `GET /clock`, `/clock/state`) and `GET /api/v1/status` backed by live atomics (MQTT connected, DLQ depth, `last_poll_failed_at`).
- **V5** ✓: mTLS for MQTT, JWT-as-password, Tailscale MagicDNS discovery (shipped 2026.606.0). Tailscale resolves via the local `tailscaled` HTTP API at startup — the lighter approach that shipped instead of the originally-planned embedded `tailscale-rs`.
- **Deferred** (revisit when a concrete use case emerges):
  - NS-Socket source (V6) — Nightscout as upstream via Socket.IO. The stubbed
    scaffold from #45 was removed 2026-08-15 (it only ever returned `NSS001`);
    the verified wire contract survives in `docs/EXTENDING.md`.
  - MQTT `_patients` publisher — `publish_patients` / `PatientSummary` removed
    2026-08-15, unreachable since the wiring was deferred 2026-06-07.
  - TUI
  - Webhook sink
  - Multi-source routing (LLU + NS-Socket simultaneously)
  - NS v1 fallback

## Agent rules

- Small, focused changes. One concern per task.
- Test error paths explicitly, not just happy paths.
- Run `cargo clippy --all-targets -- -D warnings` before finishing any task.
- Before pushing, `task check` and `task test-all` must pass. The hook runs `task check`; run `task test-all` separately.
- On the agent host, the canonical super-board gate lives under
  `/home/agent/.local/share/super-board/instances/<slug>/`. Its filesystem needs
  roughly 1 MiB available and at least 32 free inodes. Check the instance path
  with `df -B1 --output=target,avail,iavail` or `df -i` for inodes.
- New `Source` or `Sink`: own module plus Cargo feature, register in binary wiring.
- Verify external-API claims with the latest official docs — LibreLink Up and Nightscout v3 change without notice.

### Session Learnings (2026-06-07)

- `git merge-tree --write-tree <a> <b>` — check mergeability without merging
- `write({ path: "conflict://<N>", content })` — resolve merge conflicts by block; use custom content (not @both) for structural conflicts
- Multi-source: serve() spawns per-source poll_loop_single tasks; no wrapper exists
- Patients publisher deferred 2026-06-07 (ConnectionsWiring, BuiltSinks.mqtt removed)
- Test MqttSinkConfig helpers must include per_source, client_cert_file, client_key_file

### Session Learnings (2026-06-17)

- Version lives in **three** places that must stay in lockstep: `[workspace.package].version` in `Cargo.toml` **and** the two `version = "…"` entries in `Cargo.lock` (gluco-hub + gluco-hub-core). `--locked` CI breaks if they drift — only `cargo release` keeps them aligned, never edit by hand.
- `develop` branch refs are now fully purged (CI/release workflows, README, OPERATIONS, V3_VALIDATION, VERIFICATION) — the validation/verification runbooks target the `:main` image. Don't reintroduce `:develop`.
- `renovate.json` disables the `pin` update-type for the `cargo` manager (packageRule: `matchManagers:["cargo"]` + `matchUpdateTypes:["pin"]` + `enabled:false`) to enforce "no exact pins outside Cargo.lock". Docker-digest and GitHub-Actions-SHA pinning stay on via `config:best-practices`. Don't re-enable cargo pinning.
- `lockFileMaintenance` has `automerge:true` in `renovate.json` — stale lock-file PRs self-resolve on rebase; tick the rebase checkbox rather than merging a stale red run.

## Releasing & Branching

**Branching**: single branch — `main`. Feature branches PR into main via squash-merge.
No `develop` branch (removed 2026-06-07 after merging multi-source into main).
Releases: `task release` from `main`.

**CHANGELOG**: every PR that changes user-visible behaviour MUST add a
line under `## [Unreleased]` in `CHANGELOG.md` (`### Added` / `### Changed`
/ `### Fixed` / `### Removed`). `cargo release` promotes the block to a
dated header on tag.

**Releasing**: managed by `cargo release` (config in `release.toml` plus
`[package.metadata.release]` in `gluco-hub/Cargo.toml`). Versions use
**CalVer-on-SemVer**: `YYYY.0M0D.PATCH` (e.g. `2026.511.0` for 2026-05-11).
`MAJOR=year`, `MINOR=month*100+day`, `PATCH=same-day re-release`. Never
bump `Cargo.toml` version manually — that drifts from the tag and the
CHANGELOG.

```bash
cargo install cargo-release --version 1.1.7 --locked   # one-time per workstation
task release:dry              # preview today's CalVer cut (dry-run)
task release                  # cut today's CalVer (commit + tag + push)
task release:patch            # same-day hotfix (PATCH bump)
```

Push of the `vYYYY.0M0D.PATCH` tag triggers `release.yml`, which builds
and publishes the multi-arch container to GHCR — see image-tag scheme in
`README.md#container`.

**Versioning**: tag = `vYYYY.0M0D.PATCH`. Pre-releases use `-rc.N`,
`-beta.N`, or `-alpha.N` suffixes (handled via `cargo release rc/beta/alpha
--execute`). Project Beta status is documented in `README.md` (warning
block). `1.0.0`-style markers are not used; CalVer year-roll signals time,
not API stability.

**Image channels** are documented in `README.md#container`. Default dev tag
is `:main`; `:latest` follows highest final release.

## CI Conventions

Rules for every workflow change. These prevent the footguns we fixed in
the July 2026 pipeline review.

**Timeouts**: Every job MUST have a `timeout-minutes`. Defaults (6 h on
ubuntu-latest) are too high — a hung test or build blocks the runner
unnecessarily. Reference values: fmt / zizmor / dep-review 5 min,
MSRV 10 min, clippy / test / cargo-deny 15 min, build 20 min, scan 20 min,
integration-tests 30 min, multi-arch Docker build 30 min, renovate 15 min.

**Egress**: `harden-runner` SHOULD use `egress-policy: block` with
explicit `allowed-endpoints`. `audit` is allowed only when the job
genuinely needs broad internet access (Renovate, integration tests with
external container pulls). For Rust jobs the standard endpoint set is:
`github.com:443 api.github.com:443 objects.githubusercontent.com:443
index.crates.io:443 static.crates.io:443 crates.io:443
static.rust-lang.org:443`. Add `*.actions.githubusercontent.com:443`
and `*.blob.core.windows.net:443` when Rust cache is enabled.

**Grype scan**: The `anchore/scan-action` `severity-cutoff` input
OVERRIDES `.grype.yaml`'s `fail-on-severity`. Keep them aligned —
the policy file sets the intent, the workflow action must not be stricter.

**zizmor ignores**: Paths in `zizmor.yml` ignore rules MUST use bare
workflow filenames (`ci.yml`, not `.github/workflows/ci.yml`). zizmor
matches findings by basename internally.

**Tag triggers**: Release workflow tag patterns MUST match the format
`release.toml` generates. Currently: CalVer `YYYY.0M0D.PATCH` without `v`
prefix → glob `'[0-9][0-9][0-9][0-9].[0-9]*.[0-9]*'`. Do not add a
`v*` or duplicate `tags:` key — the CalVer convention has no `v`.
**Docker-based actions**: Jobs pulling Docker actions (zizmor, grype)
MAY use `egress-policy: audit`. The Docker daemon performs additional
DNS resolution during image pull that is impractical to predict.
Document the reason in a comment. Non-Docker jobs MUST use `block`.


**Test coverage**: CI splits `--all-features` into: (a) `cargo test` with
production features in the `test` job, (b) `cargo test --features
integration-tests` in the container-backed job (PR→main only), and
(c) `cargo check --all-features` for compilation coverage. New features
must be added to at least (a) and (c); container-backed tests add to (b).

**Pinned tool versions**: Every externally-installed tool (cosign, grype,
cargo-auditable) MUST be pinned to a specific version, not `latest`.
Reproducibility depends on it.

# Skills

## Claude Code setup

`.claude/` is not committed to this repo. It lives in a separate private
repo (`github.com/micschr0/claude-configs`) and is wired in as a symlink:

```bash
git clone git@github.com:micschr0/claude-configs.git ~/projects/claude-configs
ln -s ~/projects/claude-configs/gluco-hub-rs .claude
```

Project-agnostic skills (`rust-developer`, `renovate-github`) live in
`claude-configs/_shared/skills/` and are symlinked into each project's
`skills/` directory — edit them there, never through the symlink.

Skills load on demand from their own `description`; don't `@`-import a
`SKILL.md` here. An import pays its full token cost in every session,
whether or not the topic comes up.
