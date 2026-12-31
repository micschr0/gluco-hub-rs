# Verification Runbook — HTTP API, MQTT, and Clock View

How to verify the HTTP API, MQTT sink, and Clock View feature set end to end.
The automated layers run in CI and in `task check`; the numbered steps below
close the gaps that need Docker, a browser, or a live Home Assistant instance.

## Automated coverage (no containers)

The standard local gate is `task check` (or `bash scripts/check.sh`): it checks
formatting, runs clippy on the default, all-feature, and minimal builds with
warnings as errors, and runs the production-feature and
`--no-default-features` tests without Docker. CI additionally runs
`cargo check --all-features --locked`, the MSRV check, the clean-git and
Taskfile-doc checks, and the Clock browser suite.

What the Docker-free tests cover without any external service: status
`503`/`200` + `no-store` behavior on `/api/v1/status`, the readings ring
buffer + `/clock/history` shape, the SSE `reading` field set, Clock View query
thresholds, the e-ink throttle, `/clock` HTML config injection and cookie-scoped
Clock auth, and the MQTT publish path against an in-process stub broker.

For the full local pre-PR gate, run `task check:full` (needs Docker and
`cargo-deny`): it runs `task check`, `task test-all`, and `task audit`.

## 1. Docker testcontainer suite (needs a Docker host)

The container-backed tests are gated behind the `integration-tests` Cargo
feature and run in CI for PRs targeting `main`. Without a reachable Docker
socket, the `integration_tests` cases abort at container startup
(`SocketNotFoundError(/run/user/.../docker.sock)`); that is environmental, not
a code defect. On a host with a reachable Docker socket they spin up real
Mosquitto, Nightscout, and MongoDB containers and should go green:

```bash
docker info            # confirm the socket is reachable
cargo test --features integration-tests --locked -- --test-threads=1
```

`task test-all` runs the same all-feature suite (serialized with
`--test-threads=1`). This is the real-broker confirmation of the MQTT publish
path (glucose, `_health`, `_stats`, HA discovery), Nightscout delivery, and
multi-sink fan-out.

## 2. Clock View frontend E2E (needs a browser for the Playwright suite)

The harness lives at `gluco-hub/tests/e2e/clock/` and tests the *embedded*
`src/api/clock.html` against a mock backend. Node 26 is pinned in
`gluco-hub/tests/e2e/clock/.node-version`.

```bash
cd gluco-hub/tests/e2e/clock
npm ci
npm run test:unit                                # URL derivation + unit tests, NO browser
npx playwright install --with-deps chromium      # installs Chromium + system libs
npm test -- --project=chromium                   # browser suite
```

- The no-browser unit tests run `node clockUrl.unit.test.mjs` and
  `node clock.unit.test.mjs`. They cover the **#1 risk**: under an Ingress
  path prefix `/api/hassio_ingress/<token>/clock`, the JS must resolve
  requests to `…/clock/state|events|history` (prefix preserved, never a bare
  `/clock/...` or sibling `/state`). These run in CI on every PR and `main`
  push.
- The Playwright suite adds live rendering, SSE DOM updates, the history
  sparkline and dedupe, the unit/theme settings panel, custom thresholds,
  e-ink mode, expired-session handling, and a network-level assertion of the
  same Ingress-prefix behavior. It requires a real Chromium (the headless
  sandbox lacks `libnspr4`/`libnss3`).

PHI guard (asserted in the spec): `localStorage` holds only `gluco_unit` /
`gluco_theme` — never glucose values, history, patient names, or timestamps.

## 3. Live end-to-end in Home Assistant (real confirmation)

This is the only check that exercises live LibreLink Up → MQTT → a real Home
Assistant panel, and the only place the Ingress proxy behavior is real. If
you run the companion Home Assistant add-on, additionally verify its ingress
panel wiring; the steps below cover the bridge image itself.

1. Deploy the `:main` image (or a pinned release tag) with LLU credentials,
   MQTT sink config, and `discovery_enabled = true`.
2. Install the **Mosquitto broker** add-on in HA; configure the MQTT
   integration against the same broker.
3. Verify:
   - `sensor.gluco_hub_<client_id>_glucose` and the sibling
     `sensor.gluco_hub_<client_id>_trend` appear under one HA device (MQTT
     auto-discovery).
   - `GET /api/v1/status` returns `200` after the first reading and shows
     `data.llu.last_poll_attempt_at`, `data.llu.last_successful_reading_at`,
     `data.mqtt.connected`, and `data.dlq.depth` matching reality.
   - Opening `/clock` (or the add-on's sidebar **Glucose Bridge** panel,
     admin-only via `panel_admin`) renders the Clock View; the value updates
     live over SSE through the Ingress proxy, and tapping shows the history
     sparkline. This is the ultimate proof that `clockUrl()` resolves
     correctly under the real ingress prefix.
   - With `GLUCO_HUB__HTTP__BEARER_TOKEN` set, `/clock/session?token=<bearer>`
     mints the scoped `gluco_clock` cookie; data requests succeed with the
     cookie and the bearer never appears in HTML/JS/data URLs or logs.

## PHI checklist (must hold everywhere)

- `Cache-Control: no-store` on every glucose/patient/status response
  (`/glucose/latest`, `/api/v1/status`, `/clock`, `/clock/state`,
  `/clock/events`, `/clock/history`, and `/clock/session` responses).
- Patient names abbreviated only (`Anna M.`), never full surnames or birthdates.
- No glucose values in `localStorage`.
- Ingress sidebar panel restricted to HA admins (`panel_admin: true`) when
  using the companion add-on.
- Every response, including errors and `401`/`503`, carries
  `X-Disclaimer: not-for-medical-use`.
