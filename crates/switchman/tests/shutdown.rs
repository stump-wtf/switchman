//! Runs the built binary, sends it SIGINT or SIGTERM and checks that it
//! shuts down cleanly: exit code 0 and a log line naming the signal.
//!
//! @joestump-agent 12/27/2026 - Added with the SIGTERM fix. `shutdown` only
//!   listened for SIGINT, so `docker stop`, which sends SIGTERM, killed the
//!   process after its grace period instead of letting it drain.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use libc::{SIGINT, SIGTERM};

/// How long the binary gets to log that it is listening, and to exit after
/// the signal. Generous, since CI shares its cores.
const TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn sigterm_drains_and_exits_zero() {
    let (status, stdout, stderr) = shutdown_on(SIGTERM);
    let output = format!("stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(status.code(), Some(0), "{output}");
    assert!(shuts_down_on(&stdout, "SIGTERM"), "{output}");
}

#[test]
fn sigint_drains_and_exits_zero() {
    let (status, stdout, stderr) = shutdown_on(SIGINT);
    let output = format!("stdout:\n{stdout}\nstderr:\n{stderr}");
    assert_eq!(status.code(), Some(0), "{output}");
    assert!(shuts_down_on(&stdout, "SIGINT"), "{output}");
}

/// Starts the binary, waits until it serves, sends `signal` and returns its
/// exit status, stdout and stderr.
fn shutdown_on(signal: libc::c_int) -> (ExitStatus, String, String) {
    let deadline = Instant::now() + TIMEOUT;
    let mut child = Command::new(env!("CARGO_BIN_EXE_switchman"))
        // Nothing inherited: no `SWITCHMAN_*` and no `RUST_LOG`, so the binary
        // serves its defaults on a port of its choosing.
        .env_clear()
        .env("SWITCHMAN_LISTEN", "127.0.0.1:0")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("binary starts");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");

    // Drain stdout as it comes, so the binary never blocks on a full pipe,
    // and hand each line to this thread as it arrives.
    let (lines, next_line) = mpsc::channel();
    let drain = thread::spawn(move || {
        let mut output = String::new();
        for line in BufReader::new(stdout).lines() {
            let line = line.expect("stdout is UTF-8");
            output.push_str(&line);
            output.push('\n');
            // Fails only once this thread has the only receiver; fine.
            let _ = lines.send(line);
        }
        output
    });

    // The binary logs the address it bound, so the port is not guessed here.
    let address = loop {
        let line = match next_line.recv_timeout(until(deadline)) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout) => {
                panic!("switchman never logged that it is listening")
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!(
                    "switchman exited before listening:\n{}",
                    drain.join().expect("drain")
                )
            }
        };
        if let Some(address) = listen_address(&line) {
            break address.to_string();
        }
    };
    // Once the listener answers, the signal handlers are installed too.
    wait_until_serving(&address, deadline);

    // SAFETY: `kill` sends `signal` to the child this test started and still
    // owns, and to nothing else.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);

    let status = wait(&mut child, deadline);
    let stdout = drain.join().expect("drain");
    let mut text = String::new();
    BufReader::new(stderr)
        .read_to_string(&mut text)
        .expect("stderr is UTF-8");
    (status, stdout, text)
}

/// The address in the binary's `listening` line: how a caller that asked for
/// port 0 learns where it listens.
fn listen_address(line: &str) -> Option<&str> {
    line.split("\"listen\":\"").nth(1)?.split('"').next()
}

/// Waits until `GET /healthz` on `address` answers 200.
fn wait_until_serving(address: &str, deadline: Instant) {
    while Instant::now() < deadline {
        if let Ok(mut stream) = TcpStream::connect(address) {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut response = String::new();
            if stream
                .write_all(b"GET /healthz HTTP/1.1\r\nHost: switchman\r\nConnection: close\r\n\r\n")
                .is_ok()
                && stream.read_to_string(&mut response).is_ok()
                && response.starts_with("HTTP/1.1 200")
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("switchman never answered on {address}");
}

/// Waits for the child to exit before `deadline`, and kills it if it does not
/// so that the failure is a message rather than a hang.
fn wait(child: &mut Child, deadline: Instant) -> ExitStatus {
    loop {
        match child.try_wait().expect("child is ours") {
            Some(status) => return status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("switchman did not exit within {TIMEOUT:?} of the signal");
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// Whether `output` has the `shutting down` line naming `signal`.
fn shuts_down_on(output: &str, signal: &str) -> bool {
    let needle = format!("\"signal\":\"{signal}\"");
    output
        .lines()
        .any(|line| line.contains("\"message\":\"shutting down\"") && line.contains(&needle))
}

/// Time left until `deadline`.
fn until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}
