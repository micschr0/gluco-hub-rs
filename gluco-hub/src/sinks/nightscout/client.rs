// SPDX-License-Identifier: AGPL-3.0-or-later

//! Nightscout v3 HTTP client.
//!
//! Auth path: `api-secret: <sha1_hex(API_SECRET)>` — Nightscout v3
//! continues to accept the legacy SHA-1 header for backward
//! compatibility. The modern path is `Authorization: Bearer <jwt>` from
//! `/api/v2/authorization/request/<accessToken>`.
//!
//! We deliberately ship the SHA-1 path for V1 because:
//!
//! - it works against every NS deployment we tested against (the JWT
//!   path is opt-in on the NS side),
//! - it adds zero round-trips per scrape, and
//! - it is wiremock-testable without a JWT issuer.
//!
//! The JWT path is on the V2 roadmap as `NsAuth::Bearer`.
//!
//! SHA-1 here is a request-shape choice mandated by NS, not a security
//! choice — actual transport security comes from the rustls-protected
//! TLS connection to the NS host.

use gluco_hub_core::Reading;
use secrecy::{ExposeSecret, SecretString};
use sha1::{Digest, Sha1};
use thiserror::Error;
use tracing::debug;

use super::wire::{NsEntry, entry_from_reading};

/// Errors surfaced by the Nightscout client. Each variant carries a
/// stable `error_code` (the bracketed prefix in `Display`) so logs and
/// metrics labels stay grep-friendly.
#[derive(Debug, Error)]
pub enum NsError {
    #[error("[NS001] HTTP transport error: {0}")]
    Transport(String),

    #[error("[NS002] Nightscout rejected api-secret: 401")]
    Unauthorized,

    #[error("[NS003] Nightscout returned non-success status: {status}")]
    Status { status: u16 },

    #[error("[NS004] Nightscout returned a transient error: {status}")]
    Retryable { status: u16 },

    #[error("[NS005] invalid base URL: {reason}")]
    InvalidBaseUrl { reason: String },

    #[error("[NS006] Nightscout forbidden: 403")]
    Forbidden,
}

impl NsError {
    /// Stable string identifier per error variant. Used by the
    /// `Display` impl above (which is what callers actually read);
    /// kept as a separate accessor so future typed retry policies
    /// can match without parsing the formatted message.
    #[allow(dead_code)]
    pub fn error_code(&self) -> &'static str {
        match self {
            NsError::Transport(_) => "NS001",
            NsError::Unauthorized => "NS002",
            NsError::Status { .. } => "NS003",
            NsError::Retryable { .. } => "NS004",
            NsError::InvalidBaseUrl { .. } => "NS005",
            NsError::Forbidden => "NS006",
        }
    }
}

impl From<reqwest::Error> for NsError {
    fn from(value: reqwest::Error) -> Self {
        NsError::Transport(value.to_string())
    }
}

/// Compute the `api-secret` header value from the raw secret per the
/// Nightscout `lib/api3/security.js` convention: lowercase hex of the
/// SHA-1 digest of the secret bytes.
pub fn api_secret_header(secret: &SecretString) -> String {
    let digest = Sha1::digest(secret.expose_secret().as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest.iter() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", byte);
    }
    out
}

#[derive(Clone)]
pub struct NightscoutClient {
    base_url: String,
    secret: SecretString,
    http: reqwest::Client,
    device: Option<String>,
    app: Option<String>,
}

impl std::fmt::Debug for NightscoutClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NightscoutClient")
            .field("base_url", &self.base_url)
            .field("secret", &"[REDACTED]")
            .field("device", &self.device)
            .field("app", &self.app)
            .finish()
    }
}

