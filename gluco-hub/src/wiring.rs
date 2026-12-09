// SPDX-License-Identifier: AGPL-3.0-or-later

//! Config → running wiring: source selection, LLU credentials, sink stack.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;

use anyhow::{Context, Result};
use gluco_hub_core::{Sink, Source};
use tracing::{info, warn};

use crate::config;
use crate::dlq;
use crate::poller::sink_push_timeout;
use crate::sink_router;

/// Build sources to drive the poller. Priority order:
/// 1. `source-llu` feature + `[source]` blocks configured.
/// 2. `mock-source` feature → MockSource fixture.
/// 3. Otherwise, empty vec (HTTP API stays up; data endpoints serve 503).
///
/// Returns a list of `(name, source)` pairs. Legacy `[source.llu]` is named
/// `"default"`; multi-source `[source.sources]` entries use their map key.
pub(crate) fn build_default_source(cfg: &config::Config) -> Result<Vec<(String, Arc<dyn Source>)>> {
    // `cfg` is only read inside the feature-gated branches below; mark it
    // used so the no-default-features build doesn't warn.
    let _ = cfg;
    #[cfg_attr(
        not(any(feature = "source-llu", feature = "mock-source")),
        allow(unused_mut)
    )]
    let mut sources: Vec<(String, Arc<dyn Source>)> = Vec::new();

    #[cfg(feature = "source-llu")]
    if let Some(llu) = cfg.source.llu.as_ref() {
        if !cfg.source.sources.is_empty() {
            warn!(
                "both [source.llu] and [source.sources] are configured; \
                 [source.llu] wins and every [source.sources.*] entry is ignored"
            );
        }
        sources.push((
            "default".to_string(),
            build_llu_source("default", llu).context("build LLU source")?,
        ));
    }

    #[cfg(feature = "source-llu")]
    if sources.is_empty() {
        for (name, llu) in &cfg.source.sources {
            sources.push((
                name.clone(),
                build_llu_source(name, llu).context(format!("build LLU source '{name}'"))?,
            ));
        }
    }

    #[cfg(feature = "mock-source")]
    if sources.is_empty() {
        let mock =
            gluco_hub_core::MockSource::default_fixture().context("build MockSource fixture")?;
        sources.push(("default".to_string(), Arc::new(mock)));
    }

    Ok(sources)
}

/// Resolve `[source.llu]` into a wired `LluAuthClient` + `LluCredentials`
/// plus the version string actually sent in the `version` header. Shared
/// between the long-running `serve` path and the one-shot `dryrun` probe
/// so they cannot disagree on header values or env-var resolution.
#[cfg(feature = "source-llu")]
pub(crate) struct PreparedLlu {
    pub(crate) client: crate::sources::llu::auth::LluAuthClient,
    pub(crate) creds: crate::sources::llu::auth::LluCredentials,
    pub(crate) version: String,
}

#[cfg(feature = "source-llu")]
pub(crate) fn prepared_llu(llu: &config::LluSourceConfig) -> Result<PreparedLlu> {
    use crate::sources::llu::Region;
    use crate::sources::llu::auth::{LluAuthClient, LluCredentials};
    use crate::sources::llu::headers::DEFAULT_LLU_VERSION;
    use secrecy::SecretString;

    let region = Region::parse(&llu.region).context("parse LLU region")?;
    let password: SecretString = match (llu.password.as_ref(), llu.password_file.as_deref()) {
        (Some(secret), None) => secret.clone(),
        (None, Some(path)) => SecretString::from(
            config::resolve_secret_file(path).map_err(|e| anyhow::anyhow!("{e}"))?,
        ),
        _ => anyhow::bail!("[CFG002] exactly one of password or password_file must be set"),
    };
    let resolved_version = llu
        .version
        .as_deref()
        .unwrap_or(DEFAULT_LLU_VERSION)
        .to_string();
    let client = LluAuthClient::new()
        .context("build LLU HTTP client")?
        .with_version(&resolved_version);
    let creds = LluCredentials {
        email: llu.email.clone(),
        password,
        region,
    };
    Ok(PreparedLlu {
        client,
        creds,
        version: resolved_version,
    })
}

