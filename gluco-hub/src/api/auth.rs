// SPDX-License-Identifier: AGPL-3.0-or-later

//! Authentication middleware and short-lived Clock View sessions.
//!
//! - `require_bearer`: requires `Authorization: Bearer <token>` — used on
//!   `/glucose/*` and `/metrics`.
//! - `require_clock_auth`: used on the Clock View data endpoints
//!   (`/clock/state`, `/clock/history`, `/clock/events`). Accepts the
//!   configured Bearer header OR a short-lived, clock-scoped session cookie
//!   minted by `/clock` (when the configured Bearer header is present) or by
//!   the one-time `/clock/session` exchange. The cookie never grants access
//!   to any other route.
//! - Disabled (passthrough) when `AppState::bearer_token` is `None` —
//!   the operator opts in by setting `GLUCO_HUB__HTTP__BEARER_TOKEN`.
//! - Comparisons use `subtle::ConstantTimeEq` to keep timing flat across
//!   right/wrong credentials.
//! - On failure, returns `401` with a stable JSON error_code (`AUTH001`)
//!   so the metrics counter labels stay grep-friendly.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use base64::Engine as _;
use secrecy::{ExposeSecret, SecretString};
use serde_json::json;
use subtle::ConstantTimeEq;

use super::AppState;

/// Clock View session cookie name.
pub(crate) const CLOCK_SESSION_COOKIE: &str = "gluco_clock";
/// Short lifetime of a Clock View session credential.
pub(crate) const CLOCK_SESSION_TTL: Duration = Duration::from_secs(300);
/// Bound the in-memory session table; the soonest-expiring entry is evicted.
const MAX_CLOCK_SESSIONS: usize = 64;

struct ClockSession {
    token: String,
    expires_at: Instant,
}

/// In-memory store of short-lived Clock View credentials.
///
/// Tokens are random 256-bit values and are only accepted on the Clock View
/// data endpoints; the configured API Bearer token is never stored here.
#[derive(Default)]
pub(crate) struct ClockSessions {
    sessions: Mutex<Vec<ClockSession>>,
}

impl ClockSessions {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Mint a new credential valid for `ttl`, pruning expired entries.
    pub(crate) fn mint(&self, ttl: Duration) -> Result<String, getrandom::Error> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)?;
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes);
        let now = Instant::now();
        let mut sessions = lock_sessions(&self.sessions);
        sessions.retain(|s| s.expires_at > now);
        if sessions.len() >= MAX_CLOCK_SESSIONS
            && let Some(idx) = sessions
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.expires_at)
                .map(|(idx, _)| idx)
        {
            sessions.remove(idx);
        }
        sessions.push(ClockSession {
            token: token.clone(),
            expires_at: now + ttl,
        });
        Ok(token)
    }

    /// Verify a presented credential against all unexpired sessions in
    /// constant time. Expired credentials are rejected.
    pub(crate) fn verify(&self, candidate: &str) -> bool {
        let now = Instant::now();
        let sessions = lock_sessions(&self.sessions);
        let mut matched = false;
        for session in sessions.iter().filter(|s| s.expires_at > now) {
            matched |= token_eq(&session.token, candidate);
        }
        matched
    }

    /// Rotate a valid credential into a fresh one. Returns `Ok(None)` when
    /// the presented credential is missing, forged, or expired. The old
    /// credential is left to expire naturally so a lost renewal response does
    /// not log a long-lived display out.
    pub(crate) fn renew(
        &self,
        candidate: &str,
        ttl: Duration,
    ) -> Result<Option<String>, getrandom::Error> {
        if !self.verify(candidate) {
            return Ok(None);
        }
        self.mint(ttl).map(Some)
    }
}

