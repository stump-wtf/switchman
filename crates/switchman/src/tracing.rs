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
//! @joestump 12/28/2026 - No log line carries the endpoint's userinfo any
//!   more: a collector URL may hold a password, so the failed-batch warning
//!   names scheme and host only and masks the credential in the error.
//! @joestump-agent 12/29/2026 - The credential is now everything before
//!   the last `@`, with or without a scheme. An endpoint written without a
//!   scheme, or with a raw `/` in its password, was printed with it.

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
    // off or an exporter that fails to build, so an outbound attempt always
    // carries a `traceparent`. Inbound context is not extracted yet: nothing
    // reads the client's `traceparent`, so each request starts a new trace
    // (whether to continue it is an open question in the decision-tracing
    // design doc).
    opentelemetry::global::set_text_map_propagator(TraceContextPropagator::new());
    if !otel.enabled {
        return Ok(None);
    }
    let exporter =
        span_exporter(&otel.endpoint).map_err(|err| InitError::new(err, &otel.endpoint))?;
    Ok(Some(provider(exporter)))
}

/// Why the span pipeline could not be built. Only the exporter's own settings
/// can fail here; an unreachable collector is not a build error, since nothing
/// is contacted until the first batch. The error is printed at startup, so it
/// keeps the endpoint's credential out of its message.
#[derive(Debug)]
pub struct InitError {
    source: opentelemetry_otlp::ExporterBuildError,
    credential: Option<String>,
}

impl std::fmt::Display for InitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "could not build the otlp span exporter: {}",
            without_credential(&self.source.to_string(), self.credential.as_deref())
        )
    }
}

impl std::error::Error for InitError {}