#[cfg(feature = "source-llu")]
pub(crate) fn resolve_source_tz(llu: &config::LluSourceConfig) -> Result<jiff::tz::TimeZone> {
    jiff::tz::TimeZone::get(llu.timezone.as_deref().unwrap_or("UTC")).with_context(|| {
        format!(
            "invalid IANA timezone in [source.llu] timezone: {:?}",
            llu.timezone
        )
    })
}

/// Build an `LluSource` and immediately erase it behind `Arc<dyn Source>`
/// for the poller's `Vec<(String, Arc<dyn Source>)>`.
#[cfg(feature = "source-llu")]
fn build_llu_source(name: &str, llu: &config::LluSourceConfig) -> Result<Arc<dyn Source>> {
    use crate::sources::llu::source::{ConnectionSelection, LluSource};
    use gluco_hub_core::{PatientId, SourceId};

    let PreparedLlu {
        client,
        creds,
        version: resolved_version,
    } = prepared_llu(llu)?;
    let selection = match llu.patient_id.as_deref() {
        Some(id) => ConnectionSelection::ByPatientId(
            PatientId::new(id).context("invalid patient_id in [source.llu]")?,
        ),
        None => ConnectionSelection::First,
    };
    // Validator already accepted this string as a real IANA zone; the call
    // below is a defensive double-check rather than a real fallible step.
    // Default `UTC` keeps behaviour stable for deployments that never set it.
    let source_tz = resolve_source_tz(llu)?;
    let id = SourceId::new(name).context("build SourceId")?;
    info!(
        source = %name,
        region = ?creds.region,
        llu_version = %resolved_version,
        source_tz = llu.timezone.as_deref().unwrap_or("UTC"),
        "llu source configured"
    );
    Ok(Arc::new(LluSource::new(
        id, client, creds, selection, source_tz,
    )))
}

