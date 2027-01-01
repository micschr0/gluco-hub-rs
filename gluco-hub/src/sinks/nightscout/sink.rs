// SPDX-License-Identifier: AGPL-3.0-or-later

//! `NightscoutSink` — implements `Sink` over `NightscoutClient`.
//!
//! The trait error type is `CoreError`, but we want the inner LLU/NS
//! `error_code` ("NS001"…"NS006") to survive into metrics labels. We
//! embed the code as a `[NSxxx]` prefix in `CoreError::Sink::message`
//! so the poll-loop fan-out can extract it without coupling to NS
//! types, and preserve the HTTP status in `CoreError::Sink::status` so
//! the DLQ can classify 400/422, 413 and other statuses explicitly.
//!
//! No client-side dedup here: `SinkRouter` (the caller) already filters
//! each batch down to readings strictly newer than that *source's own*
//! watermark before calling `push`. A sink-local pre-upload check via
//! `GET /api/v1/entries.json?count=1` (dropped 2026-08) used the wrong
//! high-water mark in multi-source deployments — that endpoint returns
//! the NS-instance-global newest entry across every patient/source
//! sharing this NS instance, so one source's advancing timestamp could
//! silently filter out another source's genuinely-new-to-NS readings
//! before they were ever POSTed. NS still dedupes server-side by
//! `date+type`, so a redundant re-POST (e.g. after a router watermark
//! reset on restart) is a harmless no-op there.

use async_trait::async_trait;
use gluco_hub_core::{CoreError, Reading, Sink};

use super::client::NightscoutClient;

pub struct NightscoutSink {
    client: NightscoutClient,
}

impl NightscoutSink {
    pub fn new(client: NightscoutClient) -> Self {
        Self { client }
    }
}

