# gluco-hub — Operations

Runbook for endpoints, CLI, MQTT topics, metrics, configuration, troubleshooting, supply chain, and CI.

---

## CLI reference

```
gluco-hub [-c <config>] <subcommand>
```

| Subcommand     | Feature gate      | Purpose                                                   |
| -------------- | ----------------- | --------------------------------------------------------- |
| `run`          | —                 | Start the poll loop and HTTP API.                         |
| `check-config` | —                 | Validate config and exit (non-zero + `CFG0xx` on error).  |
| `dryrun`       | `source-llu`      | One-shot LLU probe; prints JSON summary, no server.       |
| `ns-dryrun`    | `sink-nightscout` | One-shot Nightscout read-only probe; never POSTs.         |

`scripts/llu-dryrun.sh` and `scripts/ns-dryrun.sh` wrap `dryrun` and `ns-dryrun`
for use without a compiled binary.

---

## Endpoints

| Path              | Method | Auth            | Response                                     |
| ----------------- | ------ | --------------- | -------------------------------------------- |
| `/healthz`        | GET    | public          | `{"status":"ok","version":"…"}`              |
| `/metrics`        | GET    | optional Bearer | Operational Prometheus metrics |
| `/glucose/latest` | GET    | optional Bearer | latest cached reading or `503` + `API001`    |
| `/api/v1/status`  | GET    | public          | poll/MQTT/DLQ status snapshot (`v:1`); `503 {"error":"no_reading_yet"}` before the first reading; `Cache-Control: no-store` |
| `/clock/state`, `/clock/history`, `/clock/events` | GET | optional Bearer or Clock View cookie | Clock View JSON snapshot / history / SSE stream |
| `/clock/session`  | GET    | optional Bearer (header or one-time `?token=`) or Clock View cookie | mints/renews the Clock View cookie; `303` to `../clock` on exchange, `204` on renewal |
| `/clock`, `/`     | GET    | public          | Clock View HTML shell; mints a cookie when the Bearer header is present |

Setting `GLUCO_HUB__HTTP__BEARER_TOKEN` requires auth on `/metrics`, `/glucose/*`, and the Clock View data routes. `/healthz`, `/api/v1/status`, and the Clock View HTML shell remain public. The Clock View HTML shell stays public because Home Assistant Ingress cannot attach an `Authorization` header to page navigation; it embeds display config only, never a reading or the configured bearer token.

With multiple configured sources, the lexicographically first source name
supplies the HTTP reading, Clock View and poll status. Outputs to sinks still
follow their configured routing. Each poller updates `<state.dir>/.alive.<source>`.

### Clock View authentication (Bearer token + short-lived cookie)

The Clock uses same-origin HTTP requests and an EventSource stream. Browsers
cannot attach a custom `Authorization` header to EventSource, so Clock View
uses a short-lived session cookie scoped to `/clock/state`, `/clock/history`,
and `/clock/events`. The configured Bearer token stays server-side and is
never embedded in the HTML, JS, or data URLs.

**Direct browser use.** Open the one-time exchange URL once:

```text
https://gluco.example/clock/session?token=<configured-bearer>
```

The server verifies the token in constant time, sets `gluco_clock` with
`HttpOnly; SameSite=Strict; Path=/; Max-Age=300` (plus `Secure` when the
request is HTTPS or carries `X-Forwarded-Proto: https` / `Forwarded: proto=https`),
and redirects `303` to the sibling `../clock` page with `Cache-Control:
no-store` and `Referrer-Policy: no-referrer`. The relative redirect preserves
Home Assistant Ingress path prefixes, and `Path=/` makes the cookie usable
under any ingress prefix. The page then loads its state/history/events with
the cookie; the cookie is rejected on `/glucose/*` and `/metrics`. Long-lived
displays renew the cookie automatically while open; if renewal returns `401`
the page stops reconnecting and shows an explicit "Session expired" overlay
until reloaded (reverse-proxy header flow) or re-authenticated via the
one-time `/clock/session` link (direct exchange flow). Transient proxy or
upstream errors during renewal are retried instead of ending the session.