/// Build the configured sinks, each layered as
/// `SinkRouter (watermark)` → `DlqSink (persistence)` → real sink.
/// Order is config-driven; future sinks (webhook, …) slot in as
/// additional entries.
///
/// When `per_source` is true on the MQTT sink, each source name gets
/// its own MQTT sink with a unique client_id and topic_prefix.
///
/// `mqtt_connected` and `dlq_depth` are shared atomics updated by the running
/// sinks so `GET /api/v1/status` can reflect real runtime values.
pub(crate) async fn build_sinks(
    cfg: &config::Config,
    source_names: &[String],
    mqtt_connected: Arc<AtomicBool>,
    dlq_depth: Arc<AtomicU64>,
) -> Result<Vec<Arc<sink_router::SinkRouter>>> {
    let _ = cfg;
    let _ = source_names;
    // Used only when feature-gated sink branches are compiled in.
    let _ = &mqtt_connected;
    let _ = &dlq_depth;
    #[cfg_attr(
        not(any(feature = "sink-nightscout", feature = "sink-mqtt")),
        allow(unused_mut)
    )]
    // ponytail: one optional source per destination; no routing framework.
    let mut sink_list: Vec<(Arc<dyn Sink>, Option<gluco_hub_core::SourceId>)> = Vec::new();

    #[cfg(feature = "sink-nightscout")]
    if let Some(ns) = cfg.sink.nightscout.as_ref() {
        sink_list.push((
            build_nightscout_sink(ns).context("build Nightscout sink")?,
            None,
        ));
    }

    #[cfg(feature = "sink-mqtt")]
    if let Some(mqtt) = cfg.sink.mqtt.as_ref() {
        // Per-source MQTT when enabled; one shared sink otherwise.
        // Only the first MQTT sink updates `mqtt_connected` — per-source
        // sinks share the same broker, so any ConnAck is representative.
        if mqtt.per_source && !source_names.is_empty() {
            let mut first = true;
            for name in source_names {
                let connected_flag = if first {
                    first = false;
                    Some(Arc::clone(&mqtt_connected))
                } else {
                    None
                };
                let sink = build_mqtt_sink(mqtt, Some(name), connected_flag)
                    .await
                    .context(format!("build MQTT sink for '{name}'"))?;
                let source = gluco_hub_core::SourceId::new(name.as_str())
                    .context("build MQTT destination SourceId")?;
                sink_list.push((sink, Some(source)));
            }
        } else {
            let sink = build_mqtt_sink(mqtt, None, Some(Arc::clone(&mqtt_connected)))
                .await
                .context("build MQTT sink")?;
            sink_list.push((sink, None));
        }
    }

    let routed: Vec<Arc<sink_router::SinkRouter>> = if cfg.dlq.enabled {
        info!(
            state_dir = %cfg.state.dir.display(),
            max_entries = cfg.dlq.max_entries,
            sink_cnt = sink_list.len(),
            "dlq: enabled — wrapping sinks with persistent DLQ",
        );
        if sink_list
            .iter()
            .any(|(sink, source)| sink.name() == "mqtt" && source.is_some())
            && cfg.state.dir.join("dlq/mqtt.jsonl").exists()
        {
            warn!("dlq: legacy MQTT queue left untouched because its destination is unknown");
        }
        sink_list
            .into_iter()
            .map(|(inner, source)| {
                let dlq = dlq::DlqSink::open_with_shared_depth(
                    inner,
                    &cfg.state.dir,
                    cfg.dlq.max_entries,
                    Some(Arc::clone(&dlq_depth)),
                    source.as_ref(),
                )
                .with_context(|| format!("open DLQ at {}", cfg.state.dir.display()))?
                .with_delivery_timeout(sink_push_timeout(Duration::from_secs(
                    cfg.poller.interval_secs,
                )));
                Ok::<Arc<sink_router::SinkRouter>, anyhow::Error>(Arc::new(
                    sink_router::SinkRouter::new(Arc::new(dlq))
                        .with_source(source)
                        .with_persisted_timeouts(),
                ))
            })
            .collect::<Result<_>>()?
    } else {
        info!("dlq: disabled — sink failures will not be persisted");
        sink_list
            .into_iter()
            .map(|(s, source)| Arc::new(sink_router::SinkRouter::new(s).with_source(source)))
            .collect()
    };

    Ok(routed)
}

/// Build the MQTT sink and erase it behind `Arc<dyn Sink>`.
///
/// `connected_flag` is an optional `AtomicBool` that the MQTT poll loop
/// will set to `true` on ConnAck and `false` on connection error. Used by
/// `GET /api/v1/status` to report real connection state.
#[cfg(feature = "sink-mqtt")]
async fn build_mqtt_sink(
    cfg: &config::MqttSinkConfig,
    source_name: Option<&str>,
    connected_flag: Option<Arc<AtomicBool>>,
) -> Result<Arc<dyn Sink>> {
    use crate::sinks::mqtt::MqttSink;

    let password = cfg.password.clone();

    // Resolve Tailscale MagicDNS hostname to tailnet IP if configured.
    let broker_host = if let Some(ts_hostname) = cfg.tailscale_hostname.as_deref() {
        crate::sinks::mqtt::tailscale::resolve_tailscale_hostname(ts_hostname)
            .await
            .unwrap_or_else(|| cfg.broker_host.clone())
    } else {
        cfg.broker_host.clone()
    };

    // Start with a clone; apply per-source suffix if enabled.
    let mut resolved_cfg = cfg.clone();
    resolved_cfg.broker_host = broker_host;

    if cfg.per_source {
        if let Some(name) = source_name {
            let name_suffix = format!("_{name}");
            // Truncate client_id + suffix to fit within 23-char MQTT limit.
            let max_base = 23_usize.saturating_sub(name_suffix.len());
            let truncated_base = &cfg.client_id[..cfg.client_id.len().min(max_base)];
            resolved_cfg.client_id = format!("{truncated_base}{name_suffix}");

            resolved_cfg.topic_prefix = format!("{}/{}", cfg.topic_prefix, name);
        } else {
            warn!("per_source = true but no source name provided; using raw config");
        }
    }

    info!(
        broker = %resolved_cfg.broker_host,
        port = resolved_cfg.broker_port,
        client_id = %resolved_cfg.client_id,
        tls = resolved_cfg.tls,
        topic_prefix = %resolved_cfg.topic_prefix,
        "mqtt sink configured"
    );

    // Build with the potentially-resolved broker host.
    MqttSink::new(&resolved_cfg, password, connected_flag)
        .map(|s| Arc::new(s) as Arc<dyn Sink>)
        .map_err(|e| anyhow::anyhow!("{e}"))
}

