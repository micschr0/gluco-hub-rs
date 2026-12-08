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

Install [go-task](https://taskfile.dev) to use the tasks and Git hooks. Run `task` to list the shortcuts.

Run `task setup` once to install the git hooks (`core.hooksPath` → `.githooks`):
a **pre-commit** hook rejects unformatted Rust (`cargo fmt --all --check`) and a
**pre-push** hook runs `task check`. This Docker-free gate checks formatting without
editing files, runs clippy with warnings-as-errors, and tests production features
and the minimal build. Editors that honour `.editorconfig` / `.vscode/settings.json`
also format Rust on save.

## Smoke-test before submitting

No LibreLink Up credentials needed:

```bash
bash scripts/smoke.sh
```

It starts the binary with a mock source, hits all three endpoints, verifies the 503-on-empty-cache path, and confirms graceful shutdown.

## Pre-PR checklist

```bash
task check:full                                         # local gate, all-feature tests and dependency audit
cargo clippy --all-targets --all-features -- -D warnings  # lint (must be clean)
bash scripts/smoke.sh                                   # end-to-end binary test
```

All three must pass. `task check:full` requires `cargo-deny`. Its container tests
(`task test-all`) require a working Docker daemon with writable storage.

## Commit style

[Conventional Commits](https://www.conventionalcommits.org/) — `type(scope): subject`.

Types used here: `feat`, `fix`, `refactor`, `docs`, `test`, `build`, `ci`, `chore`.  
Scopes match the changed area: `llu`, `mqtt`, `nightscout`, `api`, `config`, `metrics`, `core`.

