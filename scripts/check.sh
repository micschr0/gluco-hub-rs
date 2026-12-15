#!/usr/bin/env bash
#
# Docker-free validation gate shared by `task check` and the pre-push hook.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

cargo fmt --all -- --check
cargo clippy --all-targets --locked -- -D warnings
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo clippy --all-targets --no-default-features --locked -- -D warnings
cargo test --locked --features "source-llu sink-nightscout sink-mqtt mock-source"
cargo test --no-default-features --locked
