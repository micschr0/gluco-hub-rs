# gluco-hub architecture

This Rust workspace polls LibreLink Up, caches the latest readings in
memory, exposes them over HTTP, and pushes them to Nightscout and MQTT. It
contains two crates:

- **`gluco-hub-core`** — pure domain. `Reading`, newtype IDs
  (`PatientId`, `SourceId`, `GlucoseMgDl`), the `Source` and `Sink`
  async traits, `Timestamp`, the `ReadingCache`, and the `CoreError` type.
  Contains only data and traits — no `reqwest`, `axum`, or `tokio` runtime.
- **`gluco-hub`** — the binary; wires concrete `Source` /
  `Sink` impls, the axum HTTP server, the metrics exporter, the
  config loader, the poll loop, and every CLI subcommand.

## Data flow

```mermaid
flowchart LR
    LLU["LibreLink Up\napi-*.libreview.io"]
    NS["Nightscout\n/api/v1/entries"]
    MQTT_B["MQTT broker\nv5"]

    subgraph Bridge["gluco-hub process"]
        direction LR
        Poll["poll_loop_single\n(one tokio task per source)"]
        Cache["ReadingCache\nArc&lt;RwLock&lt;Option&lt;Reading&gt;&gt;&gt;"]
        FanOut["fan_out_to_sinks\n(parallel, per-sink timeout)"]
        Router["SinkRouter\nper-source watermark"]
        DLQ["DlqSink\npersistent JSONL queue"]
        Clock["ClockSink\nSSE broadcast + history ring"]
        API["axum HTTP API\n/healthz /api/v1/status /glucose/latest\n/metrics /clock/*"]
        Metrics["PrometheusHandle"]
    end

    LLU -->|"login → connections → graph"| Poll
    Poll -->|"Vec&lt;Reading&gt;"| Cache
    Poll -->|"newest reading"| Clock
    Poll -->|"Vec&lt;Reading&gt;"| FanOut
    FanOut -->|"per-sink filter\n(timestamp &gt; per-source watermark)"| Router
    Router -->|"failed/new batch"| DLQ
    DLQ -->|"POST /api/v1/entries"| NS
    DLQ -->|"PUBLISH &lt;prefix&gt;/glucose\n(schema v: 1)"| MQTT_B
    Cache --> API
    Clock --> API
    Metrics --> API
```

With multiple configured sources, the lexicographically first source name
supplies the shared HTTP cache, Clock View, and poll status; every source's
batch fans out to all sinks that accept that source.

## One poll cycle

```mermaid
sequenceDiagram
    autonumber
    participant Poll as poll_loop_single
    participant Src as LluSource
    participant LLU as LibreLink Up
    participant Cache as ReadingCache
    participant Router as SinkRouter
    participant DLQ as DlqSink
    participant NS as Nightscout / MQTT sink

    Poll->>Src: fetch_latest()
    alt no cached token (or expired)
        Src->>LLU: POST /llu/auth/login
        LLU-->>Src: { authTicket, user.id }
    end
    Src->>LLU: GET /llu/connections
    LLU-->>Src: data: [Connection]
    Src->>LLU: GET /llu/connections/{patientId}/graph
    LLU-->>Src: data.graphData: [GlucoseMeasurement]
    Src-->>Poll: Vec<Reading> (oldest-first)
    Poll->>Cache: update(&batch)
    Poll->>Router: push_filtered(source_id, &batch)
    Router->>Router: drop readings <= source watermark
    alt at least one new reading
        Router->>DLQ: push(filtered readings)
        DLQ->>NS: POST /api/v1/entries or PUBLISH <prefix>/glucose
        NS-->>DLQ: success
        DLQ-->>Router: Ok (drain queued readings first)
        Router->>Router: advance watermark to max timestamp
    else nothing new
        Router-->>Poll: Ok (no sink call)
    end
```

Nightscout deduplicates entries server-side by `date` and `type`, so the
sink does not perform its own pre-upload `GET` check (a shared last-entry
watermark was wrong for multi-source deployments).

## Build identity

