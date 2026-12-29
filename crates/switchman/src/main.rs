//! The switchman binary: configuration, observability, the listener and the
//! shutdown sequence.
//!
//! @joestump 12/28/2026 - Starts the span exporter with logging and
//!   flushes it before exit, so in-flight traces leave before the process does.

mod config;
mod observability;
mod server;
#[path = "tracing.rs"]
mod spans;
// The proxy handler (#23) drives this client; until it lands the module
// is exercised by its own tests against a real listener.
#[allow(dead_code)]
mod upstream;
// The proxy handler (#23) serves the registered routes and turns the
// adapters' effects into state machine events; until it lands the module
// is exercised by its own tests.
#[allow(dead_code)]
mod adapters;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::Parser;
use tokio::signal::unix::{SignalKind, signal};
use tracing::info;

#[derive(Parser)]
#[command(name = "switchman", version, about)]
struct Cli {
    /// Path to a TOML config file. Without it, configuration comes from
    /// environment variables and defaults alone.
    #[arg(short, long, env = config::CONFIG_PATH_ENV, value_name = "FILE")]
    config: Option<PathBuf>,
    /// Resolve the configuration, print it as TOML and exit.
    #[arg(long)]
    check_config: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Configuration errors go to stderr as plain text: logging is not up
    // yet, and the message is the thing a person needs at startup.
    let config = match config::load(cli.config.as_deref()) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("switchman: invalid configuration\n{err}");
            return ExitCode::FAILURE;
        }
    };
    if cli.check_config {
        match toml::to_string_pretty(&config) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("switchman: could not render config: {err}");
                return ExitCode::FAILURE;
            }
        }
        return ExitCode::SUCCESS;
    }

    let spans = match observability::init_logging(&config.log.level, &config.otel) {
        Ok(spans) => spans,
        Err(err) => {
            eprintln!("switchman: could not start logging: {err}");
            return ExitCode::FAILURE;
        }
    };
    let metrics = if config.metrics.enabled {
        match observability::init_metrics() {
            Ok(metrics) => Some(metrics),
            Err(err) => {
                tracing::error!(error = %err, "could not install the metrics recorder");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!(error = %err, "could not start the async runtime");
            return ExitCode::FAILURE;
        }
    };
    let served = runtime.block_on(serve(config, metrics));
    // Flush inside the runtime's own drop order: the exporter's worker needs
    // it alive, and in-flight spans must leave before the process exits.
    spans::shutdown(spans);
    match served {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "server stopped");
            ExitCode::FAILURE
        }
    }
}

/// Listens until SIGINT or SIGTERM, then drains in-flight requests.
async fn serve(
    config: config::Config,
    metrics: Option<metrics_exporter_prometheus::PrometheusHandle>,
) -> std::io::Result<()> {
    if let Some(handle) = &metrics {
        observability::spawn_upkeep(handle.clone());
    }
    let listener = tokio::net::TcpListener::bind(&config.listen).await?;
    info!(listen = %listener.local_addr()?.to_string(), "listening");
    axum::serve(
        listener,
        server::router(&config.metrics.path, metrics).into_make_service(),
    )
    .with_graceful_shutdown(async {
        match shutdown().await {
            Ok(signal) => info!(signal, "shutting down"),
            Err(err) => {
                tracing::error!(error = %err, "cannot listen for shutdown signals; exiting")
            }
        }
    })
    .await
}

/// Resolves with the name of the first shutdown signal to arrive, SIGINT or
/// SIGTERM. `docker stop` sends SIGTERM, so both have to be caught for a
/// container to drain instead of being killed after its grace period. Unix
/// only, like the image the binary ships in.
async fn shutdown() -> std::io::Result<&'static str> {
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(tokio::select! {
        _ = interrupt.recv() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    })
}