impl InitError {
    fn new(source: opentelemetry_otlp::ExporterBuildError, endpoint: &str) -> Self {
        Self {
            source,
            credential: credential(endpoint).map(str::to_owned),
        }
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

/// `{endpoint}/v1/traces`: the signal path is appended here rather than left
/// to the crate, whose programmatic endpoint is used as given.
fn traces_url(endpoint: &str) -> String {
    format!("{}/v1/traces", endpoint.trim_end_matches('/'))
}

/// The OTLP/JSON exporter for `endpoint`.
fn span_exporter(
    endpoint: &str,
) -> Result<
    ReportingExporter<opentelemetry_otlp::SpanExporter>,
    opentelemetry_otlp::ExporterBuildError,
> {
    let url = traces_url(endpoint);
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
    Ok(ReportingExporter::with_url(inner, &url))
}

/// Splits a URL after its scheme: `("http", "user:pw@collector:4318")`. What
/// stands before `://` counts as a scheme only when it is spelled like one,
/// so a password that holds `://` is never taken for a scheme and printed.
fn after_scheme(url: &str) -> (&str, &str) {
    match url.split_once("://") {
        Some((scheme, rest))
            if scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
        {
            (scheme, rest)
        }
        _ => ("", url),
    }
}

/// The credential of a URL: everything between its scheme, if it has one,
/// and its last `@`, such as `user:password` in
/// `http://user:password@collector:4318`. `None` when the URL holds no `@`,
/// so a URL without a credential is logged as it is.
///
/// The whole URL is searched and not its authority alone. An endpoint with
/// no scheme, or with a raw `/`, `?` or `#` in its password, is not a valid
/// URL, and those are the endpoints the exporter refuses or cannot reach: the
/// ones that get logged. A URL with an `@` in its path or query is masked
/// further than it needs, which costs a vaguer log line and no more.
///
/// Governing: ADR-0007, SPEC-0004 REQ "Error Handling Standards"
fn credential(url: &str) -> Option<&str> {
    let (_, rest) = after_scheme(url);
    let at = rest.rfind('@')?;
    (at > 0).then(|| &rest[..at])
}

/// What a log line may say about `url`: scheme and host, with nothing that
/// stands before the last `@` and nothing after the authority.
fn endpoint_for_log(url: &str) -> String {
    let (scheme, rest) = after_scheme(url);
    let rest = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if scheme.is_empty() {
        authority.to_owned()
    } else {
        format!("{scheme}://{authority}")
    }
}

/// Governing: ADR-0007, SPEC-0004 REQ "Error Handling Standards"
///
/// `text` with the credential masked: every copy of `secret` as it was
/// written, and the userinfo of every URL in the text however it is spelled,
/// since a client may report the URL it normalized (`p@ss` as `p%40ss`).
fn without_credential(text: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret else {
        return text.to_owned();
    };
    let text = text.replace(secret, "***");
    // Clients disagree on which bytes they escape, so no encoding of the
    // secret is matched. Whatever stands between `://` and an `@` in the same
    // word is userinfo, whatever its spelling.
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(start) = rest.find("://") {
        let (head, tail) = rest.split_at(start + 3);
        out.push_str(head);
        let word = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '\'' | '"' | ')'))
            .unwrap_or(tail.len());
        rest = match tail[..word].rfind('@') {
            Some(at) => {
                out.push_str("***");
                &tail[at..]
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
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
/// limited, with the collector's scheme and host and the batch size the
/// operator needs. The URL is kept only to find its credential, which never
/// reaches the log: a collector URL may carry a password. The error is still
/// returned, so the SDK's own accounting is unchanged.
///
/// Governing: ADR-0007, SPEC-0004 REQ "Error Handling Standards"
///
/// @joestump 12/28/2026 - The warning names scheme and host, not the URL as
///   configured, and masks the credential in the error text.
#[derive(Debug)]
struct ReportingExporter<E> {
    inner: E,
    endpoint: String,
    credential: Option<String>,
    last_warning: Arc<Mutex<Option<Instant>>>,
}

impl<E> ReportingExporter<E> {
    fn with_url(inner: E, endpoint: &str) -> Self {
        Self {
            inner,
            endpoint: endpoint.to_owned(),
            credential: credential(endpoint).map(str::to_owned),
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
                error = %without_credential(&err.to_string(), self.credential.as_deref()),
                endpoint = %endpoint_for_log(&self.endpoint),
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
pub(crate) mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::config::Otel;
    use opentelemetry::trace::TracerProvider as _;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SimpleSpanProcessor};
    use tracing_subscriber::layer::SubscriberExt as _;

    /// Serializes tests that register a tracing dispatcher or touch the global
    /// text-map propagator. Dispatcher registration rebuilds tracing's
    /// process-wide callsite cache, so parallel subscribers can otherwise
    /// steal one another's spans.
    pub(crate) static GLOBAL: Mutex<()> = Mutex::new(());

    fn with_default<T, S>(subscriber: S, body: impl FnOnce() -> T) -> T
    where
        S: tracing::Subscriber + Send + Sync + 'static,
    {
        let _guard = GLOBAL.lock().unwrap_or_else(|e| e.into_inner());
        tracing::subscriber::with_default(subscriber, body)
    }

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
        with_default(subscriber, || {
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
            ..Otel::default()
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
            ..Otel::default()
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

    /// Runs `body` under the stack the binary installs, with an in-memory
    /// exporter in place of the OTLP one, and returns the names of the spans
    /// it exported.
    fn exported(log_level: &str, span_filter: &str, body: impl FnOnce()) -> Vec<String> {
        let (provider, exporter) = recording_provider();
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber = crate::observability::stack(
            tracing_subscriber::EnvFilter::try_new(log_level).expect("log directives parse"),
            span_filter,
            Some(tracing_opentelemetry::layer().with_tracer(tracer)),
        );
        with_default(subscriber, body);
        let spans = exporter.spans.get_finished_spans().expect("spans");
        let names = spans.iter().map(|span| span.name.to_string()).collect();
        provider.shutdown().expect("shutdown");
        names
    }

    /// A span a dependency would open: TRACE, under its own target.
    fn dependency_span() -> tracing::Span {
        tracing::trace_span!(target: "hyper", "encode_headers")
    }

    #[test]
    fn an_info_span_is_exported_with_the_log_level_at_warn() {
        let names = exported("warn", &Otel::default().span_filter, || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
        });
        assert_eq!(
            names,
            ["request"],
            "a WARN log level still exports the request span"
        );
    }

    #[test]
    fn the_log_level_does_not_decide_what_is_exported() {
        let default = Otel::default().span_filter;
        // log level, exported names
        let tests = [
            ("error", vec!["request"]),
            ("warn", vec!["request"]),
            ("info", vec!["request"]),
            ("debug", vec!["request"]),
            ("trace", vec!["request"]),
            ("off", vec!["request"]),
        ];
        for (level, want) in tests {
            let names = exported(level, &default, || {
                let span = tracing::info_span!("request");
                let _entered = span.enter();
                // Below the span filter, whatever the log level says.
                let detail = tracing::debug_span!("policy");
                let _entered = detail.enter();
            });
            assert_eq!(names, want, "log level {level}");
        }
    }

    #[test]
    fn a_dependency_trace_span_is_exported_only_when_the_span_filter_admits_it() {
        let default = Otel::default().span_filter;
        let body = || {
            let span = dependency_span();
            let _entered = span.enter();
        };
        assert_eq!(
            exported("trace", &default, body),
            Vec::<String>::new(),
            "not by default"
        );
        assert_eq!(
            exported("error", "trace", body),
            ["encode_headers"],
            "a span filter of trace exports it, even with the logs off"
        );
        assert_eq!(
            exported("error", "hyper=trace", body),
            ["encode_headers"],
            "and a directive for that target alone exports it"
        );
        let names = exported("error", "hyper=trace", || {
            let _ = dependency_span();
            let span = tracing::info_span!("request");
            let _entered = span.enter();
        });
        assert_eq!(
            names,
            ["encode_headers"],
            "a directive for one target replaces the default, so switchman's own spans are no longer exported"
        );
    }

    /// `RUST_LOG` replaces the log directives and leaves the span filter
    /// alone. The process environment is global, so this holds the config
    /// tests' lock.
    #[test]
    fn rust_log_overrides_the_log_filter_and_not_the_span_filter() {
        let _guard = crate::config::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("RUST_LOG", "off") };
        // `RUST_LOG` won: the log filter admits nothing at all. Its ceiling
        // is read off the filter itself, since tests run in parallel and the
        // span stack is what is under test here.
        let log_filter = crate::observability::log_filter("info");
        assert_eq!(
            log_filter.max_level_hint(),
            Some(tracing::level_filters::LevelFilter::OFF),
            "RUST_LOG=off replaces log.level"
        );
        let (provider, exporter) = recording_provider();
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber = crate::observability::stack(
            log_filter,
            &Otel::default().span_filter,
            Some(tracing_opentelemetry::layer().with_tracer(tracer)),
        );
        with_default(subscriber, || {
            let span = tracing::info_span!("request");
            let _entered = span.enter();
        });
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("RUST_LOG") };
        assert_eq!(
            crate::observability::log_filter("info").max_level_hint(),
            Some(tracing::level_filters::LevelFilter::INFO),
            "without RUST_LOG the configured level decides"
        );
        let spans = exporter.spans.get_finished_spans().expect("spans");
        assert_eq!(
            spans
                .iter()
                .map(|span| span.name.clone())
                .collect::<Vec<_>>(),
            ["request"],
            "and the request span is still exported"
        );
        provider.shutdown().expect("shutdown");
    }

    #[test]
    fn endpoint_gets_the_traces_path_once() {
        assert_eq!(
            traces_url("http://127.0.0.1:4318"),
            "http://127.0.0.1:4318/v1/traces"
        );
        assert_eq!(
            traces_url("http://127.0.0.1:4318/"),
            "http://127.0.0.1:4318/v1/traces"
        );
    }

    #[test]
    fn a_credential_in_the_endpoint_stays_out_of_every_log_line() {
        // url, credential, what a log line may name
        let tests = [
            (
                "http://collector:4318/v1/traces",
                None,
                "http://collector:4318",
            ),
            (
                "https://user:s3cr3t@collector:4318/v1/traces",
                Some("user:s3cr3t"),
                "https://collector:4318",
            ),
            ("https://user@collector/", Some("user"), "https://collector"),
            ("collector:4318", None, "collector:4318"),
            // Not valid URLs, and so the ones an operator gets a log line
            // about: no scheme, and a password with a raw delimiter in it.
            (
                "user:s3cr3t@collector:4318",
                Some("user:s3cr3t"),
                "collector:4318",
            ),
            (
                "http://user:s3/cr3t@collector:4318",
                Some("user:s3/cr3t"),
                "http://collector:4318",
            ),
            (
                "http://user:s3#cr3t@collector:4318/v1/traces",
                Some("user:s3#cr3t"),
                "http://collector:4318",
            ),
            (
                "user:s3://cr3t@collector",
                Some("user:s3://cr3t"),
                "collector",
            ),
            ("http://user:s3cr3t@", Some("user:s3cr3t"), "http://"),
        ];
        for (url, secret, named) in tests {
            assert_eq!(credential(url), secret, "{url}");
            let shown = endpoint_for_log(url);
            assert_eq!(shown, named, "{url}");
            assert!(
                !shown.contains("cr3t") && !shown.contains("s3") && !shown.contains("user"),
                "{url}: {shown}"
            );
        }
        // An error quoting the URL, as written and as a client normalized
        // it, loses the credential and keeps the rest.
        let secret = "user:s3cr3t";
        let got = without_credential(
            "post to https://user:s3cr3t@collector:4318/v1/traces failed (https://user:s3cr3t@collector:4318)",
            Some(secret),
        );
        assert_eq!(
            got,
            "post to https://***@collector:4318/v1/traces failed (https://***@collector:4318)"
        );
        assert_eq!(
            without_credential("https://user%3As3cr3t@collector:4318", Some(secret)),
            "https://***@collector:4318"
        );
        assert_eq!(without_credential("plain", None), "plain");
        // The spelling the `url` crate gives a password with an `@` in it:
        // the separator stays, the `@` is escaped.
        assert_eq!(
            without_credential(
                "error sending request for url (http://user:p%40ss@collector:4318/v1/traces)",
                Some("user:p@ss"),
            ),
            "error sending request for url (http://***@collector:4318/v1/traces)"
        );
    }

    /// The exporter refuses an endpoint with no scheme, and that error is the
    /// one printed at startup. It quotes the endpoint as configured.
    #[test]
    fn an_endpoint_the_exporter_refuses_is_reported_without_its_credential() {
        let otel = Otel {
            enabled: true,
            endpoint: "user:s3cr3t@collector:4318".to_string(),
            ..Otel::default()
        };
        let Err(err) = init(&otel) else {
            panic!("an endpoint with no scheme builds no exporter");
        };
        let shown = err.to_string();
        assert!(
            !shown.contains("s3cr3t") && !shown.contains("user"),
            "{shown}"
        );
        assert!(shown.contains("@collector:4318"), "{shown}");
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
            ..Otel::default()
        };
        let provider = init(&otel).expect("builds").expect("enabled");
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        with_default(subscriber, || {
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
            ..Otel::default()
        };
        let provider = init(&otel).expect("builds").expect("enabled");
        let tracer = provider.tracer(SERVICE_NAME);
        let subscriber =
            tracing_subscriber::registry().with(tracing_opentelemetry::layer().with_tracer(tracer));
        let served = with_default(subscriber, || {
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
