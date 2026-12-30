//! Shared fixtures for exercising the subtask frames (`spawnSubtasks`,
//! `runSubtask`, `subtaskDone`, and version 2's `runHeld`, `runReady` and
//! `resumeRun`) through a worker or a middleware chain.
//!
//! The delegate is a small Python worker: when its run request offers
//! subtasks it asks for two of them, waits for a `runSubtask` grant for each,
//! reports `subtaskDone` per grant (echoing its token) and finishes the parent
//! once both are done.
//! Without the offer it finishes the run immediately. A run whose command is
//! [`HELD_COMMAND`] goes through a version 2 hold instead: the delegate sends
//! `runHeld` and `runReady`, and finishes the run on `resumeRun`.
//! Middleware tests put it behind the binary under test and drive the exchange
//! with [`run_subtask_exchange`] or [`assert_middleware_forwards_subtasks`].

use serde_json::{json, Value};

mod running_worker;

use running_worker::RunningWorker;

/// Id of the parent run every exchange uses.
pub const PARENT_ID: &str = "parent";

/// Command of a run the delegate holds until it gets `resumeRun`.
pub const HELD_COMMAND: &str = "held";

const SUBTASK_DELEGATE: &str = r#"
import json, sys

pending = {}
held = set()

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
        if msg["command"] == "held" and offer >= 2:
            held.add(msg["id"])
            emit({"type": "runHeld", "id": msg["id"]})
            emit({"type": "runReady", "id": msg["id"]})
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
    elif kind == "resumeRun":
        if msg["id"] not in held:
            sys.stderr.write("unexpected resume: " + line + "\n")
            sys.stderr.flush()
            continue
        held.discard(msg["id"])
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

/// The `run` frame for the parent job, with version 1 subtasks offered.
pub fn parent_run_frame() -> Value {
    run_frame("parent", 1)
}

/// The `run` frame for a run the delegate holds, offered at version 2.
pub fn held_run_frame() -> Value {
    run_frame(HELD_COMMAND, 2)
}

fn run_frame(command: &str, offer: u32) -> Value {
    json!({
        "type": "run",
        "id": PARENT_ID,
        "command": command,
        "cwd": null,
        "env": {},
        "subtasks": offer,
    })
}

/// The `resumeRun` frame for the parent job.
pub fn resume_run_frame() -> Value {
    json!({"type": "resumeRun", "id": PARENT_ID})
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
pub fn run_subtask_exchange(program: &str, args: &[String]) -> SubtaskExchange {
    let mut worker = RunningWorker::start(program, args);
    worker.send(&parent_run_frame());
    let spawn = worker.wait_for("spawnSubtasks");
    let mut grants = Vec::new();
    for ((key, weight), grant) in requested_subtasks(&spawn).into_iter().zip(EXCHANGE_GRANTS) {
        worker.send(&run_subtask_frame(&key, weight, grant));
        grants.push((key, grant));
    }
    worker.wait_for("done");
    worker.into_exchange(grants)
}

/// Starts `program args...`, sends a run the delegate holds, answers its
/// `runReady` with `resumeRun`, and collects frames until the run's `done`.
fn run_held_exchange(program: &str, args: &[String]) -> SubtaskExchange {
    let mut worker = RunningWorker::start(program, args);
    worker.send(&held_run_frame());
    worker.wait_for("runReady");
    worker.send(&resume_run_frame());
    worker.wait_for("done");
    worker.into_exchange(Vec::new())
}

/// Asserts the exchange shows the full passthrough: one `spawnSubtasks` with
/// protocol version 1, a `subtaskDone` echoing the grant token sent for every
/// requested key, and a successful parent `done`, all for the parent id, with
/// the worker exiting cleanly.
pub fn assert_subtask_passthrough(exchange: &SubtaskExchange) {
    assert_frame_kinds(
        exchange,
        &["spawnSubtasks", "subtaskDone", "subtaskDone", "done"],
    );
    assert_spawn_version_and_grants(exchange);
}

/// Asserts the worker exited cleanly after writing exactly `expected` (leaving
/// out `log` and `progress`), all for the parent id, and that `done` reports
/// success.
// qual:allow(complexity, error_handling) reason: "test helper: a panic is how it reports a broken exchange"
fn assert_frame_kinds(exchange: &SubtaskExchange, expected: &[&str]) {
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
        kinds, expected,
        "frames: {:?}; stderr: {}",
        exchange.frames, exchange.stderr
    );
    for frame in &exchange.frames {
        assert_eq!(frame["id"], PARENT_ID, "frame: {frame}");
    }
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

/// Runs a subtask exchange and a held-run exchange through middleware
/// `program`, started as `program <stage_args...> -- <subtask delegate>`, and
/// asserts the grants and `resumeRun` reached the delegate and both runs
/// finished.
// qual:test_helper
pub fn assert_middleware_forwards_subtasks(program: &str, stage_args: &[&str]) {
    let args = stage_args
        .iter()
        .map(|arg| (*arg).to_owned())
        .chain(std::iter::once("--".to_owned()))
        .chain(subtask_delegate_command())
        .collect::<Vec<_>>();
    assert_subtask_passthrough(&run_subtask_exchange(program, &args));
    assert_frame_kinds(
        &run_held_exchange(program, &args),
        &["runHeld", "runReady", "done"],
    );
}