`gluco_hub_build_info{version, git_sha, features}` is a constant
gauge set to `1` on first scrape. Joining other metrics on this
label-set lets dashboards group by build — useful for "which build
is leaking?" post-mortems and for sanity-checking that a deployment
rolled. `version` is `CARGO_PKG_VERSION`, `git_sha` is
`option_env!("GLUCO_HUB_GIT_SHA")` (set by CI:
`GLUCO_HUB_GIT_SHA=$(git rev-parse HEAD) cargo build`; falls back
to `"unknown"` for ad-hoc dev builds), `features` is the alphabetical,
comma-joined list of enabled Cargo features.

## HTTP routing

```mermaid
flowchart TB
    Req["incoming request"]
    Public["public router"]
    Bearer["require_bearer middleware"]
    ClockAuth["require_clock_auth middleware"]

    Req --> Public
    Public -->|"/healthz"| H["200 health.rs"]
    Public -->|"/api/v1/status"| S["200 status JSON / 503 no_reading_yet\nstatus.rs (no-store)"]
    Public -->|"/clock, /"| Shell["200 Clock View HTML shell"]
    Public -->|"/clock/session"| Session["exchange/renew bearer or cookie"]
    Public -->|"/metrics"| Bearer
    Public -->|"/glucose/*"| Bearer
    Public -->|"/clock/state /clock/history /clock/events"| ClockAuth
    Bearer -->|"token ok or auth disabled"| M["200 /metrics or /glucose/latest"]
    Bearer -->|"missing/wrong token"| AuthFail["401 AUTH001"]
    ClockAuth -->|"Bearer or clock cookie, or auth disabled"| ClockData["200 clock data"]
    ClockAuth -->|"missing/wrong/expired"| AuthFail
```

`/metrics`, `/glucose/*`, and the Clock View data endpoints (`/clock/state`,
`/clock/history`, `/clock/events`) run through
`axum::middleware::from_fn_with_state` only when
`GLUCO_HUB__HTTP__BEARER_TOKEN` is set. The Clock View data endpoints also
accept a short-lived `gluco_clock` HttpOnly cookie minted by
`GET /clock/session` or by the HTML shell when a valid Bearer header is
present; that cookie is rejected by `/metrics` and `/glucose/*`.
`/healthz`, `/api/v1/status`, and the Clock View HTML shell (`/clock`, `/`)
always stay public. Every response carries `X-Disclaimer:
not-for-medical-use`.

## Error-code namespaces

Every error variant in this codebase carries a stable `[XXXNNN]`
prefix in its `Display` impl. Source and sink providers wrap their
inner errors in `CoreError::Source` (`[CORE003]`) or `CoreError::Sink`
(`[CORE004]`), keeping the inner code in the wrapped message text. The
runtime fan-out and poll loop extract the leading prefix for logs and
metrics, so `error_code` labels reflect the wrapper today:

- `cgm_source_fetch_errors_total{error_code}` uses `CORE003` for wrapped
  source failures and `TIMEOUT` for fetch timeouts; the source-fetch error
  log records `error_code="CORE003"` (the timeout warning has no
  `error_code` field).
- `cgm_sink_push_errors_total{error_code}` and the sink-push warning use
  the first bracketed prefix of the wrapped error's `Display`, currently
  `CORE004` for wrapped sink failures; a push timeout records the metric
  label `TIMEOUT` (the timeout warning has no `error_code` field). An
  error without a parseable prefix maps to `UNKNOWN`.
- Inner LLU/NS/MQTT codes remain in the error `Display` (including wrapped
  `CoreError` messages), and the `scripts/*-dryrun.sh` exit codes classify
  the full error chain by these prefixes via `classify_by_prefix` in
  `main.rs`.

Per-sink connection failures logged directly by the MQTT sink's event
loop (before wrapping in `CoreError`) still report their inner
`MQTTxxx` code.