The exchange request carries the bearer in its query string. gluco-hub's
request tracing logs only the path (never the query), and the redirect uses
`Referrer-Policy: no-referrer`. If your reverse proxy writes access logs with
full request URIs, either omit the query for `/clock/session` or use the
reverse-proxy header flow below. Never put the token in the `/clock` display
URL, HTML, JS, or client configuration.

**Reverse proxy with upstream header injection.** Keep the upstream Bearer
token server-side: authenticate the browser at the proxy first, then inject
the upstream `Authorization` header on each proxied request. Bind gluco-hub to
loopback or a private network that only the proxy can reach. For example, on a
dedicated HTTPS nginx virtual host:

```nginx
location / {
    auth_basic "Glucose monitor";
    auth_basic_user_file /etc/nginx/secrets/gluco-users;
    include /etc/nginx/secrets/gluco-bearer.conf;
    proxy_pass http://127.0.0.1:8080;
    proxy_http_version 1.1;
    proxy_buffering off;
    proxy_set_header X-Forwarded-Proto $scheme;
}
```

In the protected include, configure `proxy_set_header Authorization "Bearer …";`
with the same secret used by gluco-hub. Keep that file out of Git and logs.
Visit `/clock` and authenticate at the proxy; the HTML response mints/renews
the cookie, and the page's data requests and stream authenticate with it. The
page, its data requests, and its stream must remain on the same origin. For
deployments already using an authenticated ingress, configure the same
upstream-header injection after the ingress authentication (or use the
one-time `/clock/session` exchange if the ingress can preserve a same-origin
redirect).

---

## MQTT topics (V2)

Requires `--features sink-mqtt` and a `[sink.mqtt]` config block.

| Topic              | Retained | Payload                                                    |
| ------------------ | :------: | ---------------------------------------------------------- |
| `<prefix>/glucose` | No       | `{"v":1,"ts":<unix-ms>,"mgdl":<float>,"mmol":<float>,"trend":"Flat","source":"llu","patient":"…"}` |
| `<prefix>/_health` | Yes      | `{"online":true,"v":1}` · LWT: `{"online":false,"v":1}`    |
| `<prefix>/_stats`  | Yes      | `{"v":1,"uptime_secs":…,"publishes_total":…,"publish_errors_total":…,"connects_total":…,"last_publish_ts_ms":…,"last_connect_ts_ms":…}` — refreshed every `stats_interval_secs` (default 60) |

`<prefix>` is `topic_prefix` from `[sink.mqtt]` (e.g. `gluco-hub/gluco-hub-1`). `patient` is omitted from `<prefix>/glucose` when `include_patient_id = false` (default `true`); `mmol` is derived from `mgdl` and rounded to one decimal. The optional `_stats` timestamps are omitted until the first matching event. Glucose publishes use the configured `qos` (default `1`); `_health`, `_stats`, and HA discovery configs publish retained at QoS 1.

**Home Assistant MQTT auto-discovery.** Set `discovery_enabled = true` in `[sink.mqtt]` (default `false`). After each ConnAck the sink publishes two retained config messages on `<discovery_prefix>/sensor/gluco_hub_<client_id>_glucose/config` and `<discovery_prefix>/sensor/gluco_hub_<client_id>_trend/config` (default `discovery_prefix = "homeassistant"`). The glucose entity reads `value_json.mgdl` (or `value_json.mmol` with `discovery_unit = "mmol"`); the trend entity is an enum sensor reading `value_json.trend`. Both share the glucose state topic, the `_health` availability topic, and one device; `device_name` overrides the default `Gluco Hub (<client_id>)`.

---

## Metrics

Exported on `/metrics`:

