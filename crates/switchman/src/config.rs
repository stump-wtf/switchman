use std::fmt;
use std::path::Path;

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

// Configuration
//
// Resolves the settings switchman runs on, in layers of increasing
// precedence: built-in defaults, an optional TOML file, then environment
// variables. Every struct refuses unknown fields and `validate` refuses a
// value that parses but cannot be used, so a typo fails at startup or under
// `--check-config` instead of at the first request.
//
// @joestump-agent 12/25/2026 - Added with the scaffold.
// @joestump 12/28/2026 - Added the keys the proxy needs: auth, limits,
//   routing, breaker, session, backends, otel.enabled, and the Secret type.
// @joestump 12/28/2026 - Added otel.span_filter, validated like log.level so
//   a filter that does not parse fails under --check-config.
// @joestump 12/29/2026 - Added `listen_is_loopback`, the test the server
//   runs before listening: without a token only a loopback bind may serve.
// @review-agent 12/28/2026 - Secret now reads a float too, because figment
//   hands an environment value with a decimal point to the deserializer as
//   an f64.
// @review-agent 12/30/2026 - An empty `auth.token`, from an environment
//   variable set to nothing or `token = ""`, is read as no token; left as a
//   set secret of no characters it skipped the loopback bind rule and let
//   `Authorization: Bearer ` through.

/// Where the router listens, and everything it routes with.
// Governing: ADR-0003, SPEC-0006 REQ "File Format and Initial Keys"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Socket address to listen on.
    pub listen: String,
    /// Who may call switchman.
    pub auth: Auth,
    /// Bounds on one request and on the proxy as a whole.
    pub limits: Limits,
    /// Which router orders the backends, and the time bounds of an attempt.
    pub routing: Routing,
    /// When a backend's circuit breaker opens, and for how long.
    pub breaker: Breaker,
    /// Keeping a session on its backend.
    pub session: Session,
    /// Trace export.
    pub otel: Otel,
    /// Log output.
    pub log: Log,
    /// Prometheus metrics.
    pub metrics: Metrics,
    /// The backends, in static priority order.
    pub backends: Vec<Backend>,
}

impl Config {
    pub(crate) fn with_defaults() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            auth: Auth::default(),
            limits: Limits::default(),
            routing: Routing::default(),
            breaker: Breaker::default(),
            session: Session::default(),
            otel: Otel::default(),
            log: Log::default(),
            metrics: Metrics::default(),
            backends: Vec::new(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::with_defaults()
    }
}

/// A value that must never be printed: the proxy's token and a backend's
/// key. `Debug` and `Serialize` show a placeholder, so no log line, error or
/// `--check-config` run can carry the value. It is read from any layer and
/// kept as a string, because figment parses an environment value of digits as
/// a number, and a value with a decimal point as a float.
// Governing: SPEC-0006 REQ "Keys for the HTTP Server"
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<set>)")
    }
}

impl Serialize for Secret {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(SECRET_PLACEHOLDER)
    }
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Visitor;

        impl de::Visitor<'_> for Visitor {
            type Value = Secret;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string, a number or a boolean")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Secret, E> {
                Ok(Secret(value.to_string()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Secret, E> {
                Ok(Secret(value.to_string()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> Result<Secret, E> {
                Ok(Secret(value.to_string()))
            }

            /// A TOML file carries a float without quotes, and figment reads
            /// an environment value with a decimal point as one. Its shortest
            /// round-tripping form is what the proxy sends.
            fn visit_f64<E: de::Error>(self, value: f64) -> Result<Secret, E> {
                Ok(Secret(value.to_string()))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Secret, E> {
                Ok(Secret(value.to_string()))
            }
        }

        deserializer.deserialize_any(Visitor)
    }
}

/// What a secret prints as, wherever it is rendered.
pub const SECRET_PLACEHOLDER: &str = "<set>";

impl Secret {
    /// The value itself, for the one place it is sent: the upstream client's
    /// `Authorization` header. Never log or render the result.
    // Governing: SPEC-0006 REQ "Backends"; SPEC-0005 REQ "Shared HTTP Transport"
    pub fn expose(&self) -> &str {
        &self.0
    }
}

/// The token clients present. `SWITCHMAN_AUTH__TOKEN` sets it.
// Governing: SPEC-0006 REQ "Keys for the HTTP Server"
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Auth {
    /// Static bearer token. Unset, the proxy serves loopback only.
    pub token: Option<Secret>,
}

/// Request and concurrency bounds.
// Governing: SPEC-0006 REQ "Keys for the HTTP Server"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Largest accepted request body, in bytes.
    pub request_body_bytes: u64,
    /// Most proxied requests in flight at once.
    pub in_flight: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            request_body_bytes: 8 * 1024 * 1024,
            in_flight: 256,
        }
    }
}