impl NightscoutClient {
    pub fn new(base_url: impl Into<String>, secret: SecretString) -> Result<Self, NsError> {
        let base_url = base_url.into();
        let trimmed = base_url.trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            return Err(NsError::InvalidBaseUrl {
                reason: "base_url is empty".into(),
            });
        }
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            // Never follow redirects: a 301/302 would turn POST into GET and
            // drop the body, while a cross-host 307/308 could leak api-secret.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(NsError::from)?;
        Ok(Self {
            base_url: trimmed,
            secret,
            http,
            device: None,
            app: None,
        })
    }

    /// Identify this service in the Nightscout UI's source column.
    pub fn with_device(mut self, device: impl Into<String>) -> Self {
        self.device = Some(device.into());
        self
    }

    /// App name attached to every uploaded entry.
    pub fn with_app(mut self, app: impl Into<String>) -> Self {
        self.app = Some(app.into());
        self
    }

    fn entries_url(&self) -> String {
        format!("{}/api/v1/entries", self.base_url)
    }

    /// `GET /api/v1/entries.json?count=1` — return the millisecond `date` of
    /// the newest entry already known to Nightscout, or `None` when the
    /// server has no entries yet.
    ///
    /// NS v1 returns a bare JSON array; the `.json` suffix is required for
    /// JSON content negotiation. Both the wrapped `{"result": [...]}` shape
    /// and a bare top-level array are accepted for forward-compat. A
    /// `404 Not Found` (some self-hosted NS instances expose no `entries`
    /// collection until the first write) is treated as "empty registry" and
    /// returns `Ok(None)` rather than an error.
    pub async fn fetch_last_entry_date(&self) -> Result<Option<i64>, NsError> {
        let url = format!("{}.json?count=1", self.entries_url());
        let resp = self
            .http
            .get(url)
            .header("api-secret", api_secret_header(&self.secret))
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await?;

        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(NsError::Unauthorized);
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(NsError::Forbidden);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            let code = status.as_u16();
            if code == 429 || (500..=599).contains(&code) {
                return Err(NsError::Retryable { status: code });
            }
            return Err(NsError::Status { status: code });
        }
        let raw = resp.bytes().await?;
        // Empty body — same meaning as an empty registry.
        if raw.is_empty() {
            return Ok(None);
        }
        // Try the wrapped shape first (newer NS); fall back to a bare
        // array (older NS). When neither parses, treat as "no hint" and
        // let the sink post everything — better than erroring and
        // skipping the upload entirely.
        #[derive(serde::Deserialize)]
        struct Wrapped {
            result: Vec<RawEntry>,
        }
        #[derive(serde::Deserialize)]
        struct RawEntry {
            date: Option<i64>,
        }
        let entries: Vec<RawEntry> = if let Ok(w) = serde_json::from_slice::<Wrapped>(&raw) {
            w.result
        } else if let Ok(arr) = serde_json::from_slice::<Vec<RawEntry>>(&raw) {
            arr
        } else {
            tracing::warn!("ns lastEntry: decode failed; falling back to post-all");
            return Ok(None);
        };
        Ok(entries.into_iter().filter_map(|e| e.date).max())
    }

    /// `POST /api/v1/entries` with a JSON array of entries derived from
    /// `readings`. An empty `readings` slice is a no-op.
    ///
    /// Status mapping (per attempt):
    /// - 2xx → `Ok(())`. Empty body on `201 Created` is normal.
    /// - 401 → `NsError::Unauthorized` (`NS002`; retryable in the DLQ, no
    ///   immediate HTTP retry).
    /// - 403 → `NsError::Forbidden` (`NS006`; retryable in the DLQ, no
    ///   immediate HTTP retry).
    /// - 429, 5xx → `NsError::Retryable { status }` — automatically
    ///   retried up to [`MAX_POST_RETRIES`] times with exponential
    ///   backoff (200 ms, 400 ms). The final failure surfaces with
    ///   the same status as the last attempt.
    /// - Anything else (including redirects, which are never followed) →
    ///   `NsError::Status { status }`. `NightscoutSink` preserves the
    ///   HTTP status so the DLQ treats only 400/422 as content rejections,
    ///   413 as packet-too-large, and all other statuses as retryable.
    ///
    /// Each retry increments
    /// `cgm_sink_post_retry_total{sink="nightscout", attempt=N}`. No
    /// `Retry-After` header parsing in V1 — the bounded backoff is
    /// chosen to ride out the 1–3 s blips typical of NS instances
    /// behind a CDN without amplifying real outages.
    pub async fn post_entries(&self, readings: &[Reading]) -> Result<(), NsError> {
        if readings.is_empty() {
            debug!("ns post_entries: empty batch, skipping");
            return Ok(());
        }
        let body: Vec<NsEntry> = readings
            .iter()
            .map(|r| entry_from_reading(r, self.device.as_deref(), self.app.as_deref()))
            .collect();

        let mut attempt: u32 = 0;
        loop {
            match self.try_post_entries(&body).await {
                Ok(()) => return Ok(()),
                Err(NsError::Retryable { status }) if attempt < MAX_POST_RETRIES => {
                    attempt += 1;
                    let delay = retry_backoff(attempt);
                    ::metrics::counter!(
                        crate::metrics::COUNTER_SINK_RETRY,
                        "sink" => "nightscout",
                        "attempt" => attempt.to_string(),
                    )
                    .increment(1);
                    tracing::warn!(
                        attempt,
                        status,
                        delay_ms = delay.as_millis() as u64,
                        "ns retryable; backing off"
                    );
                    tokio::time::sleep(delay).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn try_post_entries(&self, body: &[NsEntry]) -> Result<(), NsError> {
        let resp = self
            .http
            .post(self.entries_url())
            .header("api-secret", api_secret_header(&self.secret))
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(body)
            .send()
            .await?;
        let status = resp.status();
        if status.is_success() {
            return Ok(());
        }
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(NsError::Unauthorized);
        }
        if status == reqwest::StatusCode::FORBIDDEN {
            return Err(NsError::Forbidden);
        }
        let code = status.as_u16();
        if code == 429 || (500..=599).contains(&code) {
            return Err(NsError::Retryable { status: code });
        }
        Err(NsError::Status { status: code })
    }
}

/// Bounded retry budget per `post_entries` call. With base 200 ms,
/// the worst-case wall time is `200 + 400 = 600 ms` of sleep before
/// returning the final error — well under the smallest valid
/// `[poller] interval_secs = 30 s`, so retries never bleed into the
/// next poll tick.
const MAX_POST_RETRIES: u32 = 2;

fn retry_backoff(attempt: u32) -> std::time::Duration {
    // attempt=1 → 200ms, attempt=2 → 400ms.
    std::time::Duration::from_millis(200_u64 << (attempt.saturating_sub(1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gluco_hub_core::Timestamp;
    use gluco_hub_core::{GlucoseMgDl, PatientId, SourceId, Trend};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn reading() -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::from_unix_seconds(1_700_000_000).unwrap(),
            glucose: GlucoseMgDl::new(142.0).unwrap(),
            trend: Trend::Flat,
        }
    }

    fn client(server: &MockServer) -> NightscoutClient {
        NightscoutClient::new(server.uri(), SecretString::from("test-secret")).expect("client")
    }

    #[test]
    fn api_secret_header_matches_known_vector() {
        // sha1("test-secret") = fe1bae27cb7c1fb823f496f286e78f1d2ae87734
        assert_eq!(
            api_secret_header(&SecretString::from("test-secret")),
            "fe1bae27cb7c1fb823f496f286e78f1d2ae87734"
        );
    }

    #[test]
    fn rejects_empty_base_url() {
        let err = NightscoutClient::new("", SecretString::from("x")).unwrap_err();
        assert_eq!(err.error_code(), "NS005");
    }

    #[test]
    fn empty_batch_is_a_noop() {
        // No mock configured: if the client made an HTTP call, the test
        // would hang or fail. Instead it must short-circuit.
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let c = NightscoutClient::new("http://127.0.0.1:1", SecretString::from("x"))
                .expect("client");
            c.post_entries(&[]).await.expect("noop");
        });
    }

    #[tokio::test]
    async fn happy_path_posts_with_correct_header_and_body() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .and(header(
                "api-secret",
                "fe1bae27cb7c1fb823f496f286e78f1d2ae87734",
            ))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        client(&server)
            .post_entries(&[reading()])
            .await
            .expect("post");

        let req = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .find(|r| r.url.path() == "/api/v1/entries")
            .expect("entries request");
        let body: serde_json::Value = serde_json::from_slice(&req.body).expect("json");
        let entry = body.get(0).expect("one entry");
        assert_eq!(entry["sgv"], 142);
        assert_eq!(entry["direction"], "Flat");
        assert_eq!(entry["type"], "sgv");
        assert!(entry.get("trend").is_none());
        assert_eq!(entry["date"], 1_700_000_000_000_i64);
    }

    #[tokio::test]
    async fn maps_401_to_unauthorized() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Unauthorized));
    }

    #[tokio::test]
    async fn maps_502_to_retryable_after_exhausting_retries() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Retryable { status: 502 }));
        // 1 initial attempt + MAX_POST_RETRIES retries (2) = 3 POSTs.
        let posts = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 3, "expected initial + 2 retries");
    }

    #[tokio::test]
    async fn retries_succeed_after_two_502s_then_201() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        client(&server)
            .post_entries(&[reading()])
            .await
            .expect("ok after retries");
        let posts = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 3, "two 502s + one 201");
    }

    #[tokio::test]
    async fn non_retryable_400_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(400))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Status { status: 400 }));
        let posts = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .count();
        assert_eq!(posts, 1, "400 must be terminal — no retry");
    }

    #[tokio::test]
    async fn maps_429_to_retryable() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Retryable { status: 429 }));
    }

    #[tokio::test]
    async fn maps_403_to_forbidden_ns006() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Forbidden));
        assert_eq!(err.error_code(), "NS006");
        assert!(err.to_string().starts_with("[NS006]"));
    }

    #[tokio::test]
    async fn redirect_302_post_is_error_and_not_followed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(302).insert_header("Location", "/api/v1/entries"))
            .mount(&server)
            .await;
        let err = client(&server)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Status { status: 302 }));
        let requests = server.received_requests().await.expect("requests");
        assert_eq!(requests.len(), 1, "302 redirect must not be followed");
        assert_eq!(requests[0].method.as_str(), "POST");
        assert!(!requests[0].body.is_empty(), "POST body must be sent once");
    }

    #[tokio::test]
    async fn cross_host_307_does_not_forward_secret_or_body() {
        let source = MockServer::start().await;
        let target = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/api/v1/entries", target.uri())),
            )
            .mount(&source)
            .await;
        let err = client(&source)
            .post_entries(&[reading()])
            .await
            .unwrap_err();
        assert!(matches!(err, NsError::Status { status: 307 }));
        let target_requests = target.received_requests().await.expect("requests");
        assert!(
            target_requests.is_empty(),
            "cross-host 307 must not forward api-secret or body"
        );
        let source_requests = source.received_requests().await.expect("requests");
        assert_eq!(source_requests.len(), 1);
        assert_eq!(source_requests[0].method.as_str(), "POST");
        assert_eq!(
            source_requests[0]
                .headers
                .get("api-secret")
                .and_then(|v| v.to_str().ok()),
            Some("fe1bae27cb7c1fb823f496f286e78f1d2ae87734")
        );
        assert!(!source_requests[0].body.is_empty());
    }
}