| Metric                           | Type       | Labels                      |
| -------------------------------- | ---------- | --------------------------- |
| `cgm_cache_updates_total`        | counter    | —                           |
| `cgm_source_fetch_success_total` | counter    | `source_id`                 |
| `cgm_source_fetch_errors_total`  | counter    | `error_code`                |
| `cgm_sink_push_success_total`    | counter    | `sink`                      |
| `cgm_sink_push_errors_total`     | counter    | `sink`, `error_code`        |
| `cgm_sink_post_retry_total`      | counter    | `sink`, `attempt`           |
| `cgm_sink_filtered_total`        | counter    | `sink`                      |
| `cgm_sink_replayed_total`        | counter    | `sink`                      |
| `cgm_dlq_size`                   | gauge      | `sink`                      |
| `cgm_dlq_enqueued_total`         | counter    | `sink`                      |
| `cgm_dlq_drained_total`          | counter    | `sink`                      |
| `cgm_dlq_evicted_total`          | counter    | `sink`                      |
| `cgm_dlq_poisoned_total`         | counter    | `sink`                      |
| `gluco_hub_build_info`          | gauge (=1) | `version`, `git_sha`, `features` |

Stable error-code prefixes (`CORE0xx`, `CFG0xx`, `API0xx`, `LLU0xx`, `NS0xx`, `AUTH0xx`, `MQTT0xx`) appear as metric labels and in JSON log fields so dashboards can use grep-clean rules across versions.

---

## Environment variables

| Variable               | Example                         | Effect                                       |
| ---------------------- | ------------------------------- | -------------------------------------------- |
| `GLUCO_HUB_LOG_PRETTY`| `1`                             | Human-readable logs instead of JSON (dev).   |
| `RUST_LOG`             | `gluco_hub=debug,reqwest=info` | Standard `tracing` filter.                   |

**`config.toml` is optional.** Without it (no `-c` flag, no mounted file), the binary loads built-in defaults and reads every value from `GLUCO_HUB__*` env vars. With it, env vars override TOML values key by key.

Config overrides: any TOML key can be set or overridden at runtime with `GLUCO_HUB__SECTION__KEY=…`
(double-underscore delimited), e.g. `GLUCO_HUB__HTTP__BIND=0.0.0.0:9090` or `GLUCO_HUB__SOURCE__LLU__EMAIL=you@example.com`.

Secrets are injected the same way — never embedded in TOML:

| Secret              | Environment variable                        | Holds                  |
| ------------------- | ------------------------------------------- | ---------------------- |
| LLU password        | `GLUCO_HUB__SOURCE__LLU__PASSWORD`          | LibreLink Up password  |
| Nightscout secret   | `GLUCO_HUB__SINK__NIGHTSCOUT__API_SECRET`   | Nightscout API secret  |
| HTTP Bearer token   | `GLUCO_HUB__HTTP__BEARER_TOKEN`             | API Bearer token       |
| MQTT password       | `GLUCO_HUB__SINK__MQTT__PASSWORD`           | MQTT broker password   |

The LLU password can alternatively be supplied via `password_file = "/run/secrets/…"` in `[source.llu]` — useful for Docker secrets and Kubernetes secret volumes.

Secrets never appear in TOML, logs, or `Debug` output.

---

## Graceful shutdown

`SIGINT` and `SIGTERM` both trigger graceful shutdown. Under Docker or Kubernetes, use the exec-form
`ENTRYPOINT` so the signal reaches PID 1 directly.

Kubernetes liveness / readiness:

```yaml
livenessProbe:
  httpGet: { path: /healthz, port: 8080 }
  initialDelaySeconds: 5
readinessProbe:
  httpGet: { path: /glucose/latest, port: 8080 }
  failureThreshold: 5   # cache is empty before the first successful poll
```

---

## Container build