/// Routers SPEC-0001 names that are not built yet.
const UNBUILT_ROUTERS: [&str; 3] = ["least-latency", "capability-match", "cost-aware"];

/// Which router orders the backends, and the bounds of an attempt.
// Governing: SPEC-0006 REQ "Keys for Routing"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Routing {
    /// A built-in router: `static-priority` or `least-in-flight`.
    pub router: String,
    /// Retries of one candidate before the next.
    pub retries_per_candidate: u32,
    /// Seconds allowed to connect to a backend.
    pub connect_timeout_seconds: u64,
    /// Seconds allowed for an attempt before it commits.
    pub attempt_timeout_seconds: u64,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            router: "static-priority".to_string(),
            retries_per_candidate: 0,
            connect_timeout_seconds: 5,
            attempt_timeout_seconds: 600,
        }
    }
}

/// The circuit breaker every backend shares.
// Governing: SPEC-0006 REQ "Keys for the Circuit Breaker"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Breaker {
    /// Failed attempts in a row that open a backend's breaker.
    pub failures: u32,
    /// Seconds a breaker stays open before one trial attempt.
    pub open_seconds: u64,
}

impl Default for Breaker {
    fn default() -> Self {
        Self {
            failures: 3,
            open_seconds: 30,
        }
    }
}

/// The soft pin that keeps a session on its backend (ADR-0009).
// Governing: SPEC-0006 REQ "Keys for Session Pinning"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Session {
    /// Request headers that can name a session, tried in order.
    pub headers: Vec<String>,
    /// Seconds after its last use at which a pin expires.
    pub ttl_seconds: u64,
    /// Most pins the table holds.
    pub max_entries: usize,
    /// Difference in requests in flight at which a pinned backend spills.
    pub spill_in_flight: u32,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            headers: vec!["x-session-id".to_string()],
            ttl_seconds: 3600,
            max_entries: 10_000,
            spill_in_flight: 4,
        }
    }
}

/// One model a backend serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// The model as clients name it.
    pub name: String,
    /// The name the backend knows it by. Defaults to `name`.
    pub upstream: Option<String>,
    /// The model's context window, in tokens, when known.
    pub context_length: Option<u64>,
}

/// One upstream: a model server.
// Governing: SPEC-0006 REQ "Backends"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Backend {
    /// Unique among the backends. The order of the tables is the static
    /// priority order.
    pub name: String,
    /// Base URL of the backend.
    pub url: String,
    /// The backend's own key, sent in place of the client's token.
    pub api_key: Option<Secret>,
    /// The models the backend serves.
    #[serde(default)]
    pub models: Vec<Model>,
}

/// OpenTelemetry export. `SWITCHMAN_OTEL__ENABLED`,
/// `SWITCHMAN_OTEL__ENDPOINT` and `SWITCHMAN_OTEL__SPAN_FILTER` set it.
// Governing: SPEC-0006 REQ "Keys for Tracing"
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Otel {
    /// Whether spans are created and exported.
    pub enabled: bool,
    /// OTLP/JSON collector. Spans go to `{endpoint}/v1/traces`.
    pub endpoint: String,
    /// Which spans are exported, as `RUST_LOG` style directives such as
    /// `switchman=info,hyper=debug` or a bare level like `trace`. Independent
    /// of `log.level` and of `RUST_LOG`, which decide the logs alone.
    pub span_filter: String,
}

impl Default for Otel {
    fn default() -> Self {
        Self {
            enabled: true,
            endpoint: "http://127.0.0.1:4318".to_string(),
            // `info` alone would also admit every dependency's spans, and
            // hyper, h2 and tokio open a TRACE span for nearly everything
            // they do. Only switchman's own spans are exported by default.
            span_filter: "switchman=info".to_string(),
        }
    }
}

/// Log output. JSON on stdout at `SWITCHMAN_LOG__LEVEL`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Log {
    /// Maximum level to emit: `error`, `warn`, `info`, `debug` or `trace`.
    /// `RUST_LOG` takes per-crate directives and overrides it.
    pub level: String,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            level: "info".to_string(),
        }
    }
}

/// Prometheus metrics. `SWITCHMAN_METRICS__ENABLED` and
/// `SWITCHMAN_METRICS__PATH` set them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Metrics {
    /// Serve the metrics endpoint.
    pub enabled: bool,
    /// Path serving the Prometheus text format.
    pub path: String,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            enabled: true,
            path: "/metrics".to_string(),
        }
    }
}

