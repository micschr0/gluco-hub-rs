// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use axum::routing::get;
use gluco_hub_core::ReadingCache;
use metrics_exporter_prometheus::PrometheusHandle;
use secrecy::SecretString;
use tokio::sync::{broadcast, watch};
use tower_http::trace::TraceLayer;

use crate::poll_status::PollStatus;

mod auth;
pub mod clock;
mod glucose;
mod health;
mod metrics;
mod status;

pub use clock::{
    ClockHistory, ClockReadingEvent, ClockSink, build_reading_event, new_history, push_history,
};

/// Header attached to every API response so downstream consumers
/// (Home Assistant, dashboards, scripts) can detect the
/// not-for-medical-use posture without parsing the body.
const X_DISCLAIMER_HEADER: HeaderName = HeaderName::from_static("x-disclaimer");
const X_DISCLAIMER_VALUE: HeaderValue = HeaderValue::from_static("not-for-medical-use");

/// Shared application state passed to handlers via `State<AppState>`.
///
/// `bearer_token` is `Some` only when `GLUCO_HUB__HTTP__BEARER_TOKEN` was
/// set at startup. The auth middleware checks this on
/// every request and short-circuits to `401` on mismatch.
///
/// `poll_status_tx` is owned here to keep the channel alive for the
/// lifetime of the server. The poll task gets a clone of the `Sender`;
/// HTTP handlers read via `poll_status_rx`.
///
/// `clock_tx` is a broadcast sender owned here to keep the channel open even
/// when no SSE client is connected. The poll task publishes a
/// `ClockReadingEvent` after each successful reading; `GET /clock/events`
/// handlers subscribe via `clock_tx.subscribe()`.
///
/// `clock_history` is a bounded ring buffer of recent `{ ts, mgdl }` points
/// backing `GET /clock/history` (the Clock View sparkline). The poll task
/// pushes one point per successful reading via `push_history`.
#[derive(Clone)]
pub struct AppState {
    pub shutdown: Option<tokio::sync::watch::Receiver<bool>>,
    pub cache: ReadingCache,
    pub metrics_handle: PrometheusHandle,
    pub bearer_token: Option<SecretString>,
    pub poll_status_tx: Arc<watch::Sender<PollStatus>>,
    pub poll_status_rx: watch::Receiver<PollStatus>,
    pub clock_tx: Arc<broadcast::Sender<ClockReadingEvent>>,
    pub clock_history: ClockHistory,
    /// Reflects whether the MQTT sink's poll loop has an active broker
    /// connection. Set to `true` on ConnAck, `false` on connection error.
    /// `None` when the MQTT sink is not configured.
    pub mqtt_connected: Option<Arc<AtomicBool>>,
    /// Current DLQ depth across all sinks. Updated by `DlqSink` on every
    /// push. `None` when the DLQ is not enabled or no sinks are configured.
    pub dlq_depth: Option<Arc<AtomicU64>>,
    /// Short-lived Clock View session credentials. Scoped to the clock data
    /// endpoints only; never accepted on `/glucose/*` or `/metrics`.
    pub(crate) clock_sessions: Arc<auth::ClockSessions>,
}

/// Construct the shared Clock View session store for `AppState`.
pub(crate) fn new_clock_sessions() -> Arc<auth::ClockSessions> {
    Arc::new(auth::ClockSessions::new())
}

/// Build the public HTTP router with state.
///
/// Routing layout:
/// - `/healthz` is always public.
/// - `/metrics` and `/glucose/*` run through the Bearer middleware. If
///   `bearer_token` is `None` the middleware short-circuits to passthrough
///   so unauthenticated local-dev usage still works.
/// - The Clock View data endpoints (`/clock/state`, `/clock/history`,
///   `/clock/events`) accept the Bearer header OR a short-lived clock-scoped
///   HttpOnly session cookie; the cookie is rejected by `/metrics` and
///   `/glucose/*`. `/clock/session` exchanges the configured Bearer (header
///   or one-time `?token=` link) for that cookie and renews it.
/// - `/api/v1/status` and the Clock View HTML shell (`/clock`, `/`) are
///   always public — the shell embeds display config only, never a reading
///   or the configured Bearer token.
pub fn router(state: AppState) -> Router {
    router_with_state(state)
}

