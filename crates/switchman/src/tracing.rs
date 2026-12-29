//! Trace export: OTLP in JSON over HTTP to `{otel.endpoint}/v1/traces`, and
//! nothing else. Lattice reads no other format, so there is no setting for it.
//! Export runs on the SDK's own worker thread, off the request path, and a
//! collector that is down costs a rate limited warning rather than a failed
//! request. Shutdown flushes what is in flight within a fixed bound, so an
//! unreachable collector cannot hold up `docker stop`.
//!
//! @joestump 12/28/2026 - Added with the OTLP/JSON exporter and its
//!   lifecycle. The spans themselves come later; this installs the pipeline.
//! @joestump-agent 12/28/2026 - The retry comment said the worker sends a
//!   failed batch again on its next tick. It does not: the batch is dropped.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry::KeyValue;
use opentelemetry_otlp::{Protocol, WithExportConfig, WithHttpConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider, SpanData,
};

/// The `service.name` every exported span carries, so Lattice can tell
/// switchman's traces from anything else sharing a collector.
pub const SERVICE_NAME: &str = "switchman";

/// How long one export attempt may take. The HTTP client enforces it, and
/// retries are off, so a batch never outlives it however the collector behaves.
const EXPORT_TIMEOUT: Duration = Duration::from_secs(2);

/// How often a batch leaves for the collector. Short enough that a trace is
/// visible soon after the request, long enough to send batches rather than
/// one POST per span.
const SCHEDULED_DELAY: Duration = Duration::from_millis(500);

/// The bound on flushing at shutdown. `docker stop` waits ten seconds by
/// default, so this leaves room for the listener to drain as well.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// The shortest gap between two warnings about an unreachable collector. A
/// collector that stays down fails every batch, and one line per batch would
/// bury the log the operator is reading.
const WARN_INTERVAL: Duration = Duration::from_secs(30);

/// Builds the OTLP/JSON span pipeline for `otel` and returns the provider to
/// hand to a `tracing-opentelemetry` layer, or `None` when `otel.enabled =
/// false`. Nothing is built when it is off: no provider, no worker thread, no
/// traffic to the endpoint. The caller installs the layer, which keeps this
/// free of global state and testable more than once per process.
///
/// Governing: ADR-0007, SPEC-0004 REQ "OTLP Export to the Configured Endpoint"
/// and REQ "Tracing Can Be Disabled Without Affecting Routing".
pub fn init(otel: &crate::config::Otel) -> Result<Option<SdkTracerProvider>, InitError> {
    // W3C trace context is the propagator on every path, even with tracing
    // off or an exporter that fails to build, so an inbound `traceparent`
    // still joins the caller's trace and an outbound one carries it on.
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    if !otel.enabled {
        return Ok(None);
    }
    let exporter = span_exporter(&otel.endpoint)?;
    Ok(Some(provider(exporter)))
}

/// Why the span pipeline could not be built. Only the exporter's own settings
/// can fail here; an unreachable collector is not a build error, since nothing
/// is contacted until the first batch.
#[derive(Debug)]
pub struct InitError(opentelemetry_otlp::ExporterBuildError);

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not build the otlp span exporter: {}", self.0)
    }
}

impl std::error::Error for InitError {}

impl From<opentelemetry_otlp::ExporterBuildError> for InitError {
    fn from(err: opentelemetry_otlp::ExporterBuildError) -> Self {
        Self(err)
    }
}

/// Flushes in-flight spans and stops the exporter's worker, within
/// `SHUTDOWN_TIMEOUT`. A collector that is down must not keep the process
/// alive, so the flush runs on its own thread and is abandoned at the bound.
///
/// Governing: ADR-0007, SPEC-0004 REQ "Concurrency Safety".
pub fn shutdown(provider: Option<SdkTracerProvider>) {
    let Some(provider) = provider else {
        return;
    };
    let (done, finished) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("switchman.trace_flush".to_string())
        .spawn(move || {
            let result = provider.shutdown_with_timeout(SHUTDOWN_TIMEOUT);
            // The receiver may have given up at the bound; that is the point.
            let _ = done.send(result);
        })
        .expect("a thread to flush spans");
    match finished.recv_timeout(SHUTDOWN_TIMEOUT) {
        Ok(Ok(())) => {}
        Ok(Err(err)) => tracing::warn!(error = %err, "could not flush spans at shutdown"),
        Err(_) => tracing::warn!(
            timeout_ms = SHUTDOWN_TIMEOUT.as_millis() as u64,
            "gave up flushing spans at shutdown; the collector may be unreachable"
        ),
    }
}