| Prefix | Source                                | Meaning |
| ------ | ------------------------------------- | ------- |
| CORE001 | `gluco-hub-core/src/error.rs`       | invalid glucose value |
| CORE002 | `gluco-hub-core/src/error.rs`       | invalid identifier (`PatientId`/`SourceId`) |
| CORE003 | `gluco-hub-core/src/error.rs`       | source error (wrapper) |
| CORE004 | `gluco-hub-core/src/error.rs`       | sink error (wrapper) |
| CFG001  | `gluco-hub/src/config.rs`           | failed to read or deserialize config (missing required field, bad value) |
| CFG002  | `gluco-hub/src/config.rs`           | config validation failed (validator) |
| CFG003  | `gluco-hub/src/config.rs`           | failed to read secret file (`password_file`) |
| CFG004  | `gluco-hub/src/config.rs`           | secret file is empty |
| CFG005  | `gluco-hub/src/main.rs`             | dryrun called without required `[…]` config block |
| CFG006  | `gluco-hub/src/config.rs`           | TOML references a Source/Sink whose Cargo feature is not compiled in |
| CFG007  | `gluco-hub/src/config.rs`           | a referenced secret env var resolved to an empty string |
| API001  | `gluco-hub/src/api/glucose.rs`      | `/glucose/latest` cache empty (503) |
| AUTH001 | `gluco-hub/src/api/auth.rs`         | missing or invalid bearer token / Clock View session (401) |
| LLU001  | `gluco-hub/src/sources/llu/error.rs`| HTTP transport error |
| LLU002  | `gluco-hub/src/sources/llu/error.rs`| LLU returned non-success status |
| LLU003  | `gluco-hub/src/sources/llu/error.rs`| invalid credentials (401 / status:2) |
| LLU004  | `gluco-hub/src/sources/llu/error.rs`| malformed response body |
| LLU005  | `gluco-hub/src/sources/llu/error.rs`| region redirect loop / too many redirects |
| LLU006  | `gluco-hub/src/sources/llu/error.rs`| unknown LibreLink Up region |
| LLU007  | `gluco-hub/src/sources/llu/error.rs`| could not parse LLU timestamp |
| LLU008  | `gluco-hub/src/sources/llu/error.rs`| LLU rejected token on a data endpoint (401) |
| LLU009  | `gluco-hub/src/sources/llu/error.rs`| no LLU connection matched selection |
| LLU010  | `gluco-hub/src/sources/llu/error.rs`| rate limited by LibreLink Up API (429) |
| LLU011  | `gluco-hub/src/sources/llu/error.rs`| invalid LibreLink Up authentication header |
| NS001   | `gluco-hub/src/sinks/nightscout/client.rs` | HTTP transport error |
| NS002   | `gluco-hub/src/sinks/nightscout/client.rs` | Nightscout rejected api-secret (401) |
| NS003   | `gluco-hub/src/sinks/nightscout/client.rs` | Nightscout returned non-success status (400/422 content rejection, 413 packet too large, unfollowed 3xx, 404; status also preserved in `CoreError::Sink`) |
| NS004   | `gluco-hub/src/sinks/nightscout/client.rs` | Nightscout returned a transient error (5xx, 429) |
| NS005   | `gluco-hub/src/sinks/nightscout/client.rs` | invalid Nightscout base URL |
| NS006   | `gluco-hub/src/sinks/nightscout/client.rs` | Nightscout forbidden (403) |
| MQTT001 | `gluco-hub/src/sinks/mqtt/error.rs` | TCP / socket-level transport failure |
| MQTT002 | `gluco-hub/src/sinks/mqtt/error.rs` | TLS handshake failed |
| MQTT003 | `gluco-hub/src/sinks/mqtt/error.rs` | Broker refused CONNECT (auth, banned client-id, busy) |
| MQTT004 | `gluco-hub/src/sinks/mqtt/error.rs` | Publish channel closed or full (EventLoop dead) |
| MQTT005 | `gluco-hub/src/sinks/mqtt/error.rs` | Local payload / serialisation error |
| MQTT006 | `gluco-hub/src/sinks/mqtt/error.rs` | Keep-alive timeout |
| MQTT007 | `gluco-hub/src/sinks/mqtt/error.rs` | MQTT protocol-state error / unexpected packet |
| MQTT008 | `gluco-hub/src/sinks/mqtt/error.rs` | mTLS client certificate error (read, parse, or configuration) |

## Cargo features

