//! Runs the built binary for the `--check-config` scenarios of SPEC-0006.
//!
//! @joestump-agent 12/25/2026 - Added; the exit codes and streams were
//!   specified but only checked by hand.
//! @joestump 12/28/2026 - Added the secret masking and backend fault
//!   scenarios.
//! @joestump 12/29/2026 - A non-loopback bind without a token still prints:
//!   the rule belongs to the server, not to configuration (#20).
//! @review-agent 12/30/2026 - Assert the empty token here prints no token at
//!   all, because it read as a set one.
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

/// The loopback rule is the server's (SPEC-0001 "Authentication"), so
/// `--check-config` prints a configuration the server would refuse to serve.
#[test]
fn a_lan_bind_without_a_token_still_prints_under_check_config() {
    let out = switchman(
        &["--check-config"],
        &[
            ("SWITCHMAN_LISTEN", "0.0.0.0:9000"),
            ("SWITCHMAN_AUTH__TOKEN", ""),
        ],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(stdout.contains("listen = \"0.0.0.0:9000\""), "{stdout}");
    assert!(stdout.contains("[auth]"), "{stdout}");
    assert!(
        !stdout.contains("token ="),
        "an empty token is no token: {stdout}"
    );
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

/// A temp file, named for the test, that the test removes itself. Tests in
/// one binary share a process ID, so the name has to tell them apart.
fn with_config(name: &str, text: &str, run: impl FnOnce(&str)) {
    let path = std::env::temp_dir().join(format!("switchman-check-{name}-{}", std::process::id()));
    std::fs::write(&path, text).expect("temp file is writable");
    run(path.to_str().expect("path is utf-8"));
    std::fs::remove_file(&path).ok();
}

#[test]
fn a_token_prints_a_placeholder_and_never_the_value() {
    let out = switchman(
        &["--check-config"],
        &[("SWITCHMAN_AUTH__TOKEN", "123456789012345678901")],
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success());
    assert!(stdout.contains("token = \"<set>\""), "{stdout}");
    assert!(!stdout.contains("123456789012345678901"), "{stdout}");
}

#[test]
fn a_backend_key_prints_a_placeholder_and_never_the_value() {
    with_config(
        "backend-key",
        "[[backends]]\nname = \"gpu-0\"\nurl = \"http://127.0.0.1:8001/v1\"\n\
         api_key = \"backend-s3cret\"\nmodels = [{ name = \"qwen\" }]\n",
        |path| {
            let out = switchman(&["--config", path, "--check-config"], &[]);
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("api_key = \"<set>\""), "{stdout}");
            assert!(!stdout.contains("backend-s3cret"), "{stdout}");
        },
    );
}

#[test]
fn a_backend_fault_names_the_backend_on_stderr() {
    with_config(
        "backend-fault",
        "[[backends]]\nname = \"gpu-0\"\nurl = \"not a url\"\nmodels = [{ name = \"qwen\" }]\n",
        |path| {
            let out = switchman(&["--config", path, "--check-config"], &[]);
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success());
            assert!(out.stdout.is_empty());
            assert!(
                stderr.contains("backends[gpu-0]") && stderr.contains("not a url"),
                "{stderr}"
            );
        },
    );
}
