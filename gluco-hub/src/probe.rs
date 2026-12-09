// SPDX-License-Identifier: AGPL-3.0-or-later

//! One-shot operator probes (`dryrun`, `ns-dryrun`) and the exit-code
//! contract they pin for `scripts/llu-dryrun.sh` / `scripts/ns-dryrun.sh`.

#[cfg(any(feature = "source-llu", feature = "sink-nightscout"))]
use anyhow::{Context, Result};
#[cfg(any(feature = "source-llu", feature = "sink-nightscout"))]
use tracing::{error, info};

/// First-match prefix-to-exit-code lookup. The string match survives
/// `anyhow::Context` wrapping so the exit-code contract is stable
/// across refactors that change error chain formatting.
#[cfg(any(feature = "source-llu", feature = "sink-nightscout", test))]
fn classify_by_prefix(err_text: &str, table: &[(&str, u8)]) -> std::process::ExitCode {
    for (prefix, code) in table {
        if err_text.contains(prefix) {
            return std::process::ExitCode::from(*code);
        }
    }
    std::process::ExitCode::FAILURE
}

/// `scripts/llu-dryrun.sh` exit-code contract. Order matters: the
/// first matching prefix wins.
#[cfg(any(feature = "source-llu", test))]
const DRYRUN_EXIT_TABLE: &[(&str, u8)] = &[
    ("[LLU003]", 3), // invalid credentials
    ("[LLU002]", 4), // status / version mismatch
    ("[LLU004]", 4), // protocol
    ("[LLU006]", 4), // unknown region
    ("[LLU007]", 4), // bad timestamp
    ("[LLU001]", 5), // transport
    ("[LLU005]", 5), // redirect loop
    ("[LLU010]", 5), // rate limited
    ("[CFG", 2),     // config / env (any CFG0xx)
];

/// `scripts/ns-dryrun.sh` exit-code contract.
#[cfg(any(feature = "sink-nightscout", test))]
const NSDRYRUN_EXIT_TABLE: &[(&str, u8)] = &[
    ("[NS005]", 2), // invalid base URL → config bucket
    ("[CFG", 2),    // config / env
    ("[NS001]", 3), // transport
    ("[NS002]", 4), // 401 / 403 auth
    ("[NS003]", 5), // unexpected status
    ("[NS004]", 5), // retryable
];

#[cfg(feature = "source-llu")]
pub(crate) async fn llu_dryrun(cfg: &crate::config::Config) -> std::process::ExitCode {
    match dryrun(cfg).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let txt = format!("{e:#}");
            let exit_code = classify_by_prefix(&txt, DRYRUN_EXIT_TABLE);
            error!(?exit_code, "llu dryrun failed");
            exit_code
        }
    }
}

#[cfg(feature = "sink-nightscout")]
pub(crate) async fn ns_dryrun(cfg: &crate::config::Config) -> std::process::ExitCode {
    match nsdryrun(cfg).await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            let txt = format!("{e:#}");
            let exit_code = classify_by_prefix(&txt, NSDRYRUN_EXIT_TABLE);
            error!(?exit_code, "ns dryrun failed");
            exit_code
        }
    }
}

/// One-shot LLU probe. Logs in, lists connections, fetches one graph,
/// prints a single-line JSON summary to stdout. Errors propagate with
/// their `[LLU0xx]` / `[CFG0xx]` prefix so `classify_by_prefix` can
/// map them to operator-facing exit codes.
#[cfg(feature = "source-llu")]
async fn dryrun(cfg: &crate::config::Config) -> Result<()> {
    use gluco_hub_core::PatientId;

    let llu = cfg.source.llu.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "[CFG005] dryrun requires [source.llu] config or \
            GLUCO_HUB__SOURCE__LLU__* env overrides"
        )
    })?;
    let crate::wiring::PreparedLlu {
        client,
        creds,
        version: resolved_version,
    } = crate::wiring::prepared_llu(llu)?;
    let region = creds.region;

    info!(region = ?region, llu_version = %resolved_version, "llu dryrun: logging in");
    let tokens = client.login(&creds).await?;
    info!("llu dryrun: login ok");

    let connections = client.connections(&tokens, region).await?;
    if connections.is_empty() {
        anyhow::bail!("[LLU009] no connections returned for this account");
    }

    let selected = match llu.patient_id.as_deref() {
        Some(pid) => connections
            .iter()
            .find(|c| c.patient_id == pid)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "[LLU009] configured patient_id {pid} not present in connections list"
                )
            })?,
        None => &connections[0],
    };
    let pid = PatientId::new(selected.patient_id.clone()).context("invalid patient_id from LLU")?;
    let graph = client.graph(&tokens, region, &pid).await?;

    let source_tz = crate::wiring::resolve_source_tz(llu)?;
    let latest =
        crate::sources::llu::mapping::newest_measurement(&graph.data.graph_data, &source_tz).map(
            |(t, m)| {
                serde_json::json!({
                    "mgdl": m.value_in_mg_per_dl,
                    "trend_arrow": m.trend_arrow,
                    "timestamp_iso": t.to_rfc3339(),
                })
            },
        );

    let summary = serde_json::json!({
        "llu_version": resolved_version,
        "region": format!("{region:?}"),
        "patients": connections
            .iter()
            .map(|c| c.patient_id.as_str())
            .collect::<Vec<_>>(),
        "selected_patient_id": selected.patient_id,
        "graph_count": graph.data.graph_data.len(),
        "latest": latest,
    });
    // println! is intentional here: dryrun output is machine-readable JSON
    // on stdout (scripts/llu-dryrun.sh captures it). Using tracing would
    // mix structured log lines into the JSON stream.
    println!("{}", serde_json::to_string(&summary).expect("json"));
    Ok(())
}

