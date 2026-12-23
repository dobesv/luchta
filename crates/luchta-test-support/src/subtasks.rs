//! Shared fixtures for exercising the subtask frames (`spawnSubtasks`,
//! `runSubtask`, `subtaskDone`) through a worker or a middleware chain.
//!
//! The delegate is a small Python worker: when its run request offers
//! subtasks it asks for two of them, waits for a `runSubtask` grant for each,
//! reports `subtaskDone` per grant (echoing its token) and finishes the parent
//! once both are done.
//! Without the offer it finishes the run immediately. Middleware tests put it
//! behind the binary under test and drive the exchange with
//! [`run_subtask_exchange`].

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Id of the parent run every exchange uses.
pub const PARENT_ID: &str = "parent";

const FRAME_TIMEOUT: Duration = Duration::from_secs(20);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(20);

const SUBTASK_DELEGATE: &str = r#"
import json, sys

pending = {}

def emit(frame):
    sys.stdout.write(json.dumps(frame) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    kind = msg.get("type")
    if kind == "run":
        offer = msg.get("subtasks")
        offered = isinstance(offer, int) and not isinstance(offer, bool) and offer >= 1
        if not offered:
            emit({"type": "done", "id": msg["id"], "exitCode": 0})
            continue
        pending[msg["id"]] = {"a", "b"}
        emit({"type": "spawnSubtasks", "id": msg["id"], "version": 1,
              "subtasks": [{"key": "a", "weight": 1}, {"key": "b", "weight": 2}]})
    elif kind == "runSubtask":
        keys = pending.get(msg["id"])
        if keys is None or msg["key"] not in keys:
            sys.stderr.write("unexpected grant: " + line + "\n")
            sys.stderr.flush()
            continue
        keys.discard(msg["key"])
        emit({"type": "subtaskDone", "id": msg["id"], "key": msg["key"],
              "grant": msg["grant"]})
        if not keys:
            del pending[msg["id"]]
            emit({"type": "done", "id": msg["id"], "exitCode": 0})
    elif kind == "resolveTask":
        emit({"type": "resolved", "id": msg["id"], "result": {"decision": "accept"}})
"#;

/// Command line that starts the subtask-aware delegate worker.
// qual:test_helper
pub fn subtask_delegate_command() -> Vec<String> {
    vec![
        "python3".to_owned(),
        "-u".to_owned(),
        "-c".to_owned(),
        SUBTASK_DELEGATE.to_owned(),
    ]
}

/// Command line for a delegate that answers every `run` with a `done` whose
/// exit code is the request's `subtasks` offer (`0` when omitted), so a test
/// can see which offer a forwarder passed on.
// qual:test_helper
pub fn offer_echo_delegate_command() -> Vec<String> {
    vec![
        "sh".to_owned(),
        "-c".to_owned(),
        r#"while IFS= read -r line; do
  id=${line#*'"id":"'}
  id=${id%%'"'*}
  offer=${line##*'"subtasks":'}
  offer=${offer%%[!0-9]*}
  printf '{"type":"done","id":"%s","exitCode":%s}\n' "$id" "${offer:-0}"
done
"#
        .to_owned(),
    ]
}

/// The `run` frame for the parent job, with subtasks offered.
pub fn parent_run_frame() -> Value {
    json!({
        "type": "run",
        "id": PARENT_ID,
        "command": "parent",
        "cwd": null,
        "env": {},
        "subtasks": 1,
    })
}

/// The `runSubtask` grant frame for one key of the parent job.
pub fn run_subtask_frame(key: &str, weight: u64, grant: u64) -> Value {
    json!({"type": "runSubtask", "id": PARENT_ID, "key": key, "weight": weight, "grant": grant})
}

/// Grant tokens the exchange hands out, in request order. The first is the
/// largest token the protocol allows, so a wrapper that narrows or re-encodes
/// it as a float shows up as a mismatch.
const EXCHANGE_GRANTS: [u64; 2] = [(1 << 53) - 1, 7];

/// What a worker process wrote while handling one parent job with subtasks.
#[derive(Debug)]
pub struct SubtaskExchange {
    /// Every JSON frame read from the worker's stdout, in order.
    pub frames: Vec<Value>,
    /// The `(key, grant)` pairs sent to the worker, in order.
    pub grants: Vec<(String, u64)>,
    /// Whether the worker process exited successfully after stdin closed.
    pub success: bool,
    /// The worker's stderr, for failure messages.
    pub stderr: String,
}

/// Starts `program args...`, sends a subtask-offering parent run, grants every
/// subtask the worker asks for, and collects frames until the parent's `done`.
///
/// Panics if a frame does not arrive within the timeout, so a middleware that
/// drops a grant fails the test instead of hanging it.
// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
pub fn run_subtask_exchange(program: &str, args: &[String]) -> SubtaskExchange {
    let mut worker = WorkerGuard {
        child: spawn_worker(program, args),
        armed: true,
    };
    let mut stdin = worker.child.stdin.take().expect("worker stdin");
    let frames_rx = read_frames(&mut worker.child);

    write_frame(&mut stdin, &parent_run_frame());
    let mut frames = Vec::new();
    let spawn = wait_for_frame(&frames_rx, &mut frames, "spawnSubtasks");
    let mut grants = Vec::new();
    for ((key, weight), grant) in requested_subtasks(&spawn).into_iter().zip(EXCHANGE_GRANTS) {
        write_frame(&mut stdin, &run_subtask_frame(&key, weight, grant));
        grants.push((key, grant));
    }
    wait_for_frame(&frames_rx, &mut frames, "done");
    drop(stdin);

    let (success, stderr) = finish_worker(worker);
    SubtaskExchange {
        frames,
        grants,
        success,
        stderr,
    }
}

/// Asserts the exchange shows the full passthrough: one `spawnSubtasks` with
/// protocol version 1, a `subtaskDone` echoing the grant token sent for every
/// requested key, and a successful parent `done`, all for the parent id, with
/// the worker exiting cleanly.
// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
pub fn assert_subtask_passthrough(exchange: &SubtaskExchange) {
    assert!(
        exchange.success,
        "worker should exit successfully; frames: {:?}; stderr: {}",
        exchange.frames, exchange.stderr
    );
    let kinds = exchange
        .frames
        .iter()
        .filter(|frame| frame["type"] != "progress" && frame["type"] != "log")
        .map(|frame| frame["type"].as_str().unwrap_or_default().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        ["spawnSubtasks", "subtaskDone", "subtaskDone", "done"],
        "frames: {:?}; stderr: {}",
        exchange.frames,
        exchange.stderr
    );
    for frame in &exchange.frames {
        assert_eq!(frame["id"], PARENT_ID, "frame: {frame}");
    }
    assert_spawn_version_and_grants(exchange);
    let done = exchange.frames.last().expect("done frame");
    assert_eq!(done["exitCode"], 0, "stderr: {}", exchange.stderr);
}

fn assert_spawn_version_and_grants(exchange: &SubtaskExchange) {
    let spawn = exchange
        .frames
        .iter()
        .find(|frame| frame["type"] == "spawnSubtasks")
        .expect("spawnSubtasks frame");
    assert_eq!(spawn["version"], 1, "spawn: {spawn}");
    let echoed = exchange
        .frames
        .iter()
        .filter(|frame| frame["type"] == "subtaskDone")
        .map(|frame| {
            let key = frame["key"].as_str().expect("subtaskDone key").to_owned();
            (key, frame["grant"].as_u64().expect("subtaskDone grant"))
        })
        .collect::<Vec<_>>();
    assert_eq!(echoed, exchange.grants, "frames: {:?}", exchange.frames);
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

fn requested_subtasks(spawn: &Value) -> Vec<(String, u64)> {
    spawn["subtasks"]
        .as_array()
        .expect("spawnSubtasks carries a subtasks array")
        .iter()
        .map(|spec| {
            (
                spec["key"].as_str().expect("subtask key").to_owned(),
                spec["weight"].as_u64().expect("subtask weight"),
            )
        })
        .collect()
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

/// Runs the full exchange through middleware `program`, started as
/// `program <stage_args...> -- <subtask delegate>`, and asserts the grants
/// reached the delegate and the parent finished.
// qual:test_helper
pub fn assert_middleware_forwards_subtasks(program: &str, stage_args: &[&str]) {
    let args = stage_args
        .iter()
        .map(|arg| (*arg).to_owned())
        .chain(std::iter::once("--".to_owned()))
        .chain(subtask_delegate_command())
        .collect::<Vec<_>>();
    assert_subtask_passthrough(&run_subtask_exchange(program, &args));
}
