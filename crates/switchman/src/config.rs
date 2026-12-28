use std::path::Path;

use figment::{
    Figment,
    providers::{Env, Format, Serialized, Toml},
};
use serde::{Deserialize, Serialize};

/// Where the router listens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Socket address to listen on.
    pub listen: String,
    /// Trace export.
    pub otel: Otel,
    /// Log output.
    pub log: Log,
    /// Prometheus metrics.
    pub metrics: Metrics,
}

impl Config {
    fn with_defaults() -> Self {
        Self {
            listen: "127.0.0.1:8080".to_string(),
            otel: Otel {
                endpoint: "http://127.0.0.1:4317".to_string(),
            },
            log: Log {
                level: "info".to_string(),
            },
            metrics: Metrics {
                enabled: true,
                path: "/metrics".to_string(),
            },
        }
    }
}

/// OpenTelemetry export settings. `SWITCHMAN_OTEL__ENDPOINT` sets the
/// endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Otel {
    /// OTLP endpoint for traces.
    pub endpoint: String,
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
        Self::with_defaults()
    }
}

impl Log {
    fn with_defaults() -> Self {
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
        Self::with_defaults()
    }
}

impl Metrics {
    fn with_defaults() -> Self {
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

/// Rejects settings that parse but cannot be used, so they fail at startup
/// rather than at the first request.
fn validate(config: Config) -> Result<Config, Box<figment::Error>> {
    if config.log.level.parse::<tracing::Level>().is_err() {
        return Err(figment::Error::from(format!(
            "log.level: not error, warn, info, debug or trace: {}",
            config.log.level
        ))
        .into());
    }
    if let Err(reason) = usable_metrics_path(&config.metrics.path) {
        return Err(figment::Error::from(format!(
            "metrics.path: {reason}: {}",
            config.metrics.path
        ))
        .into());
    }
    Ok(config)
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
mod tests {
    use std::path::PathBuf;
    use std::sync::Mutex;

    use super::*;

    /// Serializes tests that read or write `SWITCHMAN_*`, since the process
    /// environment is global to the test binary.
    static ENV: Mutex<()> = Mutex::new(());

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
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("SWITCHMAN_LISTEN", "0.0.0.0:9000") };
        let config = load(None).expect("env resolves");
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("SWITCHMAN_LISTEN") };
        assert_eq!(config.listen, "0.0.0.0:9000");
        assert_eq!(config.otel, Config::with_defaults().otel);
    }

    #[test]
    fn nested_variable_sets_a_section() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("SWITCHMAN_OTEL__ENDPOINT", "http://otel:4317") };
        let config = load(None).expect("nested env resolves");
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("SWITCHMAN_OTEL__ENDPOINT") };
        assert_eq!(config.otel.endpoint, "http://otel:4317");
        assert_eq!(config.listen, Config::with_defaults().listen);
    }

    #[test]
    fn config_path_variable_is_not_a_setting() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("SWITCHMAN_CONFIG", "/nonexistent/switchman.toml") };
        let config = load(None);
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("SWITCHMAN_CONFIG") };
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

    #[test]
    fn minimal_file_keeps_other_defaults() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let path = config_file("minimal.toml", "listen = \"0.0.0.0:9000\"\n");
        let config = load(Some(path.as_path()));
        std::fs::remove_file(&path).ok();
        let config = config.expect("file resolves");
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
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let path = config_file("typo.toml", "listn = \"0.0.0.0:9000\"\n");
        let result = load(Some(path.as_path()));
        std::fs::remove_file(&path).ok();
        let err = result.unwrap_err().to_string();
        assert!(err.contains("listn") && err.contains("typo.toml"), "{err}");
    }

    #[test]
    fn unknown_key_in_the_environment_is_an_error() {
        let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: no other test touches the environment while the lock is held.
        unsafe { std::env::set_var("SWITCHMAN_LISTN", "0.0.0.0:9000") };
        let result = load(None);
        // SAFETY: same lock, same guarantee.
        unsafe { std::env::remove_var("SWITCHMAN_LISTN") };
        let err = result.unwrap_err().to_string();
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
        ] {
            let _guard = ENV.lock().unwrap_or_else(|e| e.into_inner());
            // SAFETY: no other test touches the environment while the lock is held.
            unsafe { std::env::set_var(key, value) };
            let err = load(None).unwrap_err();
            // SAFETY: same lock, same guarantee.
            unsafe { std::env::remove_var(key) };
            let err = err.to_string();
            assert!(
                err.contains(expected) && err.contains(value),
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
}
