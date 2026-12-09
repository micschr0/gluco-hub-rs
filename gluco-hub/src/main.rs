// SPDX-License-Identifier: AGPL-3.0-or-later

use std::process::ExitCode;

pub mod api;
pub mod app;
pub mod cli;
pub mod config;
pub mod dlq;
pub mod metrics;
pub mod poll_status;
pub mod poller;
pub mod probe;
pub mod sink_router;
pub mod sinks;
pub mod sources;
pub mod wiring;

#[cfg(all(test, feature = "integration-tests"))]
mod integration_tests;

#[cfg(all(test, feature = "source-llu", feature = "sink-nightscout"))]
mod e2e_tests;

#[cfg(all(test, feature = "sink-mqtt", feature = "sink-nightscout"))]
mod sink_routing_tests;

fn main() -> ExitCode {
    print_disclaimer_banner();
    init_tracing();

    cli::run()
}

/// Surface the not-for-medical-use posture once on every binary start,
/// on every subcommand. Printed to stderr BEFORE tracing initialisation
/// so it appears even when the operator pipes stdout JSON to a log
/// aggregator and uses stderr for human-readable startup output.
///
/// eprintln! is intentional: stderr keeps the disclaimer out of the
/// machine-readable stdout stream (dryrun JSON) and out of structured
/// tracing output (which goes to stdout in JSON mode).
fn print_disclaimer_banner() {
    eprintln!("===========================================================");
    eprintln!(
        "gluco-hub-rs v{} — NOT FOR MEDICAL USE",
        env!("CARGO_PKG_VERSION")
    );
    eprintln!("Unofficial research and self-hosting tool.");
    eprintln!("Not affiliated with Abbott; use may violate LibreLink Up ToS.");
    eprintln!("No warranty. Not for medical decisions, therapy, dosing, or diagnosis.");
    eprintln!("See SCOPE.md, DISCLAIMER.md, LICENSE.");
    eprintln!("Use at your own risk.");
    eprintln!("===========================================================");
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));

    let builder = tracing_subscriber::fmt().with_env_filter(filter);

    if std::env::var_os("GLUCO_HUB_LOG_PRETTY").is_some() {
        builder.init();
    } else {
        builder.json().init();
    }
}