/// Environment variable prefix. `listen` is `SWITCHMAN_LISTEN`.
pub const ENV_PREFIX: &str = "SWITCHMAN_";
/// Nested key separator in environment variables.
pub const ENV_SPLIT: &str = "__";
/// Environment variable holding the config file path, read by the CLI. It
/// sits inside the prefix but names no setting, so the environment provider
/// skips it.
pub const CONFIG_PATH_KEY: &str = "CONFIG";
/// The same variable's full name, which the `--config` flag reads.
pub const CONFIG_PATH_ENV: &str = "SWITCHMAN_CONFIG";

/// Resolves configuration in order of increasing precedence: built-in
/// defaults, the optional config file, then environment variables.
pub fn load(config_path: Option<&Path>) -> Result<Config, Box<figment::Error>> {
    let figment = Figment::from(Serialized::defaults(Config::with_defaults()));
    let figment = match config_path {
        Some(path) => figment.merge(Toml::file_exact(path)),
        None => figment,
    };
    figment
        .merge(
            Env::prefixed(ENV_PREFIX)
                .split(ENV_SPLIT)
                .filter(|key| key.as_str() != CONFIG_PATH_KEY),
        )
        .extract()
        .map_err(Box::new)
        .and_then(validate)
}

/// Whether `listen` names a loopback address. The server refuses a tokenless
/// configuration that binds anything else (SPEC-0001 "Authentication"); the
/// check lives there and not in `validate`, so `--check-config` still prints
/// such a configuration. `localhost` counts, since `TcpListener::bind` takes
/// it; anything that is neither parses as refused.
// Governing: SPEC-0001 REQ "Authentication"
pub fn listen_is_loopback(listen: &str) -> bool {
    let text = listen.trim();
    if let Ok(address) = text.parse::<std::net::SocketAddr>() {
        return address.ip().is_loopback();
    }
    if let Ok(address) = text.parse::<std::net::IpAddr>() {
        return address.is_loopback();
    }
    // A name with a port, such as `localhost:8080`. An IPv6 literal never
    // reaches here: it parsed above, with or without its port.
    let host = text
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(text, |(host, _)| host);
    host.eq_ignore_ascii_case("localhost")
}

/// Rejects settings that parse but cannot be used, so they fail at startup
/// rather than at the first request. Every message names its key or backend.
fn validate(mut config: Config) -> Result<Config, Box<figment::Error>> {
    let at = |key: &str, reason: String| Box::new(figment::Error::from(format!("{key}: {reason}")));
    // An empty token is no token. `SWITCHMAN_AUTH__TOKEN=` in an environment
    // file, or `token = ""` in a TOML file, reads as a set secret of no
    // characters, and that would both let the server bind a non-loopback
    // address (the rule of SPEC-0001 fires only when no token is configured)
    // and authenticate whoever sends `Authorization: Bearer `. Read as unset,
    // it takes the path an unset token takes: the server may only bind a
    // loopback address, and no request is asked for an empty credential.
    // Governing: SPEC-0001 REQ "Authentication"
    if config
        .auth
        .token
        .as_ref()
        .is_some_and(|token| token.expose().is_empty())
    {
        config.auth.token = None;
    }
    if config.log.level.parse::<tracing::Level>().is_err() {
        return Err(at(
            "log.level",
            format!(
                "not error, warn, info, debug or trace: {}",
                config.log.level
            ),
        ));
    }
    // Governing: ADR-0007, SPEC-0004 REQ "One Request Span Per Inbound Request"
    //
    // An empty directive set parses and then exports nothing at all, so it
    // is refused like a filter that does not parse.
    if config.otel.span_filter.trim().is_empty()
        || tracing_subscriber::filter::EnvFilter::try_new(&config.otel.span_filter).is_err()
    {
        return Err(at(
            "otel.span_filter",
            format!(
                "not a filter directive such as switchman=info: {}",
                config.otel.span_filter
            ),
        ));
    }
    if let Err(reason) = usable_metrics_path(&config.metrics.path) {
        return Err(at(
            "metrics.path",
            format!("{reason}: {}", config.metrics.path),
        ));
    }
    for (key, value) in [
        (
            "limits.request_body_bytes",
            config.limits.request_body_bytes,
        ),
        ("limits.in_flight", u64::from(config.limits.in_flight)),
        (
            "routing.connect_timeout_seconds",
            config.routing.connect_timeout_seconds,
        ),
        (
            "routing.attempt_timeout_seconds",
            config.routing.attempt_timeout_seconds,
        ),
        ("breaker.failures", u64::from(config.breaker.failures)),
        ("breaker.open_seconds", config.breaker.open_seconds),
        ("session.ttl_seconds", config.session.ttl_seconds),
        ("session.max_entries", config.session.max_entries as u64),
        (
            "session.spill_in_flight",
            u64::from(config.session.spill_in_flight),
        ),
    ] {
        if value == 0 {
            return Err(at(key, "must be at least 1".to_string()));
        }
    }
    let router = config.routing.router.as_str();
    if UNBUILT_ROUTERS.contains(&router) {
        return Err(at(
            "routing.router",
            format!("`{router}` is not implemented"),
        ));
    }
    if !matches!(router, "static-priority" | "least-in-flight") {
        return Err(at(
            "routing.router",
            format!("unknown value `{router}`; expected `static-priority` or `least-in-flight`"),
        ));
    }
    if config.session.headers.is_empty() {
        return Err(at(
            "session.headers",
            "must name at least one header".to_string(),
        ));
    }
    validate_backends(&config.backends)?;
    Ok(config)
}

