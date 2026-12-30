// The delegate is a Python script and one test starts it through a symlink.
#![cfg(unix)]

//! Runs that arrive while the delegate drains: the watcher gives their weight
//! back (`runHeld`), offers to start them once the replacement is up
//! (`runReady`) and starts them on `resumeRun`.
//!
//! The tests feed a real [`MessageRouter`] events and read what it writes one
//! frame at a time, so each step waits for the previous one to have happened.

use std::io::ErrorKind;
use std::time::Duration;

use luchta_worker::{
    ProxyError, ResolveMode, ResolveResult, ResolveTask, RunSubtask, WorkerMessage, WorkerRequest,
    WorkerResponse,
};
use luchta_worker_watcher::router::{MessageRouter, RouterEvent};
use tokio::io::{duplex, AsyncBufReadExt, AsyncReadExt, BufReader, DuplexStream, Lines};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

/// Far above what a step takes, so only a lost frame runs into it.
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

/// Shutdown with nothing in flight must not wait for the watcher's 3 s grace.
const PROMPT_EXIT: Duration = Duration::from_millis(2500);

/// A delegate whose runs do what their command says:
///
/// - `block`: stay in flight until a `runSubtask` for the run arrives. Key
///   `crash` makes the delegate exit instead of finishing the run.
/// - `crash`: exit without answering.
/// - `hold`: go through a hold of its own, as a nested watcher would.
/// - `spawn`: start a child that connects to the Unix socket named by the run's
///   id, see [`DelegateChild`], and stay in flight like `block`.
/// - `offer`: exit with the subtask version the run was offered.
const DELEGATE: &str = r#"
import json, subprocess, sys

# Says hello, then lives until the test closes its end.
CHILD = """
import socket, sys
test = socket.socket(socket.AF_UNIX)
test.connect(sys.argv[1])
test.sendall(b"!")
test.recv(1)
"""

