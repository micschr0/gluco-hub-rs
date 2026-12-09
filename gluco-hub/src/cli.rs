// SPDX-License-Identifier: AGPL-3.0-or-later

//! Command-line grammar and subcommand dispatch.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use tracing::{error, info};

use crate::app;
use crate::config;

#[derive(Debug, Parser)]
#[command(
    name = "gluco-hub",
    about = "LibreLink Up → HTTP/Nightscout/MQTT bridge"
)]
struct Cli {
    /// Path to the configuration file. Defaults to `config.toml` in the CWD.
    #[arg(long, short = 'c', global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run the polling loop and HTTP API.
    Run,
    /// Validate the configuration and exit.
    CheckConfig,
    /// One-shot LLU connectivity probe: log in, list connections,
    /// fetch one graph, print a JSON summary to stdout. No HTTP server,
    /// no Nightscout push, no cache writes. Use BEFORE wiring the sink
    /// to confirm the operator's LLU credentials + region + version
    /// actually work against the live API.
    #[cfg(feature = "source-llu")]
    Dryrun,
    /// One-shot Nightscout connectivity probe: read-only
    /// `GET /api/v1/entries.json?count=1`. Confirms the api-secret hashes
    /// correctly and the NS host is reachable, WITHOUT writing any
    /// entry. Counterpart of `dryrun` for the sink side.
    #[cfg(feature = "sink-nightscout")]
    NsDryrun,
}

#[tokio::main(flavor = "multi_thread")]
pub(crate) async fn run() -> ExitCode {
    let cli = Cli::parse();
    match dispatch(cli).await {
        Ok(code) => code,
        Err(e) => {
            // `{:#}` walks the anyhow source chain so the inner
            // [CFGxxx]/[LLUxxx] code is visible in the JSON error field —
            // not just the outer `.context(...)` label.
            error!(error = format!("{e:#}"), "fatal");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(cli: Cli) -> Result<ExitCode> {
    let cfg = config::load(cli.config.as_deref()).context("failed to load configuration")?;

    match cli.command {
        Command::CheckConfig => {
            config::verify_features(&cfg).context("verify enabled features match config")?;
            config::verify_secrets(&cfg).context("verify configured secrets")?;
            info!(
                http_addr = %cfg.http.bind,
                llu_configured = cfg.source.llu.is_some(),
                "configuration ok"
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Run => {
            app::serve(cfg).await?;
            Ok(ExitCode::SUCCESS)
        }
        #[cfg(feature = "source-llu")]
        Command::Dryrun => Ok(crate::probe::llu_dryrun(&cfg).await),
        #[cfg(feature = "sink-nightscout")]
        Command::NsDryrun => Ok(crate::probe::ns_dryrun(&cfg).await),
    }
}