/// The OTLP/JSON exporter for `endpoint`. The signal path is appended here
/// rather than left to the crate, whose programmatic endpoint is used as
/// given, so the request really goes to `{endpoint}/v1/traces`.
fn span_exporter(
    endpoint: &str,
) -> Result<
    ReportingExporter<opentelemetry_otlp::SpanExporter>,
    opentelemetry_otlp::ExporterBuildError,
> {
    let url = format!("{}/v1/traces", endpoint.trim_end_matches('/'));
    let inner = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(url.clone())
        .with_protocol(Protocol::HttpJson)
        .with_timeout(EXPORT_TIMEOUT)
        // One attempt per batch: backoff inside a batch would eat the
        // shutdown budget. The SDK does not send a failed batch again, so
        // its spans are lost; the next tick sends the spans that came after.
        .with_retry_policy(opentelemetry_otlp::RetryPolicy::disabled())
        .build()?;
    Ok(ReportingExporter::new(inner, url))
}

/// The provider every exporter shares: the service name resource and a batch
/// processor on its own thread, so nothing on the request path waits for the
/// collector.
fn provider<E>(exporter: E) -> SdkTracerProvider
where
    E: opentelemetry_sdk::trace::SpanExporter + Send + 'static,
{
    let resource = Resource::builder()
        .with_attribute(KeyValue::new("service.name", SERVICE_NAME))
        .build();
    let batch = BatchConfigBuilder::default()
        .with_scheduled_delay(SCHEDULED_DELAY)
        .build();
    SdkTracerProvider::builder()
        .with_resource(resource)
        .with_span_processor(
            BatchSpanProcessor::builder(exporter)
                .with_batch_config(batch)
                .build(),
        )
        .build()
}

/// Wraps an exporter to log a failed batch as one structured warning, rate
/// limited, with the endpoint and batch size the operator needs. The error is
/// still returned, so the SDK's own accounting is unchanged.
///
/// Governing: ADR-0007, SPEC-0004 REQ "Error Handling Standards".
#[derive(Debug)]
struct ReportingExporter<E> {
    inner: E,
    endpoint: String,
    last_warning: Arc<Mutex<Option<Instant>>>,
}

impl<E> ReportingExporter<E> {
    fn new(inner: E, endpoint: String) -> Self {
        Self {
            inner,
            endpoint,
            last_warning: Arc::new(Mutex::new(None)),
        }
    }

    /// Whether a warning is due, and records the time if it is. Kept separate
    /// from the logging so the rate limit is tested without capturing output.
    fn warn_due(&self, now: Instant) -> bool {
        let mut last = self.last_warning.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            Some(at) if now.duration_since(at) < WARN_INTERVAL => false,
            _ => {
                *last = Some(now);
                true
            }
        }
    }
}

impl<E: opentelemetry_sdk::trace::SpanExporter> opentelemetry_sdk::trace::SpanExporter
    for ReportingExporter<E>
{
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        let size = batch.len();
        let result = self.inner.export(batch).await;
        if let Err(err) = &result
            && self.warn_due(Instant::now())
        {
            tracing::warn!(
                error = %err,
                endpoint = %self.endpoint,
                batch_size = size,
                "failed to export trace batch: otlp endpoint unreachable or rejecting"
            );
        }
        result
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }
}