def emit(kind, job, **fields):
    sys.stdout.write(json.dumps({"type": kind, "id": job, **fields}) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    kind, job = msg["type"], msg["id"]
    if kind == "resolveTask":
        emit("resolved", job, result={"decision": "accept"})
    elif kind == "resumeRun" or (kind == "runSubtask" and msg["key"] != "crash"):
        emit("done", job, exitCode=0)
    elif kind == "runSubtask" or msg["command"] == "crash":
        sys.exit(1)
    elif msg["command"] == "hold":
        emit("runHeld", job)
        emit("runReady", job)
    elif msg["command"] == "spawn":
        null = subprocess.DEVNULL
        subprocess.Popen([sys.executable, "-c", CHILD, job], stdin=null, stdout=null, stderr=null)
    elif msg["command"] == "offer":
        emit("done", job, exitCode=msg.get("subtasks", 0))
"#;

fn delegate_command() -> Vec<String> {
    ["python3", "-u", "-c", DELEGATE]
        .map(str::to_owned)
        .to_vec()
}

struct Watcher {
    events: mpsc::Sender<RouterEvent>,
    router: JoinHandle<Result<(), ProxyError>>,
    output: Lines<BufReader<DuplexStream>>,
}

impl Watcher {
    async fn start() -> Self {
        Self::start_with(delegate_command(), 16 * 1024).await
    }

    /// The router's writes wait once `output_buffer` bytes are unread.
    async fn start_with(command: Vec<String>, output_buffer: usize) -> Self {
        let (writer, reader) = duplex(output_buffer);
        let (events, events_rx) = mpsc::channel(128);
        let router = MessageRouter::new(command, events.clone(), Box::new(writer))
            .await
            .expect("create router");
        Self {
            events,
            router: tokio::spawn(router.run(events_rx)),
            output: BufReader::new(reader).lines(),
        }
    }

    /// A watcher whose generation 0 is draining because `old` is still
    /// running on it.
    async fn draining() -> Self {
        let watcher = Self::start().await;
        watcher.begin_drain("old").await;
        watcher
    }

    /// Keeps the current generation busy with `id`, then changes a file.
    async fn begin_drain(&self, id: &str) {
        self.send(run(id, "block", None)).await;
        self.event(RouterEvent::FileChanged).await;
    }

    /// Finishes the blocked run `id`, which ends the drain it was causing.
    async fn finish_drain(&mut self, id: &str) {
        self.finish_blocked(id).await;
    }

    async fn finish_blocked(&mut self, id: &str) {
        self.grant(id, "go").await;
        self.expect_frame(WorkerResponse::done(id, 0)).await;
    }

    async fn grant(&self, id: &str, key: &str) {
        self.send(WorkerMessage::RunSubtask(RunSubtask::new(id, key, 1, 1)))
            .await;
    }

    /// Sends a run that can be held and expects it to be.
    async fn hold(&mut self, id: &str, command: &str) {
        self.send(run(id, command, Some(2))).await;
        self.expect_frame(WorkerResponse::run_held(id)).await;
    }

    async fn resume(&self, id: &str) {
        self.send(WorkerMessage::ResumeRun { id: id.to_owned() })
            .await;
    }

    async fn send(&self, message: WorkerMessage) {
        self.event(RouterEvent::Inbound(message)).await;
    }

    async fn event(&self, event: RouterEvent) {
        self.events.send(event).await.expect("router is running");
    }

    async fn next_frame(&mut self) -> Option<WorkerResponse> {
        tokio::time::timeout(STEP_TIMEOUT, self.output.next_line())
            .await
            .expect("a frame or the end of output before the step timeout")
            .expect("read router output")
            .map(|line| serde_json::from_str(&line).expect("router writes responses"))
    }

    async fn expect_frame(&mut self, expected: WorkerResponse) {
        assert_eq!(self.next_frame().await, Some(expected));
    }

    /// Closes stdin, then expects `rest` and nothing more.
    async fn shut_down(mut self, rest: &[WorkerResponse]) {
        self.event(RouterEvent::ShutdownAll).await;
        for response in rest {
            self.expect_frame(response.clone()).await;
        }
        self.stop(PROMPT_EXIT).await.expect("router ok");
    }

    /// Waits for the router to stop on its own without writing anything else.
    async fn stop(mut self, limit: Duration) -> Result<(), ProxyError> {
        let result = tokio::time::timeout(limit, self.router)
            .await
            .expect("router stops in time")
            .expect("router doesn't panic");
        let rest = self.output.next_line().await.expect("read router output");
        assert_eq!(rest, None, "nothing may follow the last expected frame");
        result
    }

    /// Breaks the router's stdout, sends `event` and expects the router to
    /// stop because it couldn't write.
    async fn fail_to_write_after(self, event: RouterEvent) {
        drop(self.output);
        self.events.send(event).await.expect("router is running");
        let error = tokio::time::timeout(STEP_TIMEOUT, self.router)
            .await
            .expect("router stops in time")
            .expect("router doesn't panic")
            .expect_err("stdout is broken");
        assert!(
            matches!(&error, ProxyError::Io(io) if io.kind() == ErrorKind::BrokenPipe),
            "{error:?}"
        );
    }
}

/// The socket a child started by a `spawn` run connects to.
///
/// The child itself connects and says so, and nothing else holds its end, so
/// the connection closes exactly when the child is gone. It outlives a kill
/// that reaches only the delegate, but not the test.
struct DelegateChild {
    dir: tempfile::TempDir,
    listener: UnixListener,
}

impl DelegateChild {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let listener = UnixListener::bind(dir.path().join("child")).expect("bind socket");
        Self { dir, listener }
    }

    /// Id for the `spawn` run.
    fn run_id(&self) -> String {
        self.dir.path().join("child").to_string_lossy().into_owned()
    }

    async fn wait_until_running(&self) -> UnixStream {
        tokio::time::timeout(STEP_TIMEOUT, async {
            let (mut child, _) = self.listener.accept().await.expect("accept child");
            assert_eq!(child.read_u8().await.expect("read hello"), b'!');
            child
        })
        .await
        .expect("the child starts")
    }
}

async fn wait_until_gone(mut child: UnixStream) {
    let read = tokio::time::timeout(STEP_TIMEOUT, child.read(&mut [0; 1]))
        .await
        .expect("the child is stopped with the delegate")
        .expect("read from child");
    assert_eq!(read, 0, "the child only says hello");
}

/// A watcher draining generation 0, whose delegate has a running child.
async fn draining_with_child() -> (Watcher, UnixStream) {
    let socket = DelegateChild::new();
    let watcher = Watcher::start().await;
    watcher.send(run(&socket.run_id(), "spawn", None)).await;
    let child = socket.wait_until_running().await;
    watcher.event(RouterEvent::FileChanged).await;
    (watcher, child)
}

fn run(id: &str, command: &str, offer: Option<u32>) -> WorkerMessage {
    let mut request = WorkerRequest::new(id, command);
    request.subtasks = offer;
    WorkerMessage::Run(request)
}

fn resolve(id: &str) -> WorkerMessage {
    WorkerMessage::ResolveTask(ResolveTask {
        id: id.to_owned(),
        name: "build".to_owned(),
        command: String::new(),
        package: "pkg".to_owned(),
        cwd: None,
        scripts: Vec::new(),
        inputs: Vec::new(),
        mode: ResolveMode::Run,
    })
}