```mermaid
graph TB
    subgraph "Dockerfile — 4-stage cargo-chef build"
        S1["Stage 1 · chef\nrust:1.101.0-bookworm\ncmake · cargo-chef · cargo-auditable"]
        S2["Stage 2 · planner\nmanifests + stubs\n→ recipe.json"]
        S3["Stage 3 · build\ncargo chef cook (deps)\n→ cargo auditable build --release"]
        S4["Stage 4 · runtime\ndistroless/cc-debian13:nonroot\nuid 65532 · no shell"]
        S1 --> S2 --> S3 --> S4
    end
```

Docker caches the dep-cook layer until `Cargo.lock` or `Cargo.toml` changes. Source edits rebuild only from the `cargo build` step.

Both base images are digest-pinned in the `Dockerfile`:
- builder — `rust:1.101.0-bookworm@sha256:2c873f08f668851095c2df73442a1a3097ba696d5a3ad46b05b52b69cf6b2e19`
- runtime — `gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd`

`GLUCO_HUB_GIT_SHA` populates `gluco_hub_build_info{git_sha=…}`; `BUILD_DATE` sets `org.opencontainers.image.created`.

### Multi-arch runtime verification

`release.yml` builds and Grype-scans `linux/amd64` and `linux/arm64` on native runners. Verified on 2026-12-30 against `ghcr.io/micschr0/gluco-hub:sha-d43214f` (release run 52839202581, all build/scan/manifest jobs passed) with the image's uid/gid 65532 on both architectures (arm64 under `qemu-aarch64` 9.2.1):

| Check | Verified result |
| --- | --- |
| Startup and `/healthz` | `run` serves HTTP `200` with `{"status":"ok","version":"2026.1206.1"}` |
| State dir and permissions | `/app/state` writable; `/usr/local/bin` denied; no `/bin/sh` in image |
| DNS and TLS/CA | hostname resolves; TLS validation loads `/etc/ssl/certs/ca-certificates.crt` (untrusted rejected, local test CA accepted) |
| Graceful shutdown | `SIGTERM` logs `shutdown signal received` and exits `0` |

Smoke-check either published architecture (arm64 needs QEMU binfmt when not on arm64 hardware):

```sh
docker run --rm --platform linux/amd64 ghcr.io/micschr0/gluco-hub:sha-d43214f --help
docker run --rm --platform linux/arm64 ghcr.io/micschr0/gluco-hub:sha-d43214f --help
docker run --rm --platform linux/arm64 --name gluco-smoke \
  -e GLUCO_HUB__HTTP__BIND=0.0.0.0:8080 -p 127.0.0.1:8080:8080 \
  ghcr.io/micschr0/gluco-hub:sha-d43214f run
# In another shell: curl -fsS http://127.0.0.1:8080/healthz; then docker stop gluco-smoke
```

Local builds can target one platform with `docker buildx build --platform linux/amd64 -t gluco-hub:dev .` (swap `linux/arm64`).

### Dead-letter queue (V3)

Failed sink pushes are persisted to `<state_dir>/dlq/<sink>.jsonl` (or
`<sink>-source-<hex-source-name>.jsonl` for a per-source MQTT sink), one
JSON-encoded `Reading` per line. On the next successful push the file is
deleted and the readings are drained to the sink in chunks of at most 500.

MQTT QoS 1 waits for the matching `PUBACK`; QoS 2 waits for `PUBCOMP`.
QoS 0 has no broker acknowledgement and completes after the client sends the
packet. A disconnected or rejected delivery leaves readings eligible for
retry. Delivery can repeat when the broker accepted a reading but its
acknowledgement never reached the service.