| Feature           | Crate(s)             | Effect |
| ----------------- | -------------------- | ------ |
| `source-llu`      | `gluco-hub`         | **Default.** Real LibreLink Up source. Honours `[source.llu]` and `[source.sources.*]`; takes precedence over `mock-source`. Activates `dep:reqwest`, `dep:sha2`, `jiff/tzdb-bundle-always`. |
| `sink-nightscout` | `gluco-hub`         | **Default.** Nightscout sink (`/api/v1/entries`). Honours `[sink.nightscout]`; fans out from the poller. Activates `dep:reqwest`, `dep:sha1`. |
| `sink-mqtt`       | `gluco-hub`         | MQTT v5 sink (rumqttc 0.25, rustls only). Honours `[sink.mqtt]`; LWT-driven `_health` topic, schema `v: 1` glucose payload, exponential reconnect backoff. Optional mTLS (`client_cert_file` + `client_key_file`), Tailscale MagicDNS discovery (`tailscale_hostname`), per-source client IDs/topics (`per_source`). Activates `dep:reqwest`, `dep:rumqttc`, `dep:bytes`, `dep:tokio-util`, `dep:rustls-pki-types`, `dep:rustls-native-certs`. Bundled in published GHCR images. |
| `mock-source`     | `gluco-hub`, `gluco-hub-core` | In-memory canned source for offline tests; opt-in only. |
| `integration-tests` | `gluco-hub`       | Test-only container-backed suite (enables `sink-mqtt`, `sink-nightscout`, `mock-source`, `testcontainers`, `uuid`). Requires Docker; not part of `task check`. |

`build_default_source(&Config)` and `build_sinks(&Config)` in
`main.rs` apply the feature gates at runtime. `verify_features(&Config)`
runs at startup (and on `check-config`) and rejects with `[CFG006]` if
the TOML references a Source/Sink whose feature is not compiled in —
a clear startup error beats silent data loss.

### Two layers, one decision per Source/Sink

Source/Sink activation is the product of two independent gates:

1. **Compile-time (Cargo feature).** Decides whether the code (and its
   dependency tree — `rumqttc`, `bytes`, `tokio-util` for MQTT, `sha1`
   for Nightscout, …) is in the binary at all. Optimises image size
   and `cargo deny` audit surface.
2. **Runtime (TOML block presence).** Decides whether a compiled-in
   sink actually runs in this deployment. `build_sinks` only pushes a
   sink onto the fan-out vector when the corresponding `[sink.…]`
   block is present in the loaded config.

Truth table for a single Sink (Source is symmetric):

| Cargo feature | TOML block | Result |
| ------------- | ---------- | ------ |
| on            | present    | sink runs |
| on            | absent     | sink silently skipped (intentional — operator opted out of this deployment) |
| off           | absent     | sink not in binary; no-op |
| off           | present    | `[CFG006]` at startup — operator intent vs. build reality mismatch |

The published GHCR image builds with `source-llu sink-nightscout
sink-mqtt` (see `Dockerfile` and `release.yml`), so only the runtime layer
matters for most operators: drop a `[sink.…]` block from `config.toml` to
disable that sink. The compile-time layer serves operators who build their
own image and want a smaller binary or tighter audit surface.

## Configuration reference

All keys live in TOML; `GLUCO_HUB__SECTION__KEY=…` overrides any value at
runtime (double underscore as separator). Supply secrets through
environment variables or `password_file` — never embed them in TOML.
`config.toml` itself is optional; built-in defaults apply when no file is
present.