/// One-shot NS read-only probe. Runs `GET /api/v1/entries.json?count=1`
/// against the configured NS instance, prints a JSON summary on
/// stdout. Never writes — by design.
#[cfg(feature = "sink-nightscout")]
async fn nsdryrun(cfg: &crate::config::Config) -> Result<()> {
    use crate::sinks::nightscout::NightscoutClient;

    let ns = cfg.sink.nightscout.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "[CFG005] ns-dryrun requires [sink.nightscout] config or \
            GLUCO_HUB__SINK__NIGHTSCOUT__* env overrides"
        )
    })?;
    let client = NightscoutClient::new(ns.base_url.clone(), ns.api_secret.clone())
        .context("build nightscout client")?;

    info!(base_url = %ns.base_url, "ns dryrun: probing /api/v1/entries.json");
    let last_ms = client.fetch_last_entry_date().await?;
    let now_ms = gluco_hub_core::Timestamp::now().unix_millis();
    let age_secs = last_ms.map(|d| (now_ms - d) / 1_000);

    let summary = serde_json::json!({
        "base_url": ns.base_url,
        "last_entry_date_ms": last_ms,
        "last_entry_age_secs": age_secs,
    });
    // println! is intentional here: ns-dryrun output is machine-readable JSON
    // on stdout (scripts/ns-dryrun.sh captures it). Using tracing would
    // mix structured log lines into the JSON stream.
    println!("{}", serde_json::to_string(&summary).expect("json"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitCode;

    /// `scripts/llu-dryrun.sh` documents these exit codes — keep them
    /// pinned by test so a future refactor doesn't silently shift the
    /// operator-visible contract.
    #[test]
    fn dryrun_exit_classification() {
        // The classification operates on `format!("{e:#}")` style
        // anyhow chains, so embed the prefix in any larger message.
        let mk = |s: &str| classify_by_prefix(&format!("oops: {s} extra"), DRYRUN_EXIT_TABLE);
        // anyhow's ExitCode does not impl PartialEq; stringify for compare.
        let to_n = |c: ExitCode| format!("{c:?}");

        assert_eq!(to_n(mk("[LLU003]")), to_n(ExitCode::from(3)));
        assert_eq!(to_n(mk("[LLU002]")), to_n(ExitCode::from(4)));
        assert_eq!(to_n(mk("[LLU004]")), to_n(ExitCode::from(4)));
        assert_eq!(to_n(mk("[LLU001]")), to_n(ExitCode::from(5)));
        assert_eq!(to_n(mk("[CFG003]")), to_n(ExitCode::from(2)));
        assert_eq!(to_n(mk("[CFG004]")), to_n(ExitCode::from(2)));
        // Unknown / unclassified → generic failure.
        assert_eq!(to_n(mk("totally unrelated panic")), to_n(ExitCode::FAILURE));
    }

    /// `scripts/ns-dryrun.sh` exit-code contract. Pinned mirror of
    /// `dryrun_exit_classification` for the sink side.
    #[test]
    fn ns_dryrun_exit_classification() {
        let mk = |s: &str| classify_by_prefix(&format!("oops: {s} extra"), NSDRYRUN_EXIT_TABLE);
        let to_n = |c: ExitCode| format!("{c:?}");

        assert_eq!(to_n(mk("[CFG003]")), to_n(ExitCode::from(2)));
        assert_eq!(to_n(mk("[NS005]")), to_n(ExitCode::from(2)));
        assert_eq!(to_n(mk("[NS001]")), to_n(ExitCode::from(3)));
        assert_eq!(to_n(mk("[NS002]")), to_n(ExitCode::from(4)));
        assert_eq!(to_n(mk("[NS003]")), to_n(ExitCode::from(5)));
        assert_eq!(to_n(mk("[NS004]")), to_n(ExitCode::from(5)));
        assert_eq!(to_n(mk("totally unrelated panic")), to_n(ExitCode::FAILURE));
    }
}
