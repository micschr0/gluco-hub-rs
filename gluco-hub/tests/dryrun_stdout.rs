// SPDX-License-Identifier: AGPL-3.0-or-later

#![cfg(feature = "sink-nightscout")]

use std::process::Command;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// `ns-dryrun` must leave stdout as pure JSON while tracing logs go to
/// stderr, in both plain-text and JSON log modes.
#[tokio::test]
async fn ns_dryrun_stdout_is_pure_json_with_logs_on_stderr() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/v1/entries.json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "date": 1_700_000_000_000_i64 }
        ])))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "[http]\nbind = \"127.0.0.1:0\"\n\n\
             [sink.nightscout]\nbase_url = \"{}\"\napi_secret = \"test-secret\"\n",
            server.uri()
        ),
    )
    .expect("write config");

    for pretty in [true, false] {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_gluco-hub"));
        cmd.arg("--config").arg(&config_path).arg("ns-dryrun");
        cmd.env("RUST_LOG", "gluco_hub=info");
        if pretty {
            cmd.env("GLUCO_HUB_LOG_PRETTY", "1");
        } else {
            cmd.env_remove("GLUCO_HUB_LOG_PRETTY");
        }
        let output = cmd.output().expect("run gluco-hub");
        assert!(
            output.status.success(),
            "pretty={pretty} stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
        let parsed: serde_json::Value = serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("stdout not JSON: {e}: {stdout:?}"));
        assert_eq!(parsed["last_entry_date_ms"], 1_700_000_000_000_i64);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("ns dryrun: probing"),
            "pretty={pretty} missing tracing log on stderr: {stderr:?}"
        );
    }
}