| TOML path                           | Type     | Required | Validation | Notes |
| ----------------------------------- | -------- | -------- | ---------- | ----- |
| `[http] enabled`                    | bool     | no (default `true`) | bool | disable to run without a TCP listener (MQTT-only); liveness via `<state.dir>/.alive.<source>` |
| `[http] bind`                       | SocketAddr | yes (default `127.0.0.1:8080`) | parsed | safe local default; use `0.0.0.0:8080` in containers |
| `[http] bearer_token`               | SecretString | no | non-empty if set | supply via `GLUCO_HUB__HTTP__BEARER_TOKEN`; when set, `/metrics`, `/glucose/*`, and the Clock View data endpoints require auth. Ignored with a warning when `http.enabled = false` |
| `[poller] interval_secs`            | u64      | yes (default `60`) | range 30..=600 | LLU updates every ~60 s |
| `[source.llu] email`                | string   | yes (LLU only) | email format | |
| `[source.llu] password`             | SecretString | one of `password`/`password_file` required | non-empty | supply via `GLUCO_HUB__SOURCE__LLU__PASSWORD` |
| `[source.llu] password_file`        | path     | one of `password`/`password_file` required | readable non-empty file | 0600 file for Docker/K8s secrets; single trailing newline stripped |
| `[source.llu] region`               | string   | yes (LLU only) | matches the canonical region table | AE AP AU CA CN DE EU EU2 FR JP LA RU US |
| `[source.llu] patient_id`           | string   | no       | 1..=128 chars | pin specific patient when account has multiple |
| `[source.llu] version`              | string   | no       | 1..=32 chars, ASCII graphic or space | LLU app version header; default 4.17.0; override via `GLUCO_HUB__SOURCE__LLU__VERSION` or config |
| `[source.llu] timezone`             | string   | no       | 1..=64 chars, valid IANA name | patient's local timezone for `Timestamp` conversion (default `UTC`) |
| `[source.sources.<name>]`           | table    | no       | name 1..=21 ASCII `[A-Za-z0-9_-]`; same fields as `[source.llu]` | named multi-source accounts; `[source.llu]` wins (with warning) when both are present |
| `[sink.nightscout] base_url`        | string   | yes (NS only) | 5..=512 chars, `http://`/`https://`, no userinfo; plaintext `http` only for loopback | |
| `[sink.nightscout] api_secret`      | SecretString | yes (NS only) | non-empty | supply via `GLUCO_HUB__SINK__NIGHTSCOUT__API_SECRET`; raw secret, NOT pre-hashed |
| `[sink.nightscout] device`          | string   | no       | 1..=128 chars | shows in NS UI source column (default `gluco-hub`) |
| `[sink.nightscout] app`             | string   | no       | 1..=128 chars | NS app field (default `gluco-hub`) |
| `[sink.mqtt] broker_host`           | string   | yes (MQTT only) | 1..=253 chars | hostname or IP, no scheme |
| `[sink.mqtt] broker_port`           | u16      | yes (MQTT only) | 1..=65535 | 1883 plain, 8883 TLS by IANA |
| `[sink.mqtt] client_id`             | string   | yes (MQTT only) | 1..=23 chars, `[A-Za-z0-9_-]` | conservative MQTT 5 limit |
| `[sink.mqtt] username`              | string   | no       | 1..=256 chars | optional |
| `[sink.mqtt] password`              | SecretString | no | non-empty if set | supply via `GLUCO_HUB__SINK__MQTT__PASSWORD` |
| `[sink.mqtt] topic_prefix`          | string   | yes (MQTT only) | 1..=200 chars, no `+`/`#`, no leading/trailing `/` | publishes to `<prefix>/{glucose,_health,_stats}` |
| `[sink.mqtt] qos`                   | int      | no (default `1`) | 0\|1\|2 | glucose publish QoS |
| `[sink.mqtt] keep_alive_secs`       | u64      | no (default `30`) | 5..=300 | |
| `[sink.mqtt] session_expiry_secs`   | u32      | no (default `0`) | any | 0 = clean-start every connect |
| `[sink.mqtt] tls`                   | bool     | no (default `true`) | bool | flip to `false` only for local plaintext brokers |
| `[sink.mqtt] include_patient_id`    | bool     | no (default `true`) | bool | omit `patient` field from glucose payload when `false` |
| `[sink.mqtt] stats_interval_secs`   | u64      | no (default `60`) | 5..=3600 | refresh interval for the retained `_stats` snapshot |
| `[sink.mqtt] discovery_enabled`     | bool     | no (default `false`) | bool | opt-in HA MQTT auto-discovery |
| `[sink.mqtt] discovery_prefix`      | string   | no (default `homeassistant`) | 1..=200 chars, no `+`/`#`, no leading/trailing `/` | HA discovery topic prefix |
| `[sink.mqtt] device_name`           | string   | no | 1..=128 chars | friendly device name in HA; defaults to `Gluco Hub (<client_id>)` |
| `[sink.mqtt] discovery_unit`        | enum     | no (default `mgdl`) | `mgdl` \| `mmol` | HA discovery unit and `value_template`; wire payload always carries both |
| `[sink.mqtt] client_cert_file`      | string   | no | 1..=512 chars, path to PEM file | mTLS client certificate (pair with `client_key_file`; requires `tls = true`) |
| `[sink.mqtt] client_key_file`       | string   | no | 1..=512 chars, path to PEM file | mTLS client private key (pair with `client_cert_file`; requires `tls = true`) |
| `[sink.mqtt] tailscale_hostname`    | string   | no | 1..=253 chars, Tailscale MagicDNS name; rejected together with `tls = true` | resolve broker IP via tailscaled Local API at startup |
| `[sink.mqtt] per_source`            | bool     | no (default `false`) | bool | one MQTT sink per source: suffix `client_id` with `_<name>` (within 23 chars) and `topic_prefix` with `/<name>` |
| `[state] dir`                       | path     | no (default `./state`) | path | holds `dlq/<sink>.jsonl` and `.alive.<source>` heartbeat files |
| `[dlq] enabled`                     | bool     | no (default `true`) | bool | persist failed sink pushes to disk; `false` loses queued failures on restart |
| `[dlq] max_entries`                 | usize    | no (default `10000`) | range 100..=1_000_000 | per-sink cap; ~35 days at LLU's 5-min raster |