#[async_trait]
impl Sink for NightscoutSink {
    fn name(&self) -> &'static str {
        "nightscout"
    }

    async fn push(&self, readings: &[Reading]) -> Result<(), CoreError> {
        if readings.is_empty() {
            return Ok(());
        }
        self.client.post_entries(readings).await.map_err(|e| {
            let status = match &e {
                super::client::NsError::Status { status }
                | super::client::NsError::Retryable { status } => Some(*status),
                super::client::NsError::Unauthorized => Some(401),
                super::client::NsError::Forbidden => Some(403),
                _ => None,
            };
            CoreError::Sink {
                message: e.to_string(),
                status,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gluco_hub_core::Timestamp;
    use gluco_hub_core::{GlucoseMgDl, PatientId, SourceId, Trend};
    use secrecy::SecretString;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn reading_at(secs: i64, value: f64) -> Reading {
        Reading {
            patient_id: PatientId::new("p1").unwrap(),
            source_id: SourceId::new("llu").unwrap(),
            timestamp: Timestamp::from_unix_seconds(secs).unwrap(),
            glucose: GlucoseMgDl::new(value).unwrap(),
            trend: Trend::Flat,
        }
    }

    fn one_reading() -> Reading {
        reading_at(1_700_000_000, 120.0)
    }

    fn build_sink(server: &MockServer) -> NightscoutSink {
        let client =
            NightscoutClient::new(server.uri(), SecretString::from("test-secret")).expect("client");
        NightscoutSink::new(client)
    }

    #[tokio::test]
    async fn push_happy_path() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;
        build_sink(&server)
            .push(&[one_reading()])
            .await
            .expect("push");
    }

    #[tokio::test]
    async fn push_502_carries_ns004_in_message() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(502))
            .mount(&server)
            .await;
        let err = build_sink(&server)
            .push(&[one_reading()])
            .await
            .unwrap_err();
        let CoreError::Sink { message, status } = err else {
            panic!("expected CoreError::Sink");
        };
        assert_eq!(status, Some(502));
        assert!(message.starts_with("[NS004]"), "got: {message}");
    }

    #[tokio::test]
    async fn push_401_carries_ns002() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let err = build_sink(&server)
            .push(&[one_reading()])
            .await
            .unwrap_err();
        let CoreError::Sink { message, status } = err else {
            panic!("expected CoreError::Sink");
        };
        assert_eq!(status, Some(401));
        assert!(message.starts_with("[NS002]"), "got: {message}");
    }

    #[tokio::test]
    async fn push_403_carries_ns006() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let err = build_sink(&server)
            .push(&[one_reading()])
            .await
            .unwrap_err();
        let CoreError::Sink { message, status } = err else {
            panic!("expected CoreError::Sink");
        };
        assert_eq!(status, Some(403));
        assert!(message.starts_with("[NS006]"), "got: {message}");
    }

    #[tokio::test]
    async fn push_status_errors_preserve_http_status_and_ns003_code() {
        for expected in [400u16, 413, 422, 302, 404] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/api/v1/entries"))
                .respond_with(ResponseTemplate::new(expected))
                .mount(&server)
                .await;
            let err = build_sink(&server)
                .push(&[one_reading()])
                .await
                .unwrap_err();
            let CoreError::Sink { message, status } = err else {
                panic!("expected CoreError::Sink");
            };
            assert_eq!(status, Some(expected));
            assert!(message.starts_with("[NS003]"), "got: {message}");
        }
    }

    #[tokio::test]
    async fn three_403_auth_errors_then_201_drain_dlq_backlog() {
        use crate::dlq::DlqSink;
        use gluco_hub_core::Sink as _;
        use std::sync::Arc;
        let server = MockServer::start().await;
        // Seed the DLQ backlog with a retryable 503 (client retries twice,
        // so three POSTs consume this mock), then three consecutive 403s.
        // On unfixed main 403 maps to fatal NS003 and parks the backlog on
        // the third poll; fixed code maps it to retryable NS006.
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(3)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(403))
            .up_to_n_times(3)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        let dir = tempfile::TempDir::new().unwrap();
        let sink = Arc::new(build_sink(&server));
        let dlq = DlqSink::open(sink, dir.path(), 1000).unwrap();
        let batch = [
            reading_at(1_700_000_000, 100.0),
            reading_at(1_700_000_300, 110.0),
        ];

        // Cycle 1: retryable 503 queues the batch in the DLQ.
        assert!(dlq.push(&batch).await.is_err());
        assert_eq!(dlq.current_size().await, 2);
        // Cycles 2-4: three consecutive 403s keep the backlog queued.
        for attempt in 1..=3 {
            assert!(dlq.push(&[]).await.is_err(), "403 attempt {attempt}");
            assert_eq!(dlq.current_size().await, 2, "403 attempt {attempt}");
            assert!(
                !dir.path().join("dlq/nightscout.poison.jsonl").exists(),
                "403 attempt {attempt}"
            );
        }
        // Cycle 5: 201 drains everything.
        dlq.push(&[]).await.unwrap();
        assert_eq!(dlq.current_size().await, 0);
        assert!(!dir.path().join("dlq/nightscout.poison.jsonl").exists());
        let posts = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .filter(|r| r.method.as_str() == "POST")
            .collect::<Vec<_>>();
        assert_eq!(posts.len(), 7, "3x503 retries + 3x403 + 201");
        let last_body: serde_json::Value = serde_json::from_slice(&posts[6].body).unwrap();
        assert_eq!(last_body.as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn push_empty_batch_is_noop() {
        let server = MockServer::start().await;
        // No mocks needed; empty-batch path short-circuits before any
        // HTTP call.
        build_sink(&server).push(&[]).await.expect("noop");
    }

    #[tokio::test]
    async fn push_sends_every_reading_no_client_side_filtering() {
        // No pre-upload dedup here — SinkRouter already filtered the
        // batch by the time it reaches the sink; NS dedupes server-side.
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/api/v1/entries"))
            .respond_with(ResponseTemplate::new(201))
            .mount(&server)
            .await;

        build_sink(&server)
            .push(&[
                reading_at(1_700_000_000, 100.0),
                reading_at(1_700_000_500, 110.0),
            ])
            .await
            .expect("push");

        let req = server
            .received_requests()
            .await
            .expect("requests")
            .into_iter()
            .find(|r| r.method.as_str() == "POST")
            .expect("POST happened");
        let body: serde_json::Value = serde_json::from_slice(&req.body).expect("json");
        assert_eq!(body.as_array().unwrap().len(), 2, "no readings filtered");
    }
}