pub(crate) fn router_with_state(state: AppState) -> Router {
    let public = Router::new().route("/healthz", get(health::healthz));
    let scrape = Router::new()
        .route("/metrics", get(metrics::metrics))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));

    let glucose = Router::new()
        .route("/latest", get(glucose::latest))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));

    let api_v1 = Router::new().route("/status", get(status::status));

    // Clock View data endpoints carry the same PHI (glucose value, trend,
    // history) as `/glucose/*`. They accept the configured Bearer header or
    // a short-lived clock-scoped session cookie — passthrough when
    // `bearer_token` is `None`, `401` on mismatch otherwise. The HTML shell
    // (`/clock`, `/`) stays public: it embeds display config only, never a
    // reading or the configured Bearer token.
    let clock_data = Router::new()
        .route("/state", get(clock::clock_state))
        .route("/history", get(clock::clock_history))
        .route("/events", get(clock::clock_events_sse))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_clock_auth,
        ));

    public
        .merge(scrape)
        .nest("/glucose", glucose)
        .nest("/api/v1", api_v1)
        .nest("/clock", clock_data)
        // The bare `/clock` path (no trailing slash) is registered
        // separately so it resolves under the Ingress proxy; it is the
        // PHI-free HTML shell and intentionally not behind `/clock`'s
        // auth-gated nest above (which only covers `/clock/*`). It mints a
        // Clock View session cookie only when the configured Bearer header
        // is present (or renews an existing valid cookie).
        .route("/clock", get(clock::clock_html))
        // One-time exchange and renewal endpoint. Not behind the clock data
        // middleware because it authenticates the configured Bearer itself
        // or validates the existing session cookie before rotating it.
        .route("/clock/session", get(clock::clock_session))
        // Ingress proxy support: HA sidebar opens `/hassio/ingress/<slug>/`
        // which proxies to the add-on at `/`. The same clock.html is served
        // at the root so the sidebar renders the clock view directly instead
        // of following a redirect (which would exit the Ingress context).
        .route("/", get(clock::clock_html))
        .with_state(state)
        .layer(axum::middleware::from_fn(add_disclaimer_header))
        .layer(TraceLayer::new_for_http().make_span_with(make_request_span))
}

/// `MakeSpan` for the request `TraceLayer`. Deliberately records only the
/// path — never the full URI — so query strings (which may carry the Clock
/// View one-time `?token=` exchange secret) stay out of logs.
fn make_request_span(request: &axum::http::Request<axum::body::Body>) -> tracing::Span {
    tracing::debug_span!(
        "request",
        method = %request.method(),
        path = %request.uri().path(),
        version = ?request.version(),
    )
}