### Sink layering: SinkRouter → DlqSink → real sink

Every configured sink is wrapped in a `SinkRouter` for watermark
filtering. With the DLQ enabled (the default), the `SinkRouter` wraps a
`DlqSink`, which wraps the real transport:

```
Vec<Arc<SinkRouter>>            ← exposed to fan_out_to_sinks
        ↓                         (watermark filter; backfill semantics)
Arc<SinkRouter>
        ↓
Arc<DlqSink>                    ← persistent dead-letter queue
        ↓                         (failed pushes accumulate on disk,
Arc<dyn Sink>                     drain on next successful push)
        ↓
NightscoutSink / MqttSink       ← actual transport
```

With `[dlq] enabled = false`, `SinkRouter` wraps the real sink directly.
`SinkRouter`'s watermark only advances when the layered push (DLQ drain
+ live batch) returns `Ok` — so the watermark is always at-or-behind
"all readings confirmed delivered to the wire".

For `per_source = true` MQTT deployments, `build_sinks` creates one
`MqttSink` per configured source with its own truncated client ID and
topic prefix, and the router records that destination source so only the
matching poller pushes to it. Shared destinations (Nightscout, or MQTT
without `per_source`) accept every poller.

### Per-source watermark backfill

Every `Sink` is wrapped in a [`SinkRouter`](../gluco-hub/src/sink_router.rs)
that holds a `last_pushed_ts` watermark keyed per upstream `source_id`
(not one shared watermark — multiple sources fan out to the same
`SinkRouter` instances in a multi-source deployment, and their readings
are not chronologically comparable across sources). The fan-out passes
each source's own batch (LLU returns ~24 h of `graphData` per poll)
through each router, which drops readings `<= that source's watermark`
before calling `Sink::push`. On a successful push the watermark advances
to the highest timestamp in the attempted slice; on failure it stays put
and the next poll-cycle naturally replays the missed window.

Two operational properties fall out:

* **Steady-state burst reduction.** After the first poll, each sink
  only sees the 1 new reading per cycle, not the full 288-reading
  `graphData` slab. Critical for the MQTT sink, which would otherwise
  publish 288 messages/minute.
* **Recovery without DLQ.** If a sink is offline for one or several
  cycles, the watermark holds. As soon as the sink recovers, the next
  successful `push` sends every reading newer than the watermark — a
  drop-in gap-fill within LLU's 24 h history. (With the DLQ enabled,
  failures are also persisted, covering longer outages.)

Watermarks are in-memory only. After a process restart the first cycle
re-sends the full 24 h batch to each sink once; Nightscout deduplicates
server-side by `date` and `type`, while MQTT subscribers may see duplicate
readings. Persisting watermarks is not implemented. Two Prometheus
counters expose the routing decisions: `cgm_sink_filtered_total` (readings
skipped by the watermark filter) and `cgm_sink_replayed_total` (readings
sent in recovery — `pushed - 1` per cycle, since the steady-state
new-reading-per-cycle does not count).

### Persistent dead-letter queue (DLQ)

`DlqSink` lives between `SinkRouter` and the real sink and persists
failed pushes to disk so they survive process restarts and outage
windows longer than LLU's 24 h `graphData` history.

On each `push(batch)`:

1. Merge the in-memory queue with `batch`, deduplicated by
   `(source_id, patient_id, timestamp)` and sorted oldest-first across
   every source sharing this DLQ.