#[tokio::test]
async fn held_runs_are_announced_in_order_and_start_when_resumed() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("first", "offer").await;
    watcher.hold("second", "offer").await;
    watcher.finish_drain("old").await;
    watcher
        .expect_frame(WorkerResponse::run_ready("first"))
        .await;
    watcher
        .expect_frame(WorkerResponse::run_ready("second"))
        .await;

    // The engine decides who starts first, and the stored run still carries
    // its offer.
    watcher.resume("second").await;
    watcher
        .expect_frame(WorkerResponse::done("second", 2))
        .await;
    watcher.resume("first").await;
    watcher.expect_frame(WorkerResponse::done("first", 2)).await;
    watcher.shut_down(&[]).await;
}

/// The offer is clamped before the watcher looks at it, so a newer engine's
/// offer still allows a hold.
#[tokio::test]
async fn a_newer_offer_is_clamped_and_held() {
    let mut watcher = Watcher::draining().await;
    watcher.send(run("new", "offer", Some(9))).await;
    watcher.expect_frame(WorkerResponse::run_held("new")).await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.shut_down(&[]).await;
}

/// The engine would treat `runHeld` as a protocol error for any of these.
#[tokio::test]
async fn work_that_cannot_be_held_is_replayed_without_hold_frames() {
    let mut watcher = Watcher::draining().await;
    watcher.send(run("v1", "offer", Some(1))).await;
    watcher.send(run("no-offer", "offer", None)).await;
    watcher.send(run("zero", "offer", Some(0))).await;
    watcher.send(resolve("resolve")).await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::done("v1", 1)).await;
    watcher
        .expect_frame(WorkerResponse::done("no-offer", 0))
        .await;
    watcher.expect_frame(WorkerResponse::done("zero", 0)).await;
    watcher
        .expect_frame(WorkerResponse::resolved("resolve", ResolveResult::accept()))
        .await;
    watcher.shut_down(&[]).await;
}

/// One drain can leave both kinds of work behind. The replacement gets the
/// pending job before the engine hears that the held run is ready.
#[tokio::test]
async fn pending_runs_are_replayed_before_held_runs_are_announced() {
    let socket = DelegateChild::new();
    let pending = socket.run_id();
    // With one byte of buffer the router can't get past writing `runReady`
    // until the test reads it.
    let mut watcher = Watcher::start_with(delegate_command(), 1).await;
    watcher.begin_drain("old").await;
    watcher.hold("held", "offer").await;
    watcher.send(run(&pending, "spawn", Some(1))).await;
    watcher.finish_drain("old").await;
    let _child = socket.wait_until_running().await;
    watcher
        .expect_frame(WorkerResponse::run_ready("held"))
        .await;

    watcher.finish_blocked(&pending).await;
    watcher.resume("held").await;
    watcher.expect_frame(WorkerResponse::done("held", 2)).await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn resume_during_a_new_drain_holds_the_run_again() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.hold("later", "offer").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher
        .expect_frame(WorkerResponse::run_ready("later"))
        .await;

    watcher.begin_drain("busy").await;
    watcher.hold("newest", "offer").await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::run_held("new")).await;
    watcher.finish_drain("busy").await;
    // `new` keeps its place ahead of `newest`. `later` is still waiting for the
    // answer to its first `runReady`, so it mustn't get a second one.
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher
        .expect_frame(WorkerResponse::run_ready("newest"))
        .await;
    watcher.resume("later").await;
    watcher.expect_frame(WorkerResponse::done("later", 2)).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.resume("newest").await;
    watcher
        .expect_frame(WorkerResponse::done("newest", 2))
        .await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn repeated_reloads_announce_a_held_run_once() {
    let mut watcher = Watcher::draining().await;
    watcher.event(RouterEvent::FileChanged).await;
    watcher.hold("new", "offer").await;
    watcher.event(RouterEvent::FileChanged).await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;

    // The replacement is idle, so these replace it at once.
    watcher.event(RouterEvent::FileChanged).await;
    watcher.event(RouterEvent::FileChanged).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn resume_for_an_unknown_run_is_dropped() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.resume("stranger").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("stranger").await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    // The run has finished, so it's unknown too by now.
    watcher.resume("new").await;
    watcher.shut_down(&[]).await;
}