fn lock_sessions(
    sessions: &Mutex<Vec<ClockSession>>,
) -> std::sync::MutexGuard<'_, Vec<ClockSession>> {
    match sessions.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn token_eq(a: &str, b: &str) -> bool {
    // Explicit length check before ct_eq: pad-and-compare would make
    // "secret" == "secret\0" (authentication bypass). Token length is
    // operator-controlled or fixed by the session generator, not
    // secret-derived, so a fast-path false on length mismatch is safe.
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Compare a presented value against the configured API token in constant time.
pub(crate) fn token_matches(secret: &SecretString, provided: &str) -> bool {
    token_eq(secret.expose_secret(), provided)
}

/// Extract the token from an `Authorization: Bearer <token>` header.
pub(crate) fn bearer_from_headers(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
}

/// Whether the request carries the configured API Bearer token in its header.
pub(crate) fn bearer_header_matches(secret: &SecretString, headers: &HeaderMap) -> bool {
    bearer_from_headers(headers)
        .map(|token| token_matches(secret, token))
        .unwrap_or(false)
}

/// All values of the Clock View session cookie in a request, if any.
fn clock_cookie_values(headers: &HeaderMap) -> Vec<&str> {
    let mut values = Vec::new();
    for header_value in headers.get_all(header::COOKIE) {
        let Ok(raw) = header_value.to_str() else {
            continue;
        };
        for pair in raw.split(';') {
            if let Some((name, value)) = pair.trim().split_once('=')
                && name.trim() == CLOCK_SESSION_COOKIE
            {
                values.push(value.trim());
            }
        }
    }
    values
}

/// Return the first Clock View cookie value that matches an unexpired session.
pub(crate) fn valid_clock_cookie<'a>(state: &AppState, headers: &'a HeaderMap) -> Option<&'a str> {
    clock_cookie_values(headers)
        .into_iter()
        .find(|candidate| state.clock_sessions.verify(candidate))
}

/// Issue a fresh Clock View session credential, rotating `existing` when it is
/// a valid session cookie.
pub(crate) fn issue_clock_session(
    state: &AppState,
    existing: Option<&str>,
) -> Result<Option<String>, getrandom::Error> {
    match existing {
        Some(old) => state.clock_sessions.renew(old, CLOCK_SESSION_TTL),
        None => state.clock_sessions.mint(CLOCK_SESSION_TTL).map(Some),
    }
}

/// Whether the request arrived over HTTPS directly or via a TLS-terminating
/// reverse proxy. Used to add the `Secure` cookie attribute.
pub(crate) fn request_is_secure(headers: &HeaderMap) -> bool {
    if let Some(proto) = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        && proto
            .split(',')
            .next()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("https"))
    {
        return true;
    }
    if let Some(forwarded) = headers.get("forwarded").and_then(|v| v.to_str().ok()) {
        for element in forwarded.split(',') {
            for param in element.split(';') {
                if let Some((name, value)) = param.trim().split_once('=')
                    && name.eq_ignore_ascii_case("proto")
                    && value.trim().trim_matches('"').eq_ignore_ascii_case("https")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Build the `Set-Cookie` header for a Clock View session credential.
/// Host-only (no `Domain`), HttpOnly, SameSite=Strict, Path=/, short Max-Age.
pub(crate) fn clock_cookie_header(token: &str, secure: bool) -> HeaderValue {
    let mut value = format!(
        "{CLOCK_SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        CLOCK_SESSION_TTL.as_secs()
    );
    if secure {
        value.push_str("; Secure");
    }
    HeaderValue::from_str(&value).expect("clock cookie value is ASCII by construction")
}

/// The stable `401` response shared by all auth middleware variants.
pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "error_code": "AUTH001",
            "message": "missing or invalid token",
        })),
    )
        .into_response()
}

/// Middleware function. Wired via `axum::middleware::from_fn_with_state`
/// onto the protected sub-router; never as a global layer.
pub async fn require_bearer(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(secret) = state.bearer_token.as_ref() else {
        return next.run(request).await;
    };

    if !bearer_header_matches(secret, request.headers()) {
        return unauthorized();
    }
    next.run(request).await
}

/// Middleware for the Clock View data endpoints. Accepts the configured
/// Bearer header OR a valid short-lived Clock View session cookie. The cookie
/// is deliberately NOT accepted by [`require_bearer`], so it cannot reach
/// `/glucose/*` or `/metrics`.
pub async fn require_clock_auth(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(secret) = state.bearer_token.as_ref() else {
        return next.run(request).await;
    };

    let header_ok = bearer_header_matches(secret, request.headers());
    let cookie_ok = valid_clock_cookie(&state, request.headers()).is_some();

    if !(header_ok || cookie_ok) {
        return unauthorized();
    }
    next.run(request).await
}
