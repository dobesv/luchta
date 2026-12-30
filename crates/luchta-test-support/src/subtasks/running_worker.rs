//! A worker process driven one frame at a time.

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::SubtaskExchange;

const FRAME_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// A started worker, its open stdin and the frames read from it so far.
pub(super) struct RunningWorker {
    guard: WorkerGuard,
    stdin: ChildStdin,
    frames_rx: mpsc::Receiver<Value>,
    frames: Vec<Value>,
}

impl RunningWorker {
    // qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
    pub(super) fn start(program: &str, args: &[String]) -> Self {
        let mut guard = WorkerGuard {
            child: spawn_worker(program, args),
            armed: true,
        };
        Self {
            stdin: guard.child.stdin.take().expect("worker stdin"),
            frames_rx: read_frames(&mut guard.child),
            frames: Vec::new(),
            guard,
        }
    }

    pub(super) fn send(&mut self, frame: &Value) {
        write_frame(&mut self.stdin, frame);
    }

    /// Reads frames up to and including the next one of `kind`.
    pub(super) fn wait_for(&mut self, kind: &str) -> Value {
        wait_for_frame(&self.frames_rx, &mut self.frames, kind)
    }

    /// Closes stdin and waits for the worker to exit.
    pub(super) fn into_exchange(self, grants: Vec<(String, u64)>) -> SubtaskExchange {
        drop(self.stdin);
        let (success, stderr) = finish_worker(self.guard);
        SubtaskExchange {
            frames: self.frames,
            grants,
            success,
            stderr,
        }
    }
}

// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
fn spawn_worker(program: &str, args: &[String]) -> Child {
    Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn {program}: {error}"))
}

fn read_frames(child: &mut Child) -> mpsc::Receiver<Value> {
    let stdout = child.stdout.take().expect("worker stdout");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if tx.send(frame).is_err() {
                break;
            }
        }
    });
    rx
}

fn write_frame(stdin: &mut ChildStdin, frame: &Value) {
    writeln!(stdin, "{frame}").expect("write frame to worker");
    stdin.flush().expect("flush worker stdin");
}

// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
fn wait_for_frame(rx: &mpsc::Receiver<Value>, frames: &mut Vec<Value>, kind: &str) -> Value {
    let deadline = Instant::now() + FRAME_TIMEOUT;
    loop {
        // Checked before receiving: `recv_timeout` with no time left still
        // returns a queued frame, so a worker that keeps writing other frames
        // would otherwise never hit the deadline.
        let frame = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
            .and_then(|remaining| rx.recv_timeout(remaining).ok())
            .unwrap_or_else(|| panic!("timed out waiting for {kind}; frames so far: {frames:?}"));
        frames.push(frame.clone());
        if frame["type"] == kind {
            return frame;
        }
    }
}

/// Owns the worker process for the length of an exchange: if a frame wait
/// panics, dropping the guard kills and reaps the worker instead of leaking it.
struct WorkerGuard {
    child: Child,
    armed: bool,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
fn finish_worker(mut worker: WorkerGuard) -> (bool, String) {
    let child = &mut worker.child;
    let deadline = Instant::now() + FRAME_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().expect("poll worker") {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            break child.wait().expect("wait for killed worker");
        }
        thread::sleep(EXIT_POLL_INTERVAL);
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = std::io::Read::read_to_string(&mut pipe, &mut stderr);
    }
    // Reaped above, so the guard has nothing left to clean up.
    worker.armed = false;
    (status.success(), stderr)
}