#[cfg(feature = "sink-nightscout")]
fn build_nightscout_sink(ns: &config::NightscoutSinkConfig) -> Result<Arc<dyn Sink>> {
    use crate::sinks::nightscout::{NightscoutClient, NightscoutSink};

    const DEFAULT_DEVICE: &str = "gluco-hub";
    const DEFAULT_APP: &str = "gluco-hub";

    let device = ns.device.as_deref().unwrap_or(DEFAULT_DEVICE);
    let app = ns.app.as_deref().unwrap_or(DEFAULT_APP);
    let client = NightscoutClient::new(ns.base_url.clone(), ns.api_secret.clone())
        .context("build Nightscout client")?
        .with_device(device)
        .with_app(app);
    info!(base_url = %ns.base_url, device, app, "nightscout sink configured");
    Ok(Arc::new(NightscoutSink::new(client)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a config TOML into `dir` and load it. `extra` is appended
    /// verbatim so each test adds only the block it cares about.
    fn cfg_with(dir: &std::path::Path, extra: &str) -> config::Config {
        let path = dir.join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[http]\nbind = \"127.0.0.1:9000\"\n\n\
                 [poller]\ninterval_secs = 60\n\n\
                 [state]\ndir = \"{}\"\n\n{extra}",
                dir.join("state").display()
            ),
        )
        .expect("write config");
        config::load(Some(&path)).expect("load config")
    }

    async fn routers_for(cfg: &config::Config) -> Vec<Arc<sink_router::SinkRouter>> {
        build_sinks(
            cfg,
            &["default".to_string()],
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        )
        .await
        .expect("build_sinks must succeed")
    }

    /// No `[sink.*]` block configured → no routers. The HTTP API still
    /// runs; `serve` only warns. Guards the caller contract that
    /// `build_sinks` returns the router list directly.
    #[tokio::test]
    async fn build_sinks_returns_empty_list_when_no_sink_configured() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = cfg_with(dir.path(), "[dlq]\nenabled = false\n");
        assert!(
            routers_for(&cfg).await.is_empty(),
            "unconfigured build must yield zero routers"
        );
    }

    /// One configured sink yields exactly one router whether or not the
    /// DLQ layer is inserted — enabling the DLQ wraps each sink, it must
    /// never duplicate or drop one.
    #[cfg(feature = "sink-nightscout")]
    #[tokio::test]
    async fn build_sinks_wraps_each_sink_once_with_and_without_dlq() {
        const NS: &str = "[sink.nightscout]\n\
                          base_url = \"https://ns.example.com\"\n\
                          api_secret = \"dummy-test-secret\"\n";

        let no_dlq = tempfile::tempdir().expect("tempdir");
        let cfg = cfg_with(no_dlq.path(), &format!("[dlq]\nenabled = false\n\n{NS}"));
        assert_eq!(routers_for(&cfg).await.len(), 1, "dlq off: one router");

        let with_dlq = tempfile::tempdir().expect("tempdir");
        let cfg = cfg_with(with_dlq.path(), &format!("[dlq]\nenabled = true\n\n{NS}"));
        assert_eq!(routers_for(&cfg).await.len(), 1, "dlq on: still one router");
        assert!(
            with_dlq.path().join("state").is_dir(),
            "enabling the DLQ must create the configured state dir"
        );
    }
}