/// Names each backend in its error, as `backends[<name>]`.
fn validate_backends(backends: &[Backend]) -> Result<(), Box<figment::Error>> {
    let mut seen: Vec<&str> = Vec::with_capacity(backends.len());
    for backend in backends {
        if backend.name.is_empty() {
            return Err(figment::Error::from("backends: name is required").into());
        }
        let fault = |reason: String| {
            Box::new(figment::Error::from(format!(
                "backends[{}]: {reason}",
                backend.name
            )))
        };
        if seen.contains(&backend.name.as_str()) {
            return Err(fault("the name is duplicated".to_string()));
        }
        seen.push(&backend.name);
        if !is_http_url(&backend.url) {
            return Err(fault(format!(
                "url is not a valid http or https URL: {}",
                backend.url
            )));
        }
        if backend.models.is_empty() {
            return Err(fault("a chat backend needs at least one model".to_string()));
        }
        if let Some(key) = &backend.api_key
            && reqwest::header::HeaderValue::from_str(&format!("Bearer {}", key.expose())).is_err()
        {
            // The transport sends the key as `Bearer <key>`; bytes that
            // cannot be a header value must fail here, not at request time.
            return Err(fault("api_key is not a valid header value".to_string()));
        }
    }
    Ok(())
}

/// True for `http://host` or `https://host`, with any port and path. A URL
/// with another scheme, no host or whitespace is refused.
fn is_http_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    if rest.is_empty() || rest.starts_with('/') || rest.starts_with(['?', '#']) {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains(char::is_whitespace) || authority.contains('@') {
        return false;
    }
    let digits = |port: &str| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit());
    match authority.strip_prefix('[') {
        Some(inner) => match inner.split_once(']') {
            Some((host, "")) => !host.is_empty() && host.contains(':'),
            Some((host, tail)) => !host.is_empty() && digits(tail.strip_prefix(':').unwrap_or("")),
            None => false,
        },
        None => match authority.rsplit_once(':') {
            Some((host, port)) => !host.is_empty() && digits(port),
            None => !authority.is_empty(),
        },
    }
}

