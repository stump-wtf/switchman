//! Runs the built binary for the `--check-config` scenarios of SPEC-0006.
//!
//! @joestump-agent 12/25/2026 - Added; the exit codes and streams were
//!   specified but only checked by hand.
use std::process::{Command, Output};

/// Runs `switchman` with no inherited `SWITCHMAN_*` variables.
fn switchman(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_switchman"));
    command.args(args).env_clear().envs(env.iter().copied());
    command.output().expect("binary runs")
}

#[test]
fn valid_configuration_prints_toml_and_exits_zero() {
    let out = switchman(&["--check-config"], &[("SWITCHMAN_LISTEN", "0.0.0.0:9000")]);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(stdout.contains("listen = \"0.0.0.0:9000\""), "{stdout}");
    assert!(stdout.contains("[otel]"), "{stdout}");
    assert!(out.stderr.is_empty());
}

#[test]
fn unknown_key_goes_to_stderr_and_exits_non_zero() {
    let out = switchman(&["--check-config"], &[("SWITCHMAN_LISTN", "x")]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(stderr.contains("invalid configuration"), "{stderr}");
    assert!(stderr.contains("listn"), "{stderr}");
}

#[test]
fn missing_named_file_exits_non_zero_and_names_it() {
    let missing = "/nonexistent/switchman.toml";
    for out in [
        switchman(&["--config", missing], &[]),
        switchman(&[], &[("SWITCHMAN_CONFIG", missing)]),
    ] {
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains(missing));
    }
}
