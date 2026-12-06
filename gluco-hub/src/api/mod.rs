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
}

/// Build the public HTTP router with state.
///
/// Routing layout:
/// - `/healthz` is always public.
/// - `/metrics`, `/glucose/*` and the Clock View data endpoints (`/clock/state`,
///   `/clock/history`, `/clock/events`) run through the Bearer
///   middleware. If `bearer_token` is `None` the middleware
///   short-circuits to passthrough so unauthenticated local-dev usage
///   still works.
/// - `/api/v1/status` and the Clock View HTML shell (`/clock`, `/`) are
///   always public — the shell embeds display config only, never a
///   reading.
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
    // history) as `/glucose/*` and run through the identical optional
    // Bearer middleware — passthrough when `bearer_token` is `None`,
    // `401` on mismatch otherwise. Only the static HTML shell (`/clock`,
    // `/`) stays unconditionally public: it embeds display config only,
    // never a reading (see `clock_html`'s `patientLabel:null` — PHI is
    // fetched client-side from the routes below, never server-embedded).
    let clock_data = Router::new()
        .route("/state", get(clock::clock_state))
        .route("/history", get(clock::clock_history))
        .route("/events", get(clock::clock_events_sse))
        .route_layer(axum::middleware::from_fn_with_state(
            state.clone(),
            auth::require_bearer,
        ));

    public
        .merge(scrape)
        .nest("/glucose", glucose)
        .nest("/api/v1", api_v1)
        .nest("/clock", clock_data)
        // The bare `/clock` path (no trailing slash) is registered
        // separately so it resolves under the Ingress proxy; it is the
        // PHI-free HTML shell and intentionally not behind `/clock`'s
        // auth-gated nest above (which only covers `/clock/*`).
        .route("/clock", get(clock::clock_html))
        // Ingress proxy support: HA sidebar opens `/hassio/ingress/<slug>/`
        // which proxies to the add-on at `/`. The same clock.html is served
        // at the root so the sidebar renders the clock view directly instead
        // of following a redirect (which would exit the Ingress context).
        .route("/", get(clock::clock_html))
        .with_state(state)
        .layer(axum::middleware::from_fn(add_disclaimer_header))
        .layer(TraceLayer::new_for_http())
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
}
