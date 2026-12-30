//! Checks that a wrapper binary exits on failure while its caller keeps stdin
//! open, as the engine does while it waits for a reply.

use std::io::{Read, Write};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// A delegate command that can't be spawned.
// qual:test_helper
pub const MISSING_DELEGATE: &str = "/nonexistent/luchta-delegate";

/// Generous for a loaded machine; a binary that exits does so in milliseconds.
const EXIT_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A `resolveTask` frame for a `build` task in a package with a `build` script.
// qual:test_helper
pub fn resolve_frame() -> Value {
    json!({
        "type": "resolveTask",
        "id": "resolve",
        "name": "build",
        "command": "build",
        "package": "app",
        "scripts": ["build"],
        "inputs": [],
        "mode": "run",
    })
}

/// A `run` frame for a `build` task.
// qual:test_helper
pub fn run_frame() -> Value {
    json!({"type": "run", "id": "run", "command": "build", "cwd": null, "env": {}})
}

/// Starts `command`, sends `request` and leaves stdin open. Asserts that the
/// process exits unsuccessfully by itself and that its stderr contains every
/// string in `expected_stderr`. A process still running after the deadline is
/// killed, so a regression fails the test instead of hanging the suite.
// qual:test_helper
// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a failure"
pub fn assert_fails_with_stdin_open(
    command: &mut Command,
    request: &Value,
    expected_stderr: &[&str],
) {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn wrapper");
    let mut stdin = child.stdin.take().expect("wrapper stdin");
    writeln!(stdin, "{request}").expect("write request to wrapper");
    let stderr = read_stderr(&mut child);

    let status = wait_for_exit(&mut child);
    let stderr = stderr
        .recv_timeout(EXIT_TIMEOUT)
        .expect("read wrapper stderr");
    // Only now: closing stdin earlier would let the old hang resolve itself.
    drop(stdin);

    let status = status.unwrap_or_else(|| {
        panic!("still running after {EXIT_TIMEOUT:?} with stdin open; stderr: {stderr}")
    });
    assert!(!status.success(), "expected a failure; stderr: {stderr}");
    for expected in expected_stderr {
        assert!(
            stderr.contains(expected),
            "stderr lacks {expected:?}: {stderr}"
        );
    }
}

fn read_stderr(child: &mut Child) -> mpsc::Receiver<String> {
    let mut pipe = child.stderr.take().expect("wrapper stderr");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut stderr = String::new();
        let _ = pipe.read_to_string(&mut stderr);
        let _ = tx.send(stderr);
    });
    rx
}

/// The exit status, or `None` if the child had to be killed at the deadline.
// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a failure"
fn wait_for_exit(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + EXIT_TIMEOUT;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("poll wrapper") {
            return Some(status);
        }
        thread::sleep(EXIT_POLL_INTERVAL);
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}
