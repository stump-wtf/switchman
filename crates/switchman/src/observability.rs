//! Logging and metrics: JSON logs on stdout, Prometheus on the main listener,
//! and the OTLP span layer beside the logs when tracing is on.
//!
//! @joestump-agent 12/28/2026 - `init_logging` now installs the OTLP/JSON span
//!   layer and returns the provider to flush at shutdown.

use std::time::{Duration, Instant};

use metrics::gauge;
use metrics_exporter_prometheus::{BuildError, PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::{EnvFilter, layer::SubscriberExt, util::SubscriberInitExt};

/// The `service.name` the span pipeline exports under.
use crate::spans::SERVICE_NAME;

/// How often the exporter's upkeep runs and the process gauges refresh.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(15);

/// Buckets for request latency, from one millisecond to two minutes, since a
/// proxied LLM response can stream for a long time.
const LATENCY_BUCKETS: &[f64] = &[
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0,
];

/// Installs JSON logging on stdout, with the OTLP span layer beside it when
/// `otel.enabled`. One object per line, with the event fields flattened into
/// it so `jq` reaches them directly. `RUST_LOG` overrides the configured level,
/// which is handy in a container where the config file is fixed. Every level
/// goes to stdout.
///
/// Returns the span provider to flush at shutdown, or `None` when tracing is
/// off or the exporter could not be built. A collector switchman cannot reach
/// is not a reason to refuse to start: the failure is logged and the router
/// serves without traces.
///
/// Governing: ADR-0007, SPEC-0004 REQ "OTLP Export to the Configured Endpoint".
pub fn init_logging(
    configured_level: &str,
    otel: &crate::config::Otel,
) -> Result<Option<SdkTracerProvider>, tracing_subscriber::util::TryInitError> {
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::try_new(configured_level).expect("validated at load"));
    let provider = match crate::spans::init(otel) {
        Ok(provider) => provider,
        Err(err) => {
            // Logging is not up yet, so this one line goes to stderr as plain
            // text: an operator needs to know traces are missing.
            eprintln!("switchman: {err}; serving without traces");
            None
        }
    };
    let spans = provider
        .as_ref()
        .map(|provider| tracing_opentelemetry::layer().with_tracer(provider.tracer(SERVICE_NAME)));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .json()
                .flatten_event(true)
                .with_line_number(true),
        )
        .with(spans)
        .try_init()?;
    Ok(provider)
}

/// Installs the global metrics recorder and returns the handle that renders
/// a scrape. Call it once, before anything uses the `metrics` macros, and only
/// when metrics are on: the recorder keeps every histogram sample until
/// `spawn_upkeep` or a scrape drains it. Without it the macros do nothing.
pub fn init_metrics() -> Result<PrometheusHandle, BuildError> {
    let handle = builder().install_recorder()?;
    gauge!("switchman.build_info", "version" => env!("CARGO_PKG_VERSION")).set(1.0);
    Ok(handle)
}

/// The recorder's settings, shared with the tests so they scrape what the
/// binary would.
pub fn builder() -> PrometheusBuilder {
    PrometheusBuilder::new()
        .set_buckets(LATENCY_BUCKETS)
        .expect("static buckets")
}

/// Refreshes the exporter and the process gauges until the runtime shuts
/// down. Upkeep folds recorded samples into their histograms; without it they
/// pile up in memory between scrapes.
pub fn spawn_upkeep(handle: PrometheusHandle) {
    let started = Instant::now();
    let process = metrics_process::Collector::default();
    process.describe();
    process.collect();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(UPKEEP_INTERVAL);
        loop {
            tick.tick().await;
            handle.run_upkeep();
            process.collect();
            gauge!("switchman.uptime_seconds").set(started.elapsed().as_secs_f64());
        }
    });
}
