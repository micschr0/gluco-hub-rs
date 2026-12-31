#!/usr/bin/env bash
#
# Smoke-test the gluco-hub HTTP surface end-to-end against the
# in-memory MockSource. Boots the binary with `--features mock-source`,
# hits /healthz, /glucose/latest, /metrics, then signals graceful
# shutdown. Catches "the example doesn't work" before a new operator
# does, without needing a real LibreLink Up account.
#
# Requires: curl on PATH, plus a Rust toolchain to build the binary with
# the `mock-source` feature. Honors CARGO_TARGET_DIR when locating the
# built binary and TMPDIR for its temporary files, all of which are
# cleaned up on exit.
#
# Exit codes:
#   0  every endpoint returned the expected status; binary shut down
#      cleanly on SIGTERM.
#   1+ something went wrong; the `set -e` line prints the failing call.

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

if ! command -v curl >/dev/null 2>&1; then
    echo "ERROR: curl is required for scripts/smoke.sh" >&2
    exit 1
fi

pick_free_port() {
    local port
    for _ in $(seq 1 50); do
        port=$((10000 + RANDOM % 20000))
        if ! (exec 3<>"/dev/tcp/127.0.0.1/${port}") 2>/dev/null; then
            printf '%s\n' "$port"
            return 0
        fi
    done
    echo "ERROR: could not find a free TCP port" >&2
    return 1
}

PORT="${GLUCO_HUB_SMOKE_PORT:-$(pick_free_port)}"
BIND="127.0.0.1:${PORT}"
BASE="http://${BIND}"
CONFIG="${REPO_ROOT}/config.example.toml"

WORK_DIR="$(mktemp -d)"
LOG="$WORK_DIR/gluco-hub.log"
GLUCOSE_BODY="$WORK_DIR/glucose-body"
METRICS_HEADERS="$WORK_DIR/metrics-headers"
STATE_DIR="$WORK_DIR/state"
TARGET_DIR="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
BIN="${TARGET_DIR}/debug/gluco-hub"

# Always reap the child and remove temp/state files, even when an
# assertion below fails or the script is interrupted.
cleanup() {
    local status=$?
    trap - EXIT INT TERM ERR
    if [ -n "${PID:-}" ] && kill -0 "$PID" 2>/dev/null; then
        kill -TERM "$PID" 2>/dev/null || true
        wait "$PID" 2>/dev/null || true
    fi
    if [ -n "${SMOKE_FAIL:-}" ] || [ "$status" -ne 0 ]; then
        echo "==> binary log on failure:"
        if [ -f "$LOG" ]; then
            cat "$LOG" >&2
        fi
    fi
    rm -rf "$WORK_DIR"
}
trap cleanup EXIT
trap 'SMOKE_FAIL=1' ERR
trap 'SMOKE_FAIL=1; exit 130' INT
trap 'SMOKE_FAIL=1; exit 143' TERM
mkdir -p "$STATE_DIR"

echo "==> building gluco-hub with mock-source…"
cargo build --quiet --features mock-source

if [ ! -x "$BIN" ]; then
    echo "ERROR: $BIN not found after build" >&2
    exit 1
fi

echo "==> launching $BIN run -c $CONFIG on $BIND"
# Run with a clean environment so ambient GLUCO_HUB__* overrides (real
# sinks, bearer auth, ports) cannot leak into the smoke run.
env -i \
    PATH="${PATH:-/usr/local/bin:/usr/bin:/bin}" \
    HOME="${HOME:-/tmp}" \
    GLUCO_HUB__HTTP__BIND="$BIND" \
    GLUCO_HUB__STATE__DIR="$STATE_DIR" \
    GLUCO_HUB_LOG_PRETTY="${GLUCO_HUB_LOG_PRETTY:-1}" \
    RUST_LOG="${RUST_LOG:-gluco_hub=info}" \
    "$BIN" run -c "$CONFIG" >"$LOG" 2>&1 &
PID=$!

echo "==> waiting for /healthz…"
for _ in $(seq 1 50); do
    if curl -fsS "$BASE/healthz" >/dev/null 2>&1; then
        break
    fi
    sleep 0.2
done

echo
echo "==> /healthz"
curl -fsS "$BASE/healthz"
echo

echo "==> /glucose/latest (cache empty before first poll → 503 + API001)"
HTTP=$(curl -sS -o "$GLUCOSE_BODY" -w '%{http_code}' "$BASE/glucose/latest")
cat "$GLUCOSE_BODY"; echo
case "$HTTP" in
    503)
        if ! grep -q '"API001"' "$GLUCOSE_BODY"; then
            echo "ERROR: 503 body missing API001 marker" >&2; SMOKE_FAIL=1; exit 1
        fi
        ;;
    200)
        # First mock poll already fired — the body must have an `sgv`
        # field so the smoke proves the cache→API path works too.
        if ! grep -q '"glucose_mgdl"' "$GLUCOSE_BODY"; then
            echo "ERROR: 200 body missing glucose_mgdl" >&2; SMOKE_FAIL=1; exit 1
        fi
        ;;
    *)
        echo "ERROR: unexpected /glucose/latest status $HTTP" >&2; SMOKE_FAIL=1; exit 1
        ;;
esac

echo "==> /metrics (Prometheus exposition)"
curl -fsS -D "$METRICS_HEADERS" "$BASE/metrics" | head -n 20
grep -qi '^content-type: text/plain' "$METRICS_HEADERS" || {
    echo "ERROR: /metrics did not return text/plain" >&2
    SMOKE_FAIL=1; exit 1
}

echo
echo "==> sending SIGTERM and waiting for clean shutdown"
kill -TERM "$PID"
if wait "$PID"; then
    echo "==> binary exited cleanly"
else
    echo "ERROR: binary exited with non-zero status" >&2
    SMOKE_FAIL=1
    exit 1
fi

trap - INT TERM ERR
echo "==> smoke OK"
