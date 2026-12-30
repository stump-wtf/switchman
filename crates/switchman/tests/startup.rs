//! Runs the built binary for the rule the server checks before it listens:
//! a non-loopback bind with no token is refused (SPEC-0001 "Authentication").
//!
//! @joestump 12/29/2026 - Added for issue #20.
//! @review-agent 12/30/2026 - Cover `SWITCHMAN_AUTH__TOKEN=` as well: an
//!   empty token is no token, and before the config read it as unset it
//!   skipped this refusal and served 0.0.0.0 with an empty bearer token.
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// How long the binary gets to refuse, or to log that it is listening.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Starts switchman on a non-loopback port with `env` added, and returns
/// its exit status, stdout and stderr once it exits or the bound passes.
fn refused_or_killed(env: &[(&str, &str)]) -> (std::process::ExitStatus, String, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_switchman"));
    command.env_clear().env("SWITCHMAN_LISTEN", "0.0.0.0:0");
    for (name, value) in env {
        command.env(name, value);
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary starts");
    // Bounded: a binary that served instead of refusing never exits.
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        match child.try_wait().expect("child is ours") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("switchman served 0.0.0.0:0 without a token instead of refusing");
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr is piped")
        .read_to_string(&mut stderr)
        .expect("stderr is UTF-8");
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .expect("stdout is piped")
        .read_to_string(&mut stdout)
        .expect("stdout is UTF-8");
    (status, stdout, stderr)
}

#[test]
fn a_lan_bind_without_a_token_is_refused_at_startup() {
    let (status, stdout, stderr) = refused_or_killed(&[]);
    assert!(!status.success(), "{stderr}");
    assert!(
        stdout.is_empty(),
        "nothing is logged before the refusal: {stdout}"
    );
    assert!(
        stderr.lines().count() == 1
            && stderr.contains("0.0.0.0:0")
            && stderr.contains("auth.token")
            && stderr.contains("loopback"),
        "{stderr}"
    );
}

#[test]
fn a_lan_bind_with_an_empty_token_is_refused_at_startup() {
    let (status, stdout, stderr) = refused_or_killed(&[("SWITCHMAN_AUTH__TOKEN", "")]);
    assert!(!status.success(), "{stderr}");
    assert!(
        stdout.is_empty(),
        "nothing is logged before the refusal: {stdout}"
    );
    assert!(
        stderr.lines().count() == 1
            && stderr.contains("0.0.0.0:0")
            && stderr.contains("auth.token")
            && stderr.contains("loopback"),
        "{stderr}"
    );
}

#[test]
fn a_loopback_bind_without_a_token_serves() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_switchman"))
        .env_clear()
        .env("SWITCHMAN_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary starts");
    let stdout = child.stdout.take().expect("stdout is piped");
    let deadline = Instant::now() + TIMEOUT;
    let mut lines = BufReader::new(stdout).lines();
    let listening = loop {
        match lines.next() {
            Some(Ok(line)) if line.contains("\"message\":\"listening\"") => break line,
            Some(Ok(_)) if Instant::now() < deadline => continue,
            _ => {
                let mut stderr = String::new();
                let _ = child
                    .stderr
                    .take()
                    .map(|mut e| e.read_to_string(&mut stderr));
                let _ = child.kill();
                panic!("switchman never listened: {stderr}")
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    assert!(listening.contains("127.0.0.1"), "{listening}");
}