Inspect: `wc -l ./state/dlq/*.jsonl` (counts pending readings per sink).
Metrics: the `cgm_dlq_*` counters and `cgm_dlq_size` gauge in the
[metrics table](#metrics).

Nightscout auth failures (`[NS002]`/`[NS006]`), redirects, 404, 5xx/429
and transport errors are retryable: the queue keeps draining once the
cause is fixed, without counting rejections or shrinking packets. Only
HTTP 400/422 are content rejections: a rejected multi-reading packet is
retried in halved packets without counting anyone, and a reading is
discarded into `<state_dir>/dlq/<sink>.poison.jsonl` only after three
singleton 400/422 rejections of the same unchanged reading version
(glucose value and trend), counted in `cgm_dlq_poisoned_total`. Valid
readings in a rejected packet are never discarded. HTTP 413 shrinks
multi-reading packets and defers singletons with a warning. Rejection
counters and packet progress are in-memory only. The service never reads
the poison file back, so inspect and delete it once the cause is fixed.
On Unix the poison file is kept owner-only (`0600`).

Clear a stuck queue manually: stop the service, `rm
./state/dlq/<sink>.jsonl`, restart. The watermark in `SinkRouter` is
in-memory so a restart causes the next cycle to resend the full 24 h
window; the deleted DLQ stays empty.

In containers, mount a persistent volume at the configured `[state] dir`
or accept that DLQ contents reset on each container recreation.

### GHCR storage hygiene

Every push to `main` or a numeric CalVer tag (`YYYY.MDD.PATCH`, matching
`[0-9][0-9][0-9][0-9].[0-9]*.[0-9]*`; plain tags without a `v` prefix)
publishes a multi-arch manifest list plus its underlying per-arch image
manifests. GHCR shows the per-arch manifests as separate "package
versions"; over time these accumulate as untagged digests even after the
named tag has rolled forward.

**GHCR retention policy** (UI-only, one-time). Open the package
settings (`github.com/users/<owner>/packages/container/gluco-hub/settings`),
under "Manage retention" enable a rule like "delete untagged
versions older than 30 days". GitHub enforces it automatically.

There is no scheduled package-cleanup workflow in this repository.
Manual cleanup (the rare nuclear option) needs the `delete:packages`
scope on a personal access token plus careful selection to avoid
deleting per-arch manifests still referenced by current tags — see
`gh api -X DELETE /user/packages/container/gluco-hub/versions/<id>` in
the GitHub Packages API docs.

---

## Troubleshooting

| Symptom | Likely cause | Fix |
| ------- | ------------ | --- |
| `[CFG001]` on startup | Missing required config field (e.g. `api_secret`) | Ensure the corresponding `GLUCO_HUB__*` env var is exported before starting. |
| `[CFG003]` on startup | `password_file` path not readable | Check the file path and permissions; the error message includes the path. |
| `[CFG006]` on startup | TOML configures a Source/Sink whose Cargo feature is not compiled in | Use a build that includes the feature (the published GHCR image bundles `source-llu sink-nightscout sink-mqtt`), or remove the unused `[…]` block from the config. |
| `[CFG007]` on startup | A referenced secret env var resolved to empty | Export the env var before starting (e.g. `GLUCO_HUB__SINK__NIGHTSCOUT__API_SECRET`). The error message names the offending field. |
| `[LLU002]` / `[LLU004]` | Wrong region or app version rejected | Check `region` in config; bump `version` via `GLUCO_HUB__SOURCE__LLU__VERSION=4.17.0`. |
| `[LLU003]` | Invalid credentials | Re-check email / password in the LibreLinkUp mobile app. |
| `[NS002]` | Wrong Nightscout api-secret | `GLUCO_HUB__SINK__NIGHTSCOUT__API_SECRET` must be the plain-text secret, not the SHA-1 hash. |
| `[NS006]` | Nightscout denied access (403) | Check the api-secret and Nightscout permissions for this host; the DLQ retries until fixed. |
| `503` on `/glucose/latest` | Cache empty before first poll | Normal at startup; wait one poll interval (default 60 s). |
| App version rejected by LibreView | LibreView raised minimum version | Set `GLUCO_HUB__SOURCE__LLU__VERSION=4.17.0` (or latest) and restart. |

Full error-code reference: [`docs/ARCHITECTURE.md#error-code-namespaces`](./ARCHITECTURE.md#error-code-namespaces).

---

## Supply chain

`cargo deny check` enforces the policy in [`deny.toml`](../deny.toml) across
all features (`[graph] all-features = true`):

- **licenses** — explicit allow-list (AGPL-3.0-or-later for the workspace, MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception, BSD-2/3, ISC, Unicode-3.0, Zlib, CC0-1.0, CDLA-Permissive-2.0).
- **bans** — `openssl`, `openssl-sys`, `native-tls`, `git2` denied (rustls only); `rustls-webpki < 0.103.17` is restricted to the reviewed `rumqttc` wrapper, external wildcard deps fail, and multiple versions warn.
- **sources** — only `crates.io`; git-deps and unknown registries fail.
- **advisories** — yanked crates fail; individual reviewed advisory exceptions in `deny.toml` are documented in [`docs/security/tls-advisories.md`](./security/tls-advisories.md).

```bash
cargo install --locked cargo-deny
cargo deny check
```

---

## Releases, CI, and repository protections

### Release process and image tags

`task release` runs the `cargo-release` version pinned in `Taskfile.yml`. It
updates the workspace and member versions together, promotes the
`## [Unreleased]` block in [`CHANGELOG.md`](../CHANGELOG.md), commits, creates
a plain numeric CalVer tag (`YYYY.MDD.PATCH`, no `v` prefix; pre-releases use
`-rc.N`, `-beta.N`, or `-alpha.N`), and pushes the commit and tag to `origin`.
`task release:dry` previews without tagging or pushing, and `task release:patch`
bumps PATCH for a same-day hotfix. This process does **not** create a GitHub
Release; the git tag and CHANGELOG entry are the release record.

[`release.yml`](../.github/workflows/release.yml) publishes the container image
on:

- **push to `main`** → `:main` and `:sha-<short>`
- **push of a numeric tag** matching
  `[0-9][0-9][0-9][0-9].[0-9]*.[0-9]*` (CalVer final or pre-release, no `v`
  prefix) → final tags publish `:X.Y.Z`, `:X.Y`, `:X`, `:sha-<short>`, then
  promote `:latest` and `:stable`; pre-release tags publish their full
  pre-release version tag (for example `:X.Y.Z-rc.N`) and `:sha-<short>`, then
  promote `:testing` while leaving `:latest` and floating version tags on the
  prior final release
- **`workflow_dispatch`** → manual build/republish on the selected ref (no new
  version tag; `main` republishes `:main` and `:sha-<short>`)

There is no `pull_request` trigger on `release.yml`; PRs verify the container
without pushing in `ci.yml`. The `build` job runs native `linux/amd64` and
`linux/arm64` runners and pushes each arch by digest with SBOM and provenance.
The `scan` job pulls each digest and runs Grype with the `.grype.yaml` policy
(fails on critical, uploads SARIF). The `merge` job requires both `build` and
`scan`, assembles and pushes the multi-arch manifest list with its tags,
inspects it, signs the digest keyless with cosign, attaches a SLSA
build-provenance attestation, and promotes the release aliases.

### Branch and tag protections

Verified via the GitHub API on 2026-12-31:

- **`main` branch protection** (classic branch protection): required status
  checks are `rustfmt`, `clippy`, `test`, `MSRV (1.95)`, and `build release`
  (5 checks; the branch does not have to be up to date). Required approving
  reviews are 0 (solo-maintainer exception), with stale reviews dismissed and
  conversation resolution required. Linear history is required; force pushes
  and branch deletion are disabled; `enforce_admins` is off and required
  signatures are off. Squash and rebase merges and auto-merge are enabled;
  merge commits are disabled; branches are deleted on merge.
- **Release tag ruleset 16200591** (`Release tags (v*.*.*, CalVer)`): active
  tag ruleset blocking creation, deletion, update, and non-fast-forward
  updates for `refs/tags/v*.*.*` and
  `refs/tags/[0-9][0-9][0-9][0-9].[0-9][0-9][0-9][0-9].*`. Repository-role
  bypass entries are configured. The numeric pattern requires four digits in
  the second segment, so January–September tags with a three-digit MDD (for
  example `2026.510.0`) do not currently match it.

### GitHub security settings

Verified via the GitHub API on 2026-12-31:

- Secret scanning (provider patterns) and push protection are enabled.
  Non-provider pattern scanning and validity checks are disabled and cannot be
  enabled through the API for this repository (documented gap; enable them in
  repository settings if available).
- Dependabot alerts and Dependabot security updates are enabled. Dependency
  updates are handled by Renovate with GitHub Actions pinned to commit SHAs.
- The default `GITHUB_TOKEN` has read-only permissions, and GitHub Actions
  cannot approve pull requests. CodeQL runs as a GitHub-managed workflow.

### Workflows

Workflows live in [`.github/workflows/`](../.github/workflows/): `ci.yml`,
`deny.yml`, `release.yml`, `renovate.yml`. Validate any workflow change with
`actionlint .github/workflows/*.yml` before pushing.

- **`ci.yml`** — runs `rustfmt` (including the clean-git and task-doc scripts),
  `clippy`, `test`, release `build`, `MSRV (1.95)`, the zizmor GitHub Actions
  security scan, and the Chromium clock browser tests on `main` pushes and
  every PR. PRs also run `dependency review`, build the complete runtime
  container without publishing, and run container-backed integration tests for
  PRs targeting `main`; stacked feature PRs retain the lighter checks. Cache
  saves only on `main`.
- **`deny.yml`** — `cargo deny --all-features` on `main` pushes, PRs targeting
  `main`, and the daily advisory cron (06:00 UTC). The dependency policy in
  `deny.toml` applies unchanged.
- **`release.yml`** — release/image publishing described above.
- **`renovate.yml`** — daily schedule (03:00 UTC) and manual
  `workflow_dispatch`; runs Renovate with a GitHub App token and the
  repository configuration from `renovate.json`.
- **`renovate.json`** — dependency PRs target `main`, including lock-file
  maintenance, with Renovate automerge disabled. Renovate tracks Cargo ranges
  and `Cargo.lock`, Docker images/digests in `Dockerfile`,
  `.github/workflows/ci.yml`, `gluco-hub/tests/fixtures/nightscout-compose.yml`,
  and `compose.example.yml`, pinned GitHub Actions, and pinned Cargo tool
  versions. Dependency PRs go through the existing QA/review merge gate; green
  CI alone does not authorize a merge. Before merging, require successful
  `cargo deny check`, `container build (no push)` and `integration-tests
  (container-backed)` results alongside the existing checks, on the current PR
  head. A skipped integration job is not validation.

The container integration job temporarily uses `ubuntu-22.04`. The unchanged MongoDB 8.0.34 fixture refuses startup on the 7.0 kernels currently supplied by both Ubuntu 24.04 and 26.04 runners ([MongoDB kernel incompatibility](https://jira.mongodb.org/browse/SERVER-121912)); the 22.04 runner supplies kernel 6.8. Keep the fixture digest and failure gates intact. Move this job to a newer runner once the pinned MongoDB image supports its actual kernel, verified by the full container suite. Complete that migration before [GitHub removes the 22.04 runner on April 17, 2027](https://github.com/actions/runner-images/issues/14254); runner OS labels do not freeze kernel updates.

Work merges into `main`; there is no promotion branch between review and
`main`. Only the existing `main` and numeric-tag triggers publish images.
Renovate reads repository configuration from the default branch: the routing
policy becomes active when this configuration reaches `main` through the
normal merge.

```mermaid
graph LR
    Renovate[Renovate bot] --> PR[Dependency PR to main]
    PR --> CI[ci.yml including containers]
    PR --> Deny[deny.yml]
    CI --> Gate[QA / review / merge gate]
    Deny --> Gate
    Gate --> Main[main]
```