2. Try the inner sink in chunks of at most 500 readings, persisting the
   remainder after every delivered chunk — a timeout or cancellation
   keeps the progress of the chunks already delivered. On success: clear
   the queue, delete the file, bump `cgm_dlq_drained_total`. On failure,
   enforce `max_entries` only on the entries being persisted, dropping
   the oldest and bumping `cgm_dlq_evicted_total`, then persist
   atomically (`tempfile::NamedTempFile::persist`) and bump
   `cgm_dlq_enqueued_total` by the number of newly-added readings. A
   batch being delivered is never trimmed.
3. Classify failures from the explicit HTTP status carried in
   `CoreError::Sink` (set by `NightscoutSink`). Only HTTP 400 and 422 are
   content rejections; 413 means packet too large; redirects, auth
   401/403 (`[NS002]`/`[NS006]`), 404, 5xx/429, transport, timeouts and
   other errors are retryable with no rejection count or packet shrink.
   A rejected multi-reading packet (400/422/413, size > 1) counts nobody
   and halves the remembered packet size for every unchanged reading
   version in it; readings stay queued for later polls in smaller
   packets. A singleton 400/422 rejection counts once for that
   `(timestamp, source_id, patient_id, glucose, trend)` version. After
   three singleton rejections the reading is appended to
   `<sink>.poison.jsonl` (`cgm_dlq_poisoned_total`) and removed from the
   active queue; if the failed set is fully resolved by that discard the
   push returns success so the router watermark advances, otherwise it
   returns an error. A poison write failure keeps the reading queued. A
   singleton 413 is deferred with a warning and never counted or
   discarded. A corrected reading starts with fresh counters and packet
   size; counters and split progress are in-memory only.

On startup `DlqSink::open_with_shared_depth` reads any pre-existing JSONL
file into the in-memory queue, so the first push after a restart replays
whatever was outstanding when the previous run exited.

Per-sink files at `<state_dir>/dlq/<sink_name>.jsonl`, one JSON-encoded
`Reading` per line. Bounded by `[dlq] max_entries` (default 10000 ≈ 35
days at the LLU 5-min raster, allowed 100..=1_000_000). Disable wholesale
via `[dlq] enabled = false`. Readings individually rejected three times
on singleton HTTP 400/422 land in
`<state_dir>/dlq/<sink_name>.poison.jsonl`, which is never read back.

### Home Assistant MQTT auto-discovery (opt-in)

When `discovery_enabled = true`, the sink publishes two retained config
messages per ConnAck — one per HA entity, both grouped under one device
via a shared `device.identifiers` value:

| Topic                                                                        | Entity        | State reads                       |
| ---------------------------------------------------------------------------- | ------------- | --------------------------------- |
| `<discovery_prefix>/sensor/gluco_hub_<client_id>_glucose/config`             | Glucose value | `value_json.mgdl` (or `.mmol`)    |
| `<discovery_prefix>/sensor/gluco_hub_<client_id>_trend/config`               | Trend (enum)  | `value_json.trend`                |

The **glucose entity**:

* reads its state from `<topic_prefix>/glucose` via
  `value_template = "{{ value_json.mgdl }}"` (or `.mmol` when
  `discovery_unit = "mmol"`),
* derives availability from `<topic_prefix>/_health` via the boolean
  `online` field,
* exposes the full glucose JSON body as entity attributes
  (`json_attributes_topic` = `<topic_prefix>/glucose`) so existing
  templates reading `state_attr('sensor.<...>_glucose', 'trend')` keep
  working,
* sets `state_class = "measurement"` so HA's long-term statistics
  recorder ingests the series.

The **trend entity** is a sibling sensor that:

* reads its state from the same `<topic_prefix>/glucose` topic via
  `value_template = "{{ value_json.trend }}"` — a single MQTT publish
  updates both entities,
* declares `device_class = "enum"` with every `Trend` variant in
  `options` (`Flat`, `SingleUp`, `FortyFiveUp`, `DoubleUp`,
  `FortyFiveDown`, `SingleDown`, `DoubleDown`, `NotComputable`,
  `RateOutOfRange`) so HA treats it as a finite-state text sensor,
* carries a fixed `icon: "mdi:trending-up"`. Directional arrow icons
  per trend variant are intentionally **not** in the discovery payload
  — HA's MQTT discovery does not support templated `icon` fields, and
  arrow rendering belongs on the dashboard (a `template`/`mushroom`
  card with a state→icon mapping).