/// Adds `X-Disclaimer: not-for-medical-use` to every outgoing response,
/// regardless of route or status code. Layered after the routing tree so
/// it covers `/healthz`, `/metrics`, and `/glucose/*` uniformly.
async fn add_disclaimer_header(req: Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    response
        .headers_mut()
        .insert(X_DISCLAIMER_HEADER, X_DISCLAIMER_VALUE);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn state(bearer: Option<&str>) -> AppState {
        let handle = crate::metrics::init_recorder().expect("recorder");
        let (tx, rx) = tokio::sync::watch::channel(crate::poll_status::PollStatus::default());
        let (clock_tx, _clock_rx) = broadcast::channel(16);
        AppState {
            shutdown: None,
            cache: ReadingCache::new(),
            metrics_handle: handle,
            bearer_token: bearer.map(|s| SecretString::from(s.to_string())),
            poll_status_tx: Arc::new(tx),
            poll_status_rx: rx,
            clock_tx: Arc::new(clock_tx),
            clock_history: new_history(),
            mqtt_connected: None,
            dlq_depth: None,
            clock_sessions: new_clock_sessions(),
        }
    }

    #[tokio::test]
    async fn healthz_returns_ok() {
        let app = router(state(None));
        let resp = app
            .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn glucose_passthrough_when_auth_disabled() {
        let app = router(state(None));
        let resp = app
            .oneshot(Request::get("/glucose/latest").body(Body::empty()).unwrap())
            .await
            .unwrap();
        // No bearer set → middleware passthrough; cache empty → 503.
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn glucose_unauthorized_without_header() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(Request::get("/glucose/latest").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error_code"], "AUTH001");
    }

    #[tokio::test]
    async fn glucose_unauthorized_with_wrong_token() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(
                Request::get("/glucose/latest")
                    .header(header::AUTHORIZATION, "Bearer nope")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn glucose_unauthorized_with_non_bearer_scheme() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(
                Request::get("/glucose/latest")
                    .header(header::AUTHORIZATION, "Basic supersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn glucose_passes_with_correct_token() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(
                Request::get("/glucose/latest")
                    .header(header::AUTHORIZATION, "Bearer supersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Token accepted; handler runs; cache empty → 503 with API001.
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error_code"], "API001");
    }

    #[tokio::test]
    async fn metrics_exposes_only_operational_data_and_respects_bearer() {
        use gluco_hub_core::Timestamp;
        use gluco_hub_core::{GlucoseMgDl, PatientId, Reading, SourceId, Trend};

        for (bearer, authorization, expected) in [
            (None, None, StatusCode::OK),
            (Some("synthetic-token"), None, StatusCode::UNAUTHORIZED),
            (
                Some("synthetic-token"),
                Some("Bearer synthetic-token"),
                StatusCode::OK,
            ),
        ] {
            let state = state(bearer);
            state.cache.update(&[Reading {
                patient_id: PatientId::new("synthetic-patient").unwrap(),
                source_id: SourceId::new("primary").unwrap(),
                timestamp: Timestamp::from_unix_seconds(1_700_000_000).unwrap(),
                glucose: GlucoseMgDl::new(167.25).unwrap(),
                trend: Trend::Flat,
            }]);
            let mut request = Request::get("/metrics");
            if let Some(value) = authorization {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = router(state)
                .oneshot(request.body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), expected);
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let text = std::str::from_utf8(&bytes).unwrap();
            for sensitive in [
                "cgm_glucose_mgdl",
                "synthetic-patient",
                "167.25",
                "1700000000",
            ] {
                assert!(!text.contains(sensitive), "unexpected field: {sensitive}");
            }
            if expected == StatusCode::OK {
                assert!(text.contains("gluco_hub_build_info"));
            }
        }
    }

    /// `X-Disclaimer` must appear on every API response, including
    /// healthz, metrics, and unauthorised / 503 paths — it's a posture
    /// signal, not a status signal.
    #[tokio::test]
    async fn x_disclaimer_header_present_on_all_responses() {
        let app = router(state(None));
        for path in ["/healthz", "/metrics", "/glucose/latest"] {
            let resp = app
                .clone()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let header = resp
                .headers()
                .get("x-disclaimer")
                .unwrap_or_else(|| panic!("X-Disclaimer missing on {path}"));
            assert_eq!(header.to_str().unwrap(), "not-for-medical-use", "{path}");
        }
    }

    #[tokio::test]
    async fn x_disclaimer_header_present_even_on_401() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(Request::get("/glucose/latest").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            resp.headers()
                .get("x-disclaimer")
                .and_then(|h| h.to_str().ok()),
            Some("not-for-medical-use"),
        );
    }

    #[tokio::test]
    async fn clock_state_unauthorized_without_header() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(Request::get("/clock/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["error_code"], "AUTH001");
    }

    #[tokio::test]
    async fn clock_history_and_events_unauthorized_without_header() {
        for path in ["/clock/history", "/clock/events"] {
            let app = router(state(Some("supersecret")));
            let resp = app
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error_code"], "AUTH001", "{path}");
        }
    }

    #[tokio::test]
    async fn clock_state_passes_with_correct_token() {
        let app = router(state(Some("supersecret")));
        let resp = app
            .oneshot(
                Request::get("/clock/state")
                    .header(header::AUTHORIZATION, "Bearer supersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        // Token accepted; handler runs; cache empty → 503, not 401.
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn clock_state_passthrough_when_auth_disabled() {
        let app = router(state(None));
        let resp = app
            .oneshot(Request::get("/clock/state").body(Body::empty()).unwrap())
            .await
            .unwrap();
        // No bearer set → middleware passthrough; cache empty → 503.
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// The HTML shell (bare `/clock` and root `/`) must stay reachable
    /// even with `bearer_token` set — it embeds display config only,
    /// never a reading, and Home Assistant Ingress cannot attach a
    /// custom `Authorization` header to the page navigation.
    #[tokio::test]
    async fn clock_html_and_root_stay_public_when_auth_enabled() {
        for path in ["/clock", "/"] {
            let app = router(state(Some("supersecret")));
            let resp = app
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
        }
    }

    // --- Clock View cookie session regression tests ---

    fn seed_reading(state: &AppState) {
        use gluco_hub_core::Timestamp;
        use gluco_hub_core::{GlucoseMgDl, PatientId, Reading, SourceId, Trend};
        state.cache.update(&[Reading {
            patient_id: PatientId::new("synthetic-patient").unwrap(),
            source_id: SourceId::new("primary").unwrap(),
            timestamp: Timestamp::from_unix_seconds(1_700_000_000).unwrap(),
            glucose: GlucoseMgDl::new(123.0).unwrap(),
            trend: Trend::Flat,
        }]);
    }

    fn set_cookie(resp: &axum::response::Response) -> Option<String> {
        resp.headers()
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    }

    fn cookie_pair(set_cookie: &str) -> String {
        set_cookie
            .split(';')
            .next()
            .expect("Set-Cookie always has a name=value pair")
            .trim()
            .to_string()
    }

    #[tokio::test]
    async fn clock_session_exchange_cookie_flow_and_cross_route_denial() {
        let st = state(Some("supersecret"));
        seed_reading(&st);
        push_history(&st.clock_history, 1_000, 100.0);
        let app = router(st);

        // One-time exchange: bearer query token -> 303 redirect + HttpOnly cookie.
        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/session?token=supersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("../clock"),
            "redirect must stay relative for HA Ingress prefixes"
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            resp.headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
        let raw_cookie = set_cookie(&resp).expect("exchange must set a cookie");
        for attr in ["Path=/", "HttpOnly", "SameSite=Strict", "Max-Age=300"] {
            assert!(raw_cookie.contains(attr), "missing {attr}: {raw_cookie}");
        }
        assert!(
            !raw_cookie.contains("Domain="),
            "cookie must be host-only: {raw_cookie}"
        );
        assert!(
            !raw_cookie.contains("Secure"),
            "plain HTTP request should not set Secure: {raw_cookie}"
        );
        let cookie = cookie_pair(&raw_cookie);
        let token = cookie
            .strip_prefix("gluco_clock=")
            .expect("cookie name")
            .to_string();
        assert!(token.len() >= 32, "session token must be high-entropy");
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(
            !String::from_utf8_lossy(&body).contains("supersecret"),
            "configured bearer leaked in exchange body"
        );

        // Same-origin fetch/EventSource-style cookie requests authorize clock data.
        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/state")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["value"], 123.0);
        let body_text = String::from_utf8_lossy(&body);
        assert!(!body_text.contains("supersecret"));
        assert!(!body_text.contains(&token));

        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/history")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/events")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // The clock credential must not authenticate any other protected route,
        // either as a cookie or as a Bearer token.
        for path in ["/glucose/latest", "/metrics"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "cookie on {path}");
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error_code"], "AUTH001", "cookie on {path}");

            let resp = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::AUTHORIZATION, format!("Bearer {token}"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "bearer on {path}");
        }

        // Renewal issues a fresh credential; the old one ages out on its own
        // short TTL so a lost renewal response does not end the session.
        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/session")
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let renewed_raw = set_cookie(&resp).expect("renewal must set a fresh cookie");
        let renewed_cookie = cookie_pair(&renewed_raw);
        assert_ne!(renewed_cookie, cookie);

        let resp = app
            .oneshot(
                Request::get("/clock/state")
                    .header(header::COOKIE, &renewed_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn clock_html_with_bearer_header_mints_cookie_without_embedding_bearer() {
        let st = state(Some("supersecret"));
        seed_reading(&st);
        let app = router(st);

        for path in ["/clock", "/"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::AUTHORIZATION, "Bearer supersecret")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{path}");
            let raw_cookie = set_cookie(&resp)
                .unwrap_or_else(|| panic!("Set-Cookie missing on authenticated {path}"));
            assert!(raw_cookie.contains("HttpOnly"));
            let cookie = cookie_pair(&raw_cookie);
            let token = cookie.strip_prefix("gluco_clock=").unwrap().to_string();
            let body = String::from_utf8(
                resp.into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
            )
            .unwrap();
            assert!(body.contains("auth:true"), "{path} must flag auth enabled");
            assert!(body.contains("sessionTtlMs:300000"));
            assert!(
                !body.contains("supersecret"),
                "configured bearer leaked in {path}"
            );
            assert!(!body.contains(&token), "session token leaked in {path}");
            assert!(!body.contains("token:"), "no token field in CLOCK_CONFIG");

            let resp = app
                .clone()
                .oneshot(
                    Request::get("/clock/state")
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "cookie from {path}");
        }

        // A raw `?token=` on the HTML shell is not an exchange and is never
        // reflected into the body or minted into a cookie.
        let resp = app
            .oneshot(
                Request::get("/clock?token=supersecret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie(&resp).is_none());
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(!body.contains("supersecret"));
    }

    #[tokio::test]
    async fn clock_session_header_exchange_secure_cookie_and_errors() {
        let app = router(state(Some("supersecret")));

        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/session")
                    .header(header::AUTHORIZATION, "Bearer supersecret")
                    .header("x-forwarded-proto", "https")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("../clock")
        );
        let raw_cookie = set_cookie(&resp).expect("header exchange must set a cookie");
        assert!(
            raw_cookie.contains("; Secure"),
            "TLS proxy must set Secure: {raw_cookie}"
        );
        assert!(raw_cookie.contains("HttpOnly"));

        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/session?token=supersecret")
                    .header("forwarded", "for=192.0.2.1;proto=https")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert!(set_cookie(&resp).unwrap().contains("; Secure"));

        let resp = app
            .clone()
            .oneshot(
                Request::get("/clock/session?token=supersecret")
                    .header("x-forwarded-proto", "http")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert!(!set_cookie(&resp).unwrap().contains("; Secure"));

        for req in [
            Request::get("/clock/session?token=wrong")
                .body(Body::empty())
                .unwrap(),
            Request::get("/clock/session").body(Body::empty()).unwrap(),
            Request::get("/clock/session")
                .header(header::COOKIE, "gluco_clock=forged")
                .body(Body::empty())
                .unwrap(),
        ] {
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
            assert!(set_cookie(&resp).is_none());
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            assert_eq!(
                resp.headers()
                    .get(header::REFERRER_POLICY)
                    .and_then(|v| v.to_str().ok()),
                Some("no-referrer")
            );
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(json["error_code"], "AUTH001");
        }

        // A Clock View session token is not the configured bearer and cannot
        // be exchanged for a new session.
        let st = state(Some("supersecret"));
        let clock_token = st
            .clock_sessions
            .mint(std::time::Duration::from_secs(300))
            .expect("mint");
        let app = router(st);
        let uri = format!("/clock/session?token={clock_token}");
        let resp = app
            .oneshot(Request::get(uri.as_str()).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn clock_session_forged_and_expired_credentials_rejected() {
        let st = state(Some("supersecret"));
        seed_reading(&st);
        let expired = st
            .clock_sessions
            .mint(std::time::Duration::ZERO)
            .expect("mint expired");
        let app = router(st);

        for cookie in [
            "gluco_clock=not-a-real-session".to_string(),
            format!("gluco_clock={expired}"),
        ] {
            for path in ["/clock/state", "/clock/history", "/clock/events"] {
                let resp = app
                    .clone()
                    .oneshot(
                        Request::get(path)
                            .header(header::COOKIE, &cookie)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::UNAUTHORIZED,
                    "{path} with {cookie}"
                );
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(json["error_code"], "AUTH001", "{path} with {cookie}");
            }
            let resp = app
                .clone()
                .oneshot(
                    Request::get("/clock/session")
                        .header(header::COOKIE, &cookie)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::UNAUTHORIZED,
                "renewal with {cookie}"
            );
        }

        // The public shell stays reachable with only an expired cookie, but
        // it does not mint or renew a session.
        let resp = app
            .oneshot(
                Request::get("/clock")
                    .header(header::COOKIE, format!("gluco_clock={expired}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie(&resp).is_none());
    }

    #[tokio::test]
    async fn clock_auth_disabled_passthrough_and_no_cookie_minting() {
        let app = router(state(None));
        for path in ["/clock/state", "/clock/history", "/clock/events"] {
            let resp = app
                .clone()
                .oneshot(
                    Request::get(path)
                        .header(header::COOKIE, "gluco_clock=forged")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_ne!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
        }

        let resp = app
            .clone()
            .oneshot(Request::get("/clock/session").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::SEE_OTHER);
        assert_eq!(
            resp.headers()
                .get(header::LOCATION)
                .and_then(|v| v.to_str().ok()),
            Some("../clock")
        );
        assert!(set_cookie(&resp).is_none());

        let resp = app
            .oneshot(
                Request::get("/clock")
                    .header(header::AUTHORIZATION, "Bearer anything")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(set_cookie(&resp).is_none());
        let body = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(body.contains("auth:false"));
    }
}