/// A watcher behind this one can hold a run that this one held before.
#[tokio::test]
async fn delegate_can_hold_a_run_the_watcher_resumed() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "hold").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::run_held("new")).await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;

    // The delegate has the run now, so the second resume goes to it even
    // though it is draining.
    watcher.event(RouterEvent::FileChanged).await;
    watcher.hold("another", "offer").await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 0)).await;
    watcher
        .expect_frame(WorkerResponse::run_ready("another"))
        .await;
    watcher.resume("another").await;
    watcher
        .expect_frame(WorkerResponse::done("another", 2))
        .await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn shutdown_fails_held_runs_at_once() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("first", "offer").await;
    watcher.hold("second", "offer").await;
    watcher.event(RouterEvent::ShutdownAll).await;
    watcher.expect_frame(WorkerResponse::done("first", 1)).await;
    watcher
        .expect_frame(WorkerResponse::done("second", 1))
        .await;
    watcher.finish_drain("old").await;
    watcher.stop(PROMPT_EXIT).await.expect("router ok");
}

/// Without the held run there is nothing left to do, so the watcher exits as
/// fast as an idle one.
#[tokio::test]
async fn shutdown_fails_a_run_that_waits_to_be_resumed() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.shut_down(&[WorkerResponse::done("new", 1)]).await;
}

/// A drain that nobody finishes ends with the forced shutdown.
#[tokio::test]
async fn shutdown_with_a_held_run_and_a_stuck_drain_stays_bounded() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.event(RouterEvent::ShutdownAll).await;
    watcher.expect_frame(WorkerResponse::done("new", 1)).await;
    watcher.expect_frame(WorkerResponse::done("old", 1)).await;
    // The 3 s grace and 1 s output drain have passed when `old` is failed.
    watcher.stop(PROMPT_EXIT).await.expect("router ok");
}

#[tokio::test]
async fn drain_timeout_still_starts_held_runs() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.event(RouterEvent::DrainTimeout(0)).await;
    watcher.expect_frame(WorkerResponse::done("old", 1)).await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn delegate_crash_while_draining_still_starts_held_runs() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.grant("old", "crash").await;
    watcher.expect_frame(WorkerResponse::done("old", 1)).await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn held_run_survives_a_replacement_crash_before_it_is_resumed() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "offer").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.send(run("culprit", "crash", None)).await;
    watcher
        .expect_frame(WorkerResponse::done("culprit", 1))
        .await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 2)).await;
    watcher.shut_down(&[]).await;
}

#[tokio::test]
async fn resumed_run_fails_once_when_its_generation_crashes() {
    let mut watcher = Watcher::draining().await;
    watcher.hold("new", "crash").await;
    watcher.finish_drain("old").await;
    watcher.expect_frame(WorkerResponse::run_ready("new")).await;
    watcher.resume("new").await;
    watcher.expect_frame(WorkerResponse::done("new", 1)).await;
    watcher.shut_down(&[]).await;
}

/// The engine retries a run that its worker left unanswered when it exited
/// (`crash_while_held_retries_with_parent_weight` in luchta-engine). A `done`
/// for a held run would take that retry away.
#[tokio::test]
async fn held_runs_stay_unanswered_when_the_replacement_does_not_start() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Through a shell, because Python finds its library from the path it was
    // started with. The link keeps the name `sh`: multi-call binaries, such as
    // busybox or the uutils `env`, refuse to run under another one.
    let program = dir.path().join("sh");
    std::os::unix::fs::symlink("/bin/sh", &program).expect("link sh");
    let mut command = vec![program.to_string_lossy().into_owned()];
    command.extend(["-c", "exec \"$@\"", "sh"].map(str::to_owned));
    command.extend(delegate_command());

    let mut watcher = Watcher::start_with(command, 16 * 1024).await;
    watcher.begin_drain("old").await;
    watcher.hold("new", "offer").await;
    watcher.hold("newer", "offer").await;
    std::fs::remove_file(&program).expect("remove the delegate");
    watcher.finish_drain("old").await;
    let error = watcher
        .stop(STEP_TIMEOUT)
        .await
        .expect_err("the router can't go on without a delegate");
    assert!(
        matches!(&error, ProxyError::Io(io) if io.kind() == ErrorKind::NotFound),
        "{error:?}"
    );
}

#[tokio::test]
async fn broken_stdout_at_shutdown_still_stops_the_delegates_children() {
    let (mut watcher, child) = draining_with_child().await;
    watcher.hold("new", "offer").await;
    watcher.fail_to_write_after(RouterEvent::ShutdownAll).await;
    wait_until_gone(child).await;
}

#[tokio::test]
async fn broken_stdout_at_drain_timeout_still_stops_the_delegates_children() {
    let (watcher, child) = draining_with_child().await;
    watcher
        .fail_to_write_after(RouterEvent::DrainTimeout(0))
        .await;
    wait_until_gone(child).await;
}
