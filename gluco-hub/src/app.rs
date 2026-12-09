// SPDX-License-Identifier: AGPL-3.0-or-later

//! Long-running serve path: wiring, poll-task spawn, HTTP server, shutdown.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;

use anyhow::{Context, Result};
use gluco_hub_core::ReadingCache;
use tracing::{info, warn};

use crate::api;
use crate::config;
use crate::metrics;
use crate::poll_status;
use crate::wiring;

pub(crate) async fn serve(cfg: config::Config) -> Result<()> {
    // Fail fast if a TOML block references a Sink/Source whose Cargo
    // feature is not compiled in — otherwise the operator gets silent
    // data loss instead of a clear startup error.
    config::verify_features(&cfg).context("verify enabled features match config")?;
    // Fail fast if any referenced secret env var is missing — better to
    // crash on startup than to start serving 401s after the bearer token
    // ended up empty.
    config::verify_secrets(&cfg).context("verify configured secrets")?;
    info!(
        "LLU schema fingerprint: ValueInMgPerDl, ValueInMmolPerL, TrendArrow, Timestamp, PatientId"
    );

    // state.dir hosts both the DLQ tree and the liveness heartbeat file.
    // The DLQ creates its own subdir lazily, but the heartbeat writer
    // needs the parent to exist regardless. Create unconditionally so
    // both code paths behave the same.
    std::fs::create_dir_all(&cfg.state.dir)
        .with_context(|| format!("create state dir {}", cfg.state.dir.display()))?;

    let metrics_handle = metrics::init_recorder().context("init metrics recorder")?;
    let cache = ReadingCache::new();
    let bearer_token = cfg.http.bearer_token.clone();
    if !cfg.http.enabled && bearer_token.is_some() {
        warn!(
            "http.enabled = false; configured bearer_token is ignored — \
             remove it from config to silence this warning"
        );
    }
    info!(
        http_enabled = cfg.http.enabled,
        auth_enabled = bearer_token.is_some(),
        "http config",
    );
    let (poll_status_tx, poll_status_rx) = tokio::sync::watch::channel(poll_status::PollStatus {
        poll_interval_secs: cfg.poller.interval_secs,
        ..Default::default()
    });
    let poll_status_tx = std::sync::Arc::new(poll_status_tx);
    // Broadcast channel for the Clock View SSE stream. Held in AppState so it
    // stays open with zero subscribers; the poll loop publishes a
    // `ClockReadingEvent` after each successful reading. A small buffer is
    // enough — slow SSE clients resync on the next reading rather than
    // replaying history.
    let (clock_tx, _clock_rx) = tokio::sync::broadcast::channel(16);
    let clock_tx = std::sync::Arc::new(clock_tx);
    // Bounded readings history backing the Clock View sparkline
    // (`GET /clock/history`). Shared with the poll loop, which pushes one point
    // per successful reading.
    let clock_history = api::new_history();
    // Shared state for the status endpoint: real values from running sinks.
    // Created here so they can be passed both to AppState (for reads) and to
    // the sink builder (for writes), without a circular dependency.
    let mqtt_connected: Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
    let dlq_depth: Arc<AtomicU64> = Arc::new(AtomicU64::new(0));
    let sources = wiring::build_default_source(&cfg)?;
    let mut source_names: Vec<String> = sources.iter().map(|(n, _)| n.clone()).collect();
    source_names.sort_unstable();
    let sinks = wiring::build_sinks(
        &cfg,
        &source_names,
        Arc::clone(&mqtt_connected),
        Arc::clone(&dlq_depth),
    )
    .await?;
    // Only advertise MQTT/DLQ state when those features are actually enabled.
    let mqtt_connected_state = cfg.sink.mqtt.is_some().then(|| Arc::clone(&mqtt_connected));
    let dlq_depth_state = cfg.dlq.enabled.then(|| Arc::clone(&dlq_depth));
    let (begin_shutdown, shutdown) = tokio::sync::watch::channel(false);
    let state = api::AppState {
        shutdown: Some(shutdown),
        cache: cache.clone(),
        metrics_handle,
        bearer_token,
        poll_status_tx: poll_status_tx.clone(),
        poll_status_rx,
        clock_tx: clock_tx.clone(),
        clock_history: clock_history.clone(),
        mqtt_connected: mqtt_connected_state,
        dlq_depth: dlq_depth_state,
    };
    info!(sink_count = sinks.len(), "sinks configured");
    if sinks.is_empty() && !cfg.http.enabled {
        warn!(
            "no sink AND http.enabled = false — readings will populate the \
             in-memory cache only and be unreachable; this is rarely intended"
        );
    } else if sinks.is_empty() {
        warn!(
            "no sink configured; readings will populate the in-memory cache and \
             HTTP API only — nothing is pushed downstream"
        );
    }
    if !sources.is_empty() {
        let interval = Duration::from_secs(cfg.poller.interval_secs);
        let primary = source_names.first();
        let sinks_for_poller = sinks.clone();
        let heartbeat_base = cfg.state.dir.clone();

        let poll_status_tx_for_poller = poll_status_tx.clone();
        let clock_sink_for_poller = api::ClockSink {
            tx: clock_tx.clone(),
            history: clock_history.clone(),
        };

        for (name, source) in sources {
            let cache = (Some(&name) == primary).then(|| cache.clone());
            let sinks = sinks_for_poller.clone();
            let heartbeat_path = Some(heartbeat_base.join(format!(".alive.{name}")));
            let ps_tx = poll_status_tx_for_poller.clone();
            let cs = clock_sink_for_poller.clone();
            tokio::spawn(async move {
                crate::poller::poll_loop_single(
                    name,
                    source,
                    cache,
                    sinks,
                    interval,
                    heartbeat_path,
                    ps_tx,
                    cs,
                )
                .await;
            });
        }
    } else if cfg.http.enabled {
        warn!("no source configured; HTTP API will serve 503 until one is enabled");
    } else {
        warn!("no source configured AND http.enabled = false — process will idle");
    }

    if !cfg.http.enabled {
        info!(
            state_dir = %cfg.state.dir.display(),
            "http server disabled; liveness via heartbeat file. \
             Waiting for shutdown signal."
        );
        shutdown_signal().await;
        return Ok(());
    }

    let router = api::router(state);
    let listener = tokio::net::TcpListener::bind(cfg.http.bind)
        .await
        .with_context(|| format!("bind {}", cfg.http.bind))?;

    info!(addr = %cfg.http.bind, "http server listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            let _ = begin_shutdown.send(true);
        })
        .await
        .context("http server")?;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("shutdown signal received");
}