/// The router panics on a route it already has and on pattern syntax it cannot
/// parse, so only a plain path that is still free gets through.
fn usable_metrics_path(path: &str) -> Result<(), &'static str> {
    if !path.starts_with('/') {
        return Err("must start with '/'");
    }
    if !path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/-_.".contains(c))
    {
        return Err("only letters, digits, '/', '-', '_' and '.' are allowed");
    }
    if crate::server::HEALTH_PATHS.contains(&path) {
        return Err("already serves a health endpoint");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    /// Serializes tests that read or write `SWITCHMAN_*`, since the process
    /// environment is global to the test binary.
    pub(crate) static ENV: Mutex<()> = Mutex::new(());

    /// Loads with no file while an environment variable is set, and removes
    /// the variable again however the load goes.
    fn load_with_env(key: &str, value: &str) -> Result<Config, Box<figment::Error>> {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var(key, value) };
        let result = load(None);
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var(key) };
        result
    }

    #[test]
    fn defaults_apply_with_no_file_and_no_env() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::remove_var("SWITCHMAN_LISTEN") };
        let config = load(None).expect("defaults resolve");
        assert_eq!(config, Config::with_defaults());
    }

    #[test]
    fn environment_overrides_defaults() {
        let config = load_with_env("SWITCHMAN_LISTEN", "0.0.0.0:9000").expect("env resolves");
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.otel, Config::with_defaults().otel);
    }

    #[test]
    fn nested_variable_sets_a_section() {
        let config = load_with_env("SWITCHMAN_OTEL__ENDPOINT", "http://otel:4317")
            .expect("nested env resolves");
        assert_eq!(config.otel.endpoint, "http://otel:4317");
        assert_eq!(config.listen, Config::with_defaults().listen);
    }

    #[test]
    fn config_path_variable_is_not_a_setting() {
        let config = load_with_env("SWITCHMAN_CONFIG", "/nonexistent/switchman.toml");
        assert_eq!(
            config.expect("path variable is not a setting"),
            Config::with_defaults()
        );
    }

    #[test]
    fn config_path_constants_agree() {
        assert_eq!(CONFIG_PATH_ENV, format!("{ENV_PREFIX}{CONFIG_PATH_KEY}"));
    }

    /// Writes a config file that is unique to one test.
    fn config_file(name: &str, text: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("switchman-{}-{name}", std::process::id()));
        std::fs::write(&path, text).expect("temp file is writable");
        path
    }

    /// Loads a config file by its text and removes it again.
    fn load_text(name: &str, text: &str) -> Result<Config, Box<figment::Error>> {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let path = config_file(name, text);
        let result = load(Some(path.as_path()));
        std::fs::remove_file(&path).ok();
        result
    }

    #[test]
    fn minimal_file_keeps_other_defaults() {
        let config =
            load_text("minimal.toml", "listen = \"0.0.0.0:9000\"\n").expect("file resolves");
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.otel, Config::with_defaults().otel);
    }

    #[test]
    fn environment_overrides_the_file_key_by_key() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let path = config_file(
            "override.toml",
            "listen = \"0.0.0.0:9000\"\n[otel]\nendpoint = \"http://file:4317\"\n",
        );
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("SWITCHMAN_LISTEN", "127.0.0.1:1") };
        let config = load(Some(path.as_path()));
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("SWITCHMAN_LISTEN") };
        std::fs::remove_file(&path).ok();
        let config = config.expect("file and env resolve");
        assert_eq!(config.listen, "127.0.0.1:1");
        assert_eq!(config.otel.endpoint, "http://file:4317");
    }

    #[test]
    fn unknown_key_in_the_file_is_an_error() {
        let err = load_text("typo.toml", "listn = \"0.0.0.0:9000\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("listn") && err.contains("typo.toml"), "{err}");
    }

    #[test]
    fn unknown_key_in_the_environment_is_an_error() {
        let err = load_with_env("SWITCHMAN_LISTN", "0.0.0.0:9000")
            .unwrap_err()
            .to_string();
        assert!(err.contains("listn"), "{err}");
    }

    #[test]
    fn explicit_missing_file_is_an_error() {
        let path = Path::new("/nonexistent/switchman.toml");
        let err = load(Some(path)).unwrap_err();
        assert!(err.to_string().contains("switchman.toml"), "{err}");
    }

    #[test]
    fn values_are_validated() {
        for (key, value, expected) in [
            ("SWITCHMAN_LOG__LEVEL", "not-a-level", "log.level"),
            ("SWITCHMAN_METRICS__PATH", "metrics", "metrics.path"),
            ("SWITCHMAN_METRICS__PATH", "/healthz", "metrics.path"),
            ("SWITCHMAN_METRICS__PATH", "/readyz", "metrics.path"),
            ("SWITCHMAN_METRICS__PATH", "/{x", "metrics.path"),
            ("SWITCHMAN_METRICS__PATH", "/*all", "metrics.path"),
            ("SWITCHMAN_METRICS__PATH", "/:id", "metrics.path"),
            (
                "SWITCHMAN_ROUTING__ROUTER",
                "least-latency",
                "least-latency",
            ),
        ] {
            let err = load_with_env(key, value).unwrap_err().to_string();
            assert!(
                err.contains(expected) && err.contains(value),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn zero_is_refused_where_only_a_positive_value_works() {
        for (key, name) in [
            ("SWITCHMAN_LIMITS__IN_FLIGHT", "limits.in_flight"),
            (
                "SWITCHMAN_ROUTING__ATTEMPT_TIMEOUT_SECONDS",
                "routing.attempt_timeout_seconds",
            ),
            ("SWITCHMAN_BREAKER__FAILURES", "breaker.failures"),
            ("SWITCHMAN_SESSION__TTL_SECONDS", "session.ttl_seconds"),
            (
                "SWITCHMAN_SESSION__SPILL_IN_FLIGHT",
                "session.spill_in_flight",
            ),
        ] {
            let err = load_with_env(key, "0").unwrap_err().to_string();
            assert!(
                err.contains(name) && err.contains("must be at least 1"),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn log_section_defaults() {
        let config = Config::with_defaults();
        assert!(config.metrics.enabled);
        assert_eq!(config.metrics.path, "/metrics");
        assert_eq!(config.log.level, "info");
    }

    #[test]
    fn proxy_defaults_match_the_specification() {
        let config = Config::with_defaults();
        assert_eq!(config.auth.token, None);
        assert_eq!(config.limits.request_body_bytes, 8_388_608);
        assert_eq!(config.limits.in_flight, 256);
        assert_eq!(config.routing.retries_per_candidate, 0);
        assert_eq!(config.routing.connect_timeout_seconds, 5);
        assert_eq!(config.routing.attempt_timeout_seconds, 600);
        assert_eq!(config.breaker.failures, 3);
        assert_eq!(config.breaker.open_seconds, 30);
        assert_eq!(config.session.headers, ["x-session-id"]);
        assert_eq!(config.session.ttl_seconds, 3600);
        assert_eq!(config.session.max_entries, 10_000);
        assert_eq!(config.session.spill_in_flight, 4);
        assert!(config.otel.enabled);
        assert_eq!(config.otel.endpoint, "http://127.0.0.1:4318");
        assert!(config.backends.is_empty());
    }

    #[test]
    fn every_section_is_set_from_the_environment() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let vars = [
            ("SWITCHMAN_AUTH__TOKEN", "abc123"),
            ("SWITCHMAN_LIMITS__REQUEST_BODY_BYTES", "1024"),
            ("SWITCHMAN_ROUTING__ROUTER", "least-in-flight"),
            ("SWITCHMAN_ROUTING__RETRIES_PER_CANDIDATE", "2"),
            ("SWITCHMAN_BREAKER__OPEN_SECONDS", "10"),
            ("SWITCHMAN_SESSION__SPILL_IN_FLIGHT", "2"),
            ("SWITCHMAN_SESSION__MAX_ENTRIES", "50"),
            ("SWITCHMAN_OTEL__ENABLED", "false"),
            ("SWITCHMAN_OTEL__SPAN_FILTER", "trace"),
        ];
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe {
            vars.iter()
                .for_each(|(key, value)| std::env::set_var(key, value))
        };
        let config = load(None);
        // SAFETY: same lock, same guarantee.
        unsafe { vars.iter().for_each(|(key, _)| std::env::remove_var(key)) };
        let config = config.expect("every section resolves");
        assert_eq!(config.auth.token, Some(Secret("abc123".to_string())));
        assert_eq!(config.limits.request_body_bytes, 1024);
        assert_eq!(config.routing.retries_per_candidate, 2);
        assert_eq!(config.breaker.open_seconds, 10);
        assert_eq!(config.session.spill_in_flight, 2);
        assert_eq!(config.session.max_entries, 50);
        assert!(!config.otel.enabled);
        assert_eq!(config.otel.span_filter, "trace");
    }

    #[test]
    fn span_filter_defaults_to_switchman_spans_at_info() {
        assert_eq!(Config::with_defaults().otel.span_filter, "switchman=info");
    }

    #[test]
    fn a_span_filter_that_cannot_be_used_is_refused() {
        // key, value, what the error names
        let tests = [
            (
                "SWITCHMAN_OTEL__SPAN_FILTER",
                "switchman=verbose",
                "switchman=verbose",
            ),
            ("SWITCHMAN_OTEL__SPAN_FILTER", "a=b=c", "a=b=c"),
            ("SWITCHMAN_OTEL__SPAN_FILTER", "   ", "otel.span_filter"),
        ];
        for (key, value, named) in tests {
            let err = load_with_env(key, value).unwrap_err().to_string();
            assert!(
                err.contains("otel.span_filter") && err.contains(named),
                "{key}: {err}"
            );
        }
    }

    #[test]
    fn span_filter_directives_are_accepted() {
        for value in ["trace", "info,hyper=off", "switchman=debug,tower=trace"] {
            let config = load_with_env("SWITCHMAN_OTEL__SPAN_FILTER", value)
                .unwrap_or_else(|err| panic!("{value} is a valid filter: {err}"));
            assert_eq!(config.otel.span_filter, value);
        }
    }

    #[test]
    fn an_empty_token_reads_as_no_token() {
        // An environment file sets `SWITCHMAN_AUTH__TOKEN=` to clear the
        // token, and a TOML file can carry `token = ""`; neither is a
        // credential, so both must leave the proxy tokenless.
        assert_eq!(
            load_with_env("SWITCHMAN_AUTH__TOKEN", "123456789012345678901")
                .expect("a token resolves")
                .auth
                .token,
            Some(Secret("123456789012345678901".to_string()))
        );
        let config = load_with_env("SWITCHMAN_AUTH__TOKEN", "").expect("empty resolves");
        assert_eq!(config.auth.token, None);
        let config = load_text("empty-token.toml", "[auth]\ntoken = \"\"\n")
            .expect("an empty token file resolves");
        assert_eq!(config.auth.token, None);
        // A token of spaces is still a token: it refuses every client that
        // cannot present it rather than opening the route. (figment trims an
        // environment value, so only a file can carry one.)
        let config =
            load_text("space-token.toml", "[auth]\ntoken = \" \"\n").expect("a space resolves");
        assert_eq!(config.auth.token, Some(Secret(" ".to_string())));
    }

    #[test]
    fn a_token_of_digits_is_kept_as_the_string() {
        let config = load_with_env("SWITCHMAN_AUTH__TOKEN", "123456789012345678901")
            .expect("digits resolve");
        assert_eq!(
            config.auth.token,
            Some(Secret("123456789012345678901".to_string()))
        );
    }

    #[test]
    fn a_token_of_decimals_is_kept_as_the_string() {
        // figment reads an environment value with a decimal point as a
        // float, so the visitor needs visit_f64 as well.
        let config = load_with_env("SWITCHMAN_AUTH__TOKEN", "1.50").expect("decimals resolve");
        assert_eq!(config.auth.token, Some(Secret("1.5".to_string())));
        let config = load_text(
            "float-key.toml",
            "[[backends]]\nname = \"gpu-0\"\nurl = \"http://127.0.0.1:8001/v1\"\n\
             api_key = 2.25\nmodels = [{ name = \"qwen\" }]\n",
        )
        .expect("a float api_key resolves");
        assert_eq!(config.backends[0].api_key, Some(Secret("2.25".to_string())));
    }

    #[test]
    fn a_token_of_a_float_shape_is_kept_as_the_string() {
        // figment reads an environment value with a decimal point as a float.
        let config = load_with_env("SWITCHMAN_AUTH__TOKEN", "1234.5678").expect("float resolves");
        assert_eq!(config.auth.token, Some(Secret("1234.5678".to_string())));
        // A TOML file carries a float without quotes.
        let config = load_text(
            "float-token.toml",
            "[[backends]]\nname = \"gpu-0\"\nurl = \"http://a/v1\"\n\
             api_key = 1.5\nmodels = [{ name = \"m\" }]\n",
        )
        .expect("toml float resolves");
        assert_eq!(config.backends[0].api_key, Some(Secret("1.5".to_string())));
    }

    #[test]
    fn the_default_and_with_defaults_agree() {
        assert_eq!(Config::default(), Config::with_defaults());
    }

    #[test]
    fn secrets_never_render_their_value() {
        let text = "[auth]\ntoken = \"s3cr3t-t0ken\"\n\
                    [[backends]]\nname = \"gpu-0\"\nurl = \"http://127.0.0.1:8001/v1\"\n\
                    api_key = \"backend-s3cret\"\nmodels = [{ name = \"qwen\" }]\n";
        let config = load_text("secrets.toml", text).expect("secrets resolve");
        let toml = toml::to_string_pretty(&config).expect("renders");
        let debug = format!("{config:?}");
        for (secret, rendered) in [
            ("s3cr3t-t0ken", &toml),
            ("backend-s3cret", &toml),
            ("s3cr3t-t0ken", &debug),
            ("backend-s3cret", &debug),
        ] {
            assert!(
                !rendered.contains(secret),
                "{secret} leaked into: {rendered}"
            );
        }
        assert_eq!(toml.matches(SECRET_PLACEHOLDER).count(), 2, "{toml}");
        assert_eq!(debug.matches("Secret(<set>)").count(), 2, "{debug}");
    }

    #[test]
    fn an_api_key_that_cannot_be_a_header_value_fails_startup() {
        let text = "[[backends]]\nname = \"gpu-0\"\nurl = \"http://127.0.0.1:8001/v1\"\n\
                    api_key = \"bad\\nkey\"\nmodels = [{ name = \"qwen\" }]\n";
        let err = load_text("bad-key.toml", text).unwrap_err().to_string();
        assert!(
            err.contains("backends[gpu-0]: api_key is not a valid header value"),
            "{err}"
        );
    }

    #[test]
    fn secrets_survive_an_invalid_configuration_without_leaking() {
        let text = "[[backends]]\nname = \"gpu-0\"\nurl = \"not a url\"\napi_key = \"backend-s3cret\"\n\
                    models = [{ name = \"qwen\" }]\n";
        let err = load_text("leak.toml", text).unwrap_err().to_string();
        assert!(!err.contains("backend-s3cret"), "{err}");
    }

    #[test]
    fn a_well_formed_backends_file_loads() {
        let config = load_text(
            "backends.toml",
            include_str!("../../../docs/switchman.example.toml"),
        )
        .expect("example resolves");
        let names: Vec<&str> = config.backends.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, ["gpu-0", "gpu-1"]);
        let gpu0 = &config.backends[0];
        assert_eq!(gpu0.models[0].name, "qwen4-35b-a3b");
        assert_eq!(gpu0.models[0].upstream.as_deref(), Some("qwen4-35b-a3b"));
        assert_eq!(gpu0.models[0].context_length, Some(131_072));
        assert!(gpu0.api_key.is_some());
    }

    #[test]
    fn backends_are_checked_and_the_error_names_the_backend() {
        let backend = |name: &str, rest: &str| format!("[[backends]]\nname = \"{name}\"\n{rest}\n");
        let cases = [
            (
                backend(
                    "gpu-0",
                    "url = \"http://a/v1\"\nmodels = [{ name = \"m\" }]",
                ) + &backend(
                    "gpu-0",
                    "url = \"http://b/v1\"\nmodels = [{ name = \"m\" }]",
                ),
                "gpu-0",
                "duplicated",
            ),
            (
                backend("gpu-0", "url = \"not a url\"\nmodels = [{ name = \"m\" }]"),
                "gpu-0",
                "not a url",
            ),
            (
                backend("gpu-0", "url = \"ftp://a/v1\"\nmodels = [{ name = \"m\" }]"),
                "gpu-0",
                "ftp://a/v1",
            ),
            (
                backend(
                    "gpu-0",
                    "url = \"http://a:port/v1\"\nmodels = [{ name = \"m\" }]",
                ),
                "gpu-0",
                "http://a:port/v1",
            ),
            (
                backend("gpu-0", "url = \"http://127.0.0.1:8001/v1\""),
                "gpu-0",
                "needs at least one model",
            ),
        ];
        for (text, name, fault) in cases {
            let err = load_text("bad-backend.toml", &text)
                .unwrap_err()
                .to_string();
            assert!(err.contains(name) && err.contains(fault), "{fault}: {err}");
        }
    }

    #[test]
    fn unknown_keys_inside_a_backend_and_a_model_are_errors() {
        let text =
            "[[backends]]\nname = \"gpu-0\"\nurl = \"http://a/v1\"\nmodles = [{ name = \"m\" }]\n";
        let err = load_text("backend-typo.toml", text)
            .unwrap_err()
            .to_string();
        assert!(err.contains("modles"), "{err}");
        let text = "[[backends]]\nname = \"gpu-0\"\nurl = \"http://a/v1\"\nmodels = [{ name = \"m\", context = 1 }]\n";
        let err = load_text("model-typo.toml", text).unwrap_err().to_string();
        assert!(
            err.contains("unknown field") && err.contains("`context`"),
            "{err}"
        );
    }

    #[test]
    fn empty_headers_are_refused() {
        let err = load_text("headers.toml", "[session]\nheaders = []\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("session.headers"), "{err}");
    }

    #[test]
    fn only_a_loopback_bind_counts_as_loopback() {
        for listen in [
            "127.0.0.1:8080",
            "127.9.9.9:0",
            "[::1]:8080",
            "::1",
            "localhost:8080",
            "LOCALHOST:1",
        ] {
            assert!(listen_is_loopback(listen), "{listen}");
        }
        for listen in [
            "0.0.0.0:8080",
            "[::]:8080",
            "192.168.1.2:8080",
            "::",
            "example.com:80",
        ] {
            assert!(!listen_is_loopback(listen), "{listen}");
        }
    }

    #[test]
    fn http_urls_are_recognised() {
        for good in [
            "http://127.0.0.1:8001/v1",
            "https://example.com/v1",
            "http://llm",
            "http://[::1]:8001",
        ] {
            assert!(is_http_url(good), "{good}");
        }
        for bad in [
            "",
            "example.com",
            "http://",
            "http://host:abc/",
            "http://u:p@h/",
            "http://ho st/",
        ] {
            assert!(!is_http_url(bad), "{bad}");
        }
    }
}