Both entities also carry `has_entity_name: true` (HA renders them as
`<Device Name> Glucose` / `<Device Name> Trend` and respects user
renames) and an `origin: { name, sw_version, support_url }` block (HA
2024.6+ idiom; surfaces the integration name and gluco-hub-rs version
in HA's device picker). The device block carries
`identifiers = ["gluco_hub_<client_id>"]`, manufacturer/model
`gluco-hub-rs`, `sw_version` = `CARGO_PKG_VERSION`, and a friendly name
that defaults to `Gluco Hub (<client_id>)` (or `device_name`).

The config payload shape is stable; field names match HA's [MQTT sensor
discovery schema](https://www.home-assistant.io/integrations/sensor.mqtt/)
verbatim. `unique_id` is derived from `client_id`, so renaming a
gluco-hub instance creates new HA entities rather than overwriting the
existing ones.

## Module map

```
gluco-hub-core/src/
├── lib.rs                  re-exports
├── model.rs                Reading, Trend, GlucoseMgDl, PatientId, SourceId
├── timestamp.rs            Timestamp wrapper over jiff timestamps
├── source.rs               Source trait
├── sink.rs                 Sink trait
├── cache.rs                ReadingCache
├── error.rs                CoreError
└── mock.rs                 MockSource (feature `mock-source`)

gluco-hub/src/
├── main.rs                 CLI (run / check-config / dryrun / ns-dryrun),
│                           poll loop + fan-out, source/sink builders
├── config.rs               Config + validators + resolve_secret_file
├── metrics.rs              Prometheus recorder + counter/gauge names
├── poll_status.rs          PollStatus shared via watch channel
├── sink_router.rs          SinkRouter — per-source watermark filter
├── dlq.rs                  DlqSink — persistent per-sink dead-letter queue
├── api/
│   ├── mod.rs              router + AppState + X-Disclaimer middleware
│   ├── auth.rs             bearer middleware + Clock View session cookies
│   ├── clock.rs            /clock HTML, /clock/state, /clock/history,
│   │                       /clock/events SSE, /clock/session
│   ├── clock.html          embedded Clock View page
│   ├── glucose.rs          GET /glucose/latest
│   ├── health.rs           GET /healthz
│   ├── metrics.rs          GET /metrics
│   └── status.rs           GET /api/v1/status
├── sources/
│   ├── mod.rs              gates llu by feature
│   └── llu/
│       ├── mod.rs          re-exports
│       ├── auth.rs         LluAuthClient: login + connections + graph
│       ├── headers.rs      version / product / User-Agent / account-id
│       ├── region.rs       Region enum + base URL table
│       ├── error.rs        LluError (LLU001..LLU011)
│       ├── wire.rs         JSON-shape types (Connection, GlucoseMeasurement)
│       ├── mapping.rs      Trend, timestamp, Reading conversions
│       └── source.rs       LluSource: token cache + 401 retry + Source impl
├── sinks/
│   ├── mod.rs              gates nightscout / mqtt by feature
│   ├── nightscout/
│   │   ├── mod.rs          re-exports
│   │   ├── wire.rs         NsEntry + NsDirection
│   │   ├── client.rs       NightscoutClient: post_entries, fetch_last_entry_date
│   │   └── sink.rs         NightscoutSink: Sink impl (no client-side dedup — see SinkRouter)
│   └── mqtt/
│       ├── mod.rs          re-exports + topic-layout doc
│       ├── error.rs        MqttError (MQTT001..MQTT008)
│       ├── stats.rs        MqttStatsState: live counters + snapshot
│       ├── wire.rs         GlucosePayload, HealthPayload, StatsPayload
│       ├── discovery.rs    Home Assistant discovery payloads
│       ├── tailscale.rs    Tailscale MagicDNS resolution
│       └── sink.rs         MqttSink: poll + stats tasks + Sink impl
├── e2e_tests.rs            (test-only) full LLU → cache → NS via wiremock
├── sink_routing_tests.rs   (test-only) sink/watermark routing tests
└── integration_tests/      (test-only, feature `integration-tests`)
                            container-backed Mosquitto / Nightscout suites
```