/// The resource attribute a span exports under, read back from an exporter
/// the SDK has handed the resource to. Used by the tests.
#[cfg(test)]
fn service_name(resource: &Resource) -> Option<String> {
    resource
        .get(&opentelemetry::Key::new("service.name"))
        .map(|value| value.as_str().into_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::config::Otel;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SimpleSpanProcessor};
    use tracing_subscriber::layer::SubscriberExt as _;

    /// Serializes tests that touch the global text-map propagator.
    static GLOBAL: Mutex<()> = Mutex::new(());

    /// An exporter that keeps the resource the SDK gives it, since
    /// `InMemorySpanExporter` stores it without exposing it.
    #[derive(Debug, Clone)]
    struct RecordingExporter {
        spans: InMemorySpanExporter,
        resource: Arc<Mutex<Option<Resource>>>,
    }

    impl opentelemetry_sdk::trace::SpanExporter for RecordingExporter {
        async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
            self.spans.export(batch).await
        }

        fn set_resource(&mut self, resource: &Resource) {
            *self.resource.lock().unwrap_or_else(|e| e.into_inner()) = Some(resource.clone());
            self.spans.set_resource(resource);
        }
    }

    /// A provider that exports synchronously into memory, so a test can read
    /// the spans and the resource without waiting for a batch tick.
    fn recording_provider() -> (SdkTracerProvider, RecordingExporter) {
        let exporter = RecordingExporter {
            spans: InMemorySpanExporter::default(),
            resource: Arc::new(Mutex::new(None)),
        };
        let provider = SdkTracerProvider::builder()
            .with_resource(
                Resource::builder()
                    .with_attribute(KeyValue::new("service.name", SERVICE_NAME))
                    .build(),
            )
            .with_span_processor(SimpleSpanProcessor::new(exporter.clone()))
            .build();
        (provider, exporter)
    }

    #[test]
    fn exported_span_carries_the_service_name_resource() {
        let (provider, exporter) = recording_provider();
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
        });
        provider.force_flush().expect("flush");

        let spans = exporter.spans.get_finished_spans().expect("spans");
        assert_eq!(spans.len(), 1, "one span for one tracing span");
        assert_eq!(spans[0].name, "request");
        let resource = exporter
            .resource
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .expect("the SDK hands the resource to the exporter");
        assert_eq!(service_name(&resource).as_deref(), Some("switchman"));
        provider.shutdown().expect("shutdown");
    }

    #[test]
    fn disabled_installs_nothing() {
        let _guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let otel = Otel {
            enabled: false,
            // Nothing listens here, and nothing should try to reach it.
            endpoint: "http://127.0.0.1:1".to_string(),
        };
        let provider = init(&otel).expect("disabled builds");
        assert!(provider.is_none(), "no provider when tracing is disabled");
        // Nothing to flush, and shutdown must not block or panic.
        shutdown(provider);
    }

    /// With tracing off, the global propagator must still be W3C trace
    /// context: injecting a valid span context yields a `traceparent`.
    #[test]
    fn disabled_still_installs_the_w3c_propagator() {
        use opentelemetry::Context;
        use opentelemetry::propagation::Injector;
        use opentelemetry::trace::{
            SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState,
        };

        struct MapInjector(std::collections::HashMap<String, String>);
        impl Injector for MapInjector {
            fn set(&mut self, key: &str, value: String) {
                self.0.insert(key.to_string(), value);
            }
        }

        let _guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        let otel = Otel {
            enabled: false,
            endpoint: "http://127.0.0.1:1".to_string(),
        };
        assert!(init(&otel).expect("disabled builds").is_none());

        let span_context = SpanContext::new(
            TraceId::from_hex("4bf92f3577b34da6a3ce929d0e0e4736").expect("trace id"),
            SpanId::from_hex("00f067aa0ba902b7").expect("span id"),
            TraceFlags::SAMPLED,
            true,
            TraceState::default(),
        );
        let mut carrier = MapInjector(std::collections::HashMap::new());
        let context = Context::new().with_remote_span_context(span_context);
        opentelemetry::global::get_text_map_propagator(|propagator| {
            propagator.inject_context(&context, &mut carrier);
        });
        let traceparent = carrier
            .0
            .get("traceparent")
            .expect("the W3C propagator injects a traceparent even when tracing is off");
        assert!(
            traceparent.contains("4bf92f3577b34da6a3ce929d0e0e4736"),
            "{traceparent}"
        );
    }

    #[test]
    fn endpoint_gets_the_traces_path_once() {
        let exporter = span_exporter("http://127.0.0.1:4318").expect("exporter builds");
        assert_eq!(exporter.endpoint, "http://127.0.0.1:4318/v1/traces");
        let trailing = span_exporter("http://127.0.0.1:4318/").expect("exporter builds");
        assert_eq!(trailing.endpoint, "http://127.0.0.1:4318/v1/traces");
    }

    /// A local OTLP collector: one accepted POST, returned as its request
    /// line, headers and body. Reads exactly `Content-Length` bytes so the
    /// exporter sees a complete response and does not retry.
    fn collector() -> (String, std::sync::mpsc::Receiver<(String, String, String)>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let endpoint = format!("http://{}", listener.local_addr().expect("address"));
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept");
                let mut text = String::new();
                let mut buf = [0u8; 4096];
                let head_end = loop {
                    let read = stream.read(&mut buf).expect("read");
                    if read == 0 {
                        break None;
                    }
                    text.push_str(std::str::from_utf8(&buf[..read]).expect("utf-8"));
                    if let Some(at) = text.find("\r\n\r\n") {
                        break Some(at + 4);
                    }
                };
                let Some(head_end) = head_end else { continue };
                let head = text[..head_end].to_string();
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().ok())?
                    })
                    .unwrap_or(0);
                let mut body = text[head_end..].to_string();
                while body.len() < length {
                    let read = stream.read(&mut buf).expect("read body");
                    if read == 0 {
                        break;
                    }
                    body.push_str(std::str::from_utf8(&buf[..read]).expect("utf-8"));
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                );
                let _ = stream.flush();
                let request_line = head.lines().next().unwrap_or("").to_string();
                if sent.send((request_line, head, body)).is_err() {
                    break;
                }
            }
        });
        (endpoint, received)
    }

    #[test]
    fn exports_json_to_the_traces_path_with_the_service_name() {
        let (endpoint, received) = collector();
        let otel = Otel {
            enabled: true,
            endpoint: endpoint.clone(),
        };
        let provider = init(&otel).expect("builds").expect("enabled");
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
        });
        shutdown(Some(provider));

        let (request_line, head, body) = received
            .recv_timeout(Duration::from_secs(10))
            .expect("the collector receives one POST");
        assert_eq!(request_line, "POST /v1/traces HTTP/1.1");
        assert!(
            head.to_ascii_lowercase()
                .contains("content-type: application/json"),
            "{head}"
        );
        let json: serde_json::Value = serde_json::from_str(&body).expect("body is JSON");
        let resources = json["resourceSpans"]
            .as_array()
            .expect("resourceSpans array");
        assert!(!resources.is_empty(), "{body}");
        let attributes = resources[0]["resource"]["attributes"]
            .as_array()
            .expect("resource attributes");
        let name = attributes
            .iter()
            .find(|kv| kv["key"] == "service.name")
            .expect("service.name attribute");
        assert_eq!(name["value"]["stringValue"], "switchman", "{body}");
    }

    #[test]
    fn an_unreachable_collector_neither_fails_requests_nor_delays_shutdown() {
        // Port 1 on loopback: nothing listens, so every export is refused.
        let otel = Otel {
            enabled: true,
            endpoint: "http://127.0.0.1:1".to_string(),
        };
        let provider = init(&otel).expect("builds").expect("enabled");
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        let served = tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
            "routed"
        });
        assert_eq!(served, "routed", "a request completes with no collector");
        let started = Instant::now();
        shutdown(Some(provider));
        assert!(
            started.elapsed() <= SHUTDOWN_TIMEOUT + Duration::from_secs(1),
            "shutdown stayed within its bound: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn unreachable_collector_warns_at_a_limited_rate() {
        let exporter = span_exporter("http://127.0.0.1:1").expect("exporter builds");
        let start = Instant::now();
        assert!(exporter.warn_due(start), "the first failure warns");
        assert!(
            !exporter.warn_due(start + WARN_INTERVAL / 2),
            "a second batch inside the interval stays quiet"
        );
        assert!(
            exporter.warn_due(start + WARN_INTERVAL),
            "once the interval passes it warns again"
        );
    }
}
