use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use luchta_types::{PackageName, TaskName, WorkerDefinition};
use luchta_worker::shell_single_quote;
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::{
        unix::{OwnedReadHalf, OwnedWriteHalf},
        UnixListener,
    },
    sync::{watch, Semaphore},
    task::JoinHandle,
};

use crate::{
    sched_trace::SchedTrace,
    worker::protocol::{RunSubtask, SubtaskSpec, WorkerMessage, WorkerRequest, WorkerResponse},
    ExecutionLogSink, ExecutionRequest, ExecutorError, TaskId, TaskNode, TaskRunOutcome,
    WeightedExecutor, WorkerManager,
};

/// Safety net only: every wait below is woken by an explicit event.
pub(crate) const LIMIT: Duration = Duration::from_secs(20);

/// Pipes worker stdin to the test's socket and the socket to worker stdout.
/// Exits when either side closes, which the engine sees as the worker exiting.
/// With one more argument it ignores SIGTERM and a closed stdin.
const RELAY: &str = r#"
import os, signal, socket, sys, threading
stubborn = len(sys.argv) > 2
if stubborn:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
sock.connect(sys.argv[1])
def upstream():
    while True:
        data = sys.stdin.buffer.read1(65536)
        if not data:
            if stubborn:
                return
            os._exit(0)
        sock.sendall(data)
threading.Thread(target=upstream, daemon=True).start()
out = sys.stdout.buffer
while True:
    data = sock.recv(65536)
    if not data:
        os._exit(0)
    out.write(data)
    out.flush()
"#;

pub(crate) async fn within<F: std::future::Future>(what: &str, future: F) -> F::Output {
    tokio::time::timeout(LIMIT, future)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// One fake worker process, seen from the test side of the socket.
pub(crate) struct Conn {
    lines: Lines<BufReader<OwnedReadHalf>>,
    writer: OwnedWriteHalf,
    pub(crate) pid: String,
    /// Latest grant token received per (job id, key), echoed by `subtask_done`.
    grants: HashMap<(String, String), u64>,
}

impl Conn {
    /// Next frame the engine sent, or `None` once the worker went away.
    pub(crate) async fn recv(&mut self) -> Option<WorkerMessage> {
        let line = within("worker frame", self.lines.next_line())
            .await
            .expect("read relay socket")?;
        let frame = serde_json::from_str(&line).expect("engine frame is a WorkerMessage");
        if let WorkerMessage::RunSubtask(grant) = &frame {
            self.grants
                .insert((grant.id.clone(), grant.key.clone()), grant.grant);
        }
        Some(frame)
    }

    pub(crate) async fn expect_run(&mut self) -> WorkerRequest {
        match self.recv().await {
            Some(WorkerMessage::Run(request)) => request,
            other => panic!("expected run, got {other:?}"),
        }
    }

    pub(crate) async fn expect_subtask(&mut self) -> RunSubtask {
        match self.recv().await {
            Some(WorkerMessage::RunSubtask(grant)) => grant,
            other => panic!("expected runSubtask, got {other:?}"),
        }
    }

    pub(crate) async fn expect_resume(&mut self, id: &str) {
        match self.recv().await {
            Some(WorkerMessage::ResumeRun { id: resumed }) if resumed == id => {}
            other => panic!("expected resumeRun for {id}, got {other:?}"),
        }
    }

    pub(crate) async fn expect_closed(&mut self) {
        if let Some(frame) = self.recv().await {
            panic!("expected worker to be terminated, got {frame:?}");
        }
    }

    pub(crate) async fn send(&mut self, response: WorkerResponse) {
        let line = serde_json::to_string(&response).expect("serialize response");
        self.send_raw_frame(&line).await;
    }

    /// Write one frame exactly as given, for frames the typed API can't build.
    pub(crate) async fn send_raw_frame(&mut self, frame: &str) {
        let line = format!("{frame}\n");
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write relay socket");
    }

    pub(crate) async fn spawn(&mut self, id: &str, subtasks: &[(&str, u32)]) {
        let specs = subtasks
            .iter()
            .map(|(key, weight)| SubtaskSpec::new(*key, *weight));
        self.send(WorkerResponse::spawn_subtasks(id, specs)).await;
    }

    /// Report `key` done, echoing the latest grant received for it (grant 0,
    /// which the engine never issues, for a key that was never granted).
    pub(crate) async fn subtask_done(&mut self, id: &str, key: &str) {
        let grant = self
            .grants
            .get(&(id.to_owned(), key.to_owned()))
            .copied()
            .unwrap_or(0);
        self.subtask_done_with_grant(id, key, grant).await;
    }

    pub(crate) async fn subtask_done_with_grant(&mut self, id: &str, key: &str, grant: u64) {
        self.send(WorkerResponse::SubtaskDone {
            id: id.to_owned(),
            key: key.to_owned(),
            grant,
        })
        .await;
    }

    pub(crate) async fn held(&mut self, id: &str) {
        self.send(WorkerResponse::run_held(id)).await;
    }

    pub(crate) async fn ready(&mut self, id: &str) {
        self.send(WorkerResponse::run_ready(id)).await;
    }

    pub(crate) async fn done(&mut self, id: &str, exit_code: i32) {
        self.send(WorkerResponse::done(id, exit_code)).await;
    }
}

#[derive(Default)]
struct RecorderState {
    events: Vec<Value>,
    violations: Vec<String>,
    /// Granted, unreleased acquisitions: id -> (task, is_subtask, weight).
    held: HashMap<u64, (String, bool, u64)>,
    /// Requested, not yet granted or cancelled: id -> (task, attempt, is_subtask).
    waiting: HashMap<u64, (String, u64, bool)>,
}

impl RecorderState {
    fn in_use(&self) -> u64 {
        self.held.values().map(|(_, _, weight)| weight).sum()
    }

    fn check(&mut self, event: &Value, semaphore: &Semaphore, max: u64) {
        let Some(acq) = event["acq"].as_u64() else {
            return;
        };
        if let Some(violation) = self.track(acq, event) {
            self.violations.push(format!("{violation}: {event}"));
        }
        self.check_conservation(event, semaphore, max);
    }

    /// Apply one acquisition event; returns the rule it broke, if any.
    fn track(&mut self, acq: u64, event: &Value) -> Option<&'static str> {
        let task = event["task"].as_str().unwrap_or_default().to_owned();
        let attempt = event["attempt"].as_u64().unwrap_or_default();
        let subtask = event["kind"] == "subtask";
        let weight = event["weight"].as_u64().unwrap_or_default();
        match event["ev"].as_str().unwrap_or_default() {
            "acquire_requested" => {
                let broken = self.request_violation(&task, attempt, subtask);
                self.waiting.insert(acq, (task, attempt, subtask));
                broken
            }
            "acquire_granted" => {
                let requested = self.waiting.remove(&acq).is_some();
                self.held.insert(acq, (task, subtask, weight));
                (!requested).then_some("grant without request")
            }
            "acquire_cancelled" => self
                .waiting
                .remove(&acq)
                .is_none()
                .then_some("cancel without request"),
            "released" => self
                .held
                .remove(&acq)
                .is_none()
                .then_some("release without grant"),
            _ => None,
        }
    }

    fn request_violation(&self, task: &str, attempt: u64, subtask: bool) -> Option<&'static str> {
        // Parent acquisitions count across attempts: a retry must not queue
        // for the weight while the crashed attempt is still waiting for it.
        let pending = self
            .waiting
            .values()
            .any(|(t, a, s)| t == task && *s == subtask && (!subtask || *a == attempt));
        if subtask {
            return pending.then_some("second pending subtask acquisition");
        }
        if self.held.values().any(|(t, s, _)| !*s && t == task) {
            return Some("parent weight charged twice");
        }
        pending.then_some("second pending parent acquisition")
    }

    fn check_conservation(&mut self, event: &Value, semaphore: &Semaphore, max: u64) {
        // Events are written synchronously next to the semaphore operation on
        // a current-thread runtime, so the trace never claims more weight than
        // the semaphore has handed out. (Permits handed to a queued waiter
        // show up as in use before its grant event, hence `<=`.)
        let handed_out = max - semaphore.available_permits() as u64;
        let in_use = self.in_use();
        if in_use > max || in_use > handed_out {
            self.violations.push(format!(
                "conservation broken after {event}: trace {in_use}, semaphore {handed_out}, max {max}"
            ));
        }
    }
}

/// In-memory trace sink that checks conservation on every event.
#[derive(Clone)]
pub(crate) struct Recorder {
    state: Arc<Mutex<RecorderState>>,
    changed: Arc<watch::Sender<usize>>,
    semaphore: Arc<Semaphore>,
    max: u64,
}

struct RecorderWriter(Recorder);

impl Write for RecorderWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let recorder = &self.0;
        let event: Value = serde_json::from_slice(buf).expect("trace line is JSON");
        let count = {
            let mut state = recorder.state.lock().unwrap();
            state.check(&event, &recorder.semaphore, recorder.max);
            state.events.push(event);
            state.events.len()
        };
        recorder.changed.send_replace(count);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Recorder {
    fn new(semaphore: Arc<Semaphore>, max: u32) -> (Self, SchedTrace) {
        let recorder = Self {
            state: Arc::default(),
            changed: Arc::new(watch::channel(0).0),
            semaphore,
            max: u64::from(max),
        };
        let trace = SchedTrace::from_writer(Box::new(RecorderWriter(recorder.clone())));
        (recorder, trace)
    }

    pub(crate) fn events(&self) -> Vec<Value> {
        self.state.lock().unwrap().events.clone()
    }

    /// Wait until an event matching `pred` has been recorded; returns its index.
    pub(crate) async fn wait_for(&self, what: &str, pred: impl Fn(&Value) -> bool) -> usize {
        let mut changed = self.changed.subscribe();
        within(what, async {
            loop {
                if let Some(index) = self.events().iter().position(&pred) {
                    return index;
                }
                changed.changed().await.expect("recorder alive");
            }
        })
        .await
    }

    /// Wait until `cond` holds for the events recorded so far.
    pub(crate) async fn wait_until(&self, what: &str, cond: impl Fn(&[Value]) -> bool) {
        let mut changed = self.changed.subscribe();
        within(what, async {
            while !cond(&self.events()) {
                changed.changed().await.expect("recorder alive");
            }
        })
        .await
    }

    pub(crate) fn position(&self, pred: impl Fn(&Value) -> bool) -> Option<usize> {
        self.events().iter().position(pred)
    }

    pub(crate) fn count(&self, pred: impl Fn(&Value) -> bool) -> usize {
        self.events().iter().filter(|event| pred(event)).count()
    }

    /// Weight currently held by granted subtasks of `task`.
    pub(crate) fn subtask_weight(&self, task: &str) -> u64 {
        let state = self.state.lock().unwrap();
        state
            .held
            .values()
            .filter(|(t, subtask, _)| *subtask && t == task)
            .map(|(_, _, weight)| weight)
            .sum()
    }

    pub(crate) fn violations(&self) -> Vec<String> {
        self.state.lock().unwrap().violations.clone()
    }

    pub(crate) fn in_use(&self) -> u64 {
        self.state.lock().unwrap().in_use()
    }
}

/// Matches an event by name, task and (optionally) subtask key.
pub(crate) fn is(ev: &'static str, task: &str, key: Option<&str>) -> impl Fn(&Value) -> bool {
    let task = task.to_owned();
    let key = key.map(str::to_owned);
    move |event: &Value| {
        event["ev"] == ev
            && event["task"] == task.as_str()
            && key.as_deref().is_none_or(|key| event["key"] == key)
    }
}

/// A graph task running through the executor.
pub(crate) struct Running {
    pub(crate) id: String,
    pub(crate) starts: Arc<AtomicUsize>,
    handle: JoinHandle<Result<TaskRunOutcome, ExecutorError>>,
}

impl Running {
    pub(crate) async fn result(self) -> Result<TaskRunOutcome, ExecutorError> {
        within(&format!("{} to finish", self.id), self.handle)
            .await
            .expect("executor task panicked")
    }

    pub(crate) async fn succeeds(self) {
        let id = self.id.clone();
        let outcome = self
            .result()
            .await
            .unwrap_or_else(|error| panic!("{id}: {error}"));
        assert!(outcome.status.success(), "{id} should succeed");
    }

    pub(crate) async fn fails_with_protocol_error(self) -> String {
        let id = self.id.clone();
        match self.result().await {
            Err(ExecutorError::Worker {
                source: crate::WorkerError::Protocol { detail, .. },
                ..
            }) => detail,
            other => panic!("{id}: expected protocol error, got {other:?}"),
        }
    }

    pub(crate) fn abort(&self) {
        self.handle.abort();
    }

    pub(crate) async fn aborted(self) {
        let joined = within("aborted task", self.handle).await;
        assert!(joined.is_err_and(|error| error.is_cancelled()));
    }
}

/// Executor + worker manager + fake worker socket + trace recorder.
pub(crate) struct Rig {
    _dir: tempfile::TempDir,
    listener: UnixListener,
    pub(crate) manager: Arc<WorkerManager>,
    pub(crate) executor: WeightedExecutor,
    pub(crate) trace: Recorder,
    max: u32,
}

impl Rig {
    pub(crate) fn new(max: u32) -> Self {
        Self::configured(max, |executor| executor)
    }

    /// Workers that keep running until SIGKILL, a second into their teardown.
    pub(crate) fn stubborn(max: u32) -> Self {
        Self::build(max, "stubborn", |executor| executor)
    }

    pub(crate) fn configured(
        max: u32,
        configure: impl FnOnce(WeightedExecutor) -> WeightedExecutor,
    ) -> Self {
        Self::build(max, "", configure)
    }

    fn build(
        max: u32,
        relay_argument: &str,
        configure: impl FnOnce(WeightedExecutor) -> WeightedExecutor,
    ) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let socket: PathBuf = dir.path().join("w.sock");
        let relay = dir.path().join("relay.py");
        std::fs::write(&relay, RELAY).expect("write relay");
        let listener = UnixListener::bind(&socket).expect("bind socket");
        let mut definitions = HashMap::new();
        definitions.insert(
            "fake".to_owned(),
            WorkerDefinition {
                command: format!(
                    "python3 -u {} {} {relay_argument}",
                    shell_single_quote(&relay.to_string_lossy()),
                    shell_single_quote(&socket.to_string_lossy())
                ),
                depends_on: Vec::new(),
                env: std::collections::BTreeMap::new(),
                cache: None,
            },
        );
        let manager = Arc::new(WorkerManager::with_shutdown_timeout(
            definitions,
            Duration::ZERO,
        ));
        let executor =
            configure(WeightedExecutor::new(max).with_worker_manager(Arc::clone(&manager)));
        let (trace, sched_trace) = Recorder::new(Arc::clone(executor.semaphore()), max);
        let executor = executor.with_sched_trace(sched_trace);
        Self {
            _dir: dir,
            listener,
            manager,
            executor,
            trace,
            max,
        }
    }

    /// Accept the next worker process the manager spawns.
    pub(crate) async fn accept(&self) -> Conn {
        let (stream, _) = within("worker connection", self.listener.accept())
            .await
            .expect("accept worker");
        let peer = stream.peer_cred().expect("peer credentials");
        let pid = peer.pid().expect("peer pid").to_string();
        let (read, writer) = stream.into_split();
        Conn {
            lines: BufReader::new(read).lines(),
            writer,
            pid,
            grants: HashMap::new(),
        }
    }

    /// Start a task and accept the worker it spawns, consuming its `run`.
    pub(crate) async fn start_on_new_worker(&self, name: &str, weight: u32) -> (Running, Conn) {
        let running = self.start(name, weight);
        let mut conn = self.accept().await;
        conn.expect_run().await;
        (running, conn)
    }

    pub(crate) fn start(&self, name: &str, weight: u32) -> Running {
        self.start_request(name, weight, None)
    }

    /// Start a task whose engine diagnostics (warnings) are captured.
    pub(crate) fn start_capturing_diagnostics(
        &self,
        name: &str,
        weight: u32,
    ) -> (Running, Diagnostics) {
        let sink = ExecutionLogSink::new();
        let diagnostics = Diagnostics::default();
        let captured = Arc::clone(&diagnostics);
        sink.set_diagnostic_writer(move |message| {
            captured.lock().unwrap().push(message.to_owned());
        });
        (self.start_request(name, weight, Some(sink)), diagnostics)
    }

    fn start_request(&self, name: &str, weight: u32, sink: Option<ExecutionLogSink>) -> Running {
        let task = TaskNode {
            id: TaskId::new(PackageName::from("pkg"), TaskName::from(name)),
            weight,
        };
        let id = task.id.to_string();
        let request = ExecutionRequest::new(task, format!("run {name}")).with_worker("fake");
        let request = match sink {
            Some(sink) => request.with_log_sink(sink),
            None => request,
        };
        let executor = self.executor.clone();
        let starts = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&starts);
        let handle = tokio::spawn(async move {
            executor
                .run_with_on_start(&request, move || {
                    counter.fetch_add(1, Ordering::SeqCst);
                })
                .await
        });
        Running { id, starts, handle }
    }

    /// Wait until `task`'s graph-task acquisition is queued on the semaphore.
    pub(crate) async fn queued(&self, running: &Running) {
        self.trace
            .wait_for("task queued", is("acquire_requested", &running.id, None))
            .await;
    }

    pub(crate) fn available(&self) -> u32 {
        self.executor.semaphore().available_permits() as u32
    }

    /// Every acquisition settled, the full budget is back, and no invariant
    /// was broken along the way.
    pub(crate) async fn assert_quiet(&self) {
        let violations = self.trace.violations();
        assert!(violations.is_empty(), "trace violations: {violations:#?}");
        assert_eq!(self.trace.in_use(), 0, "trace still holds weight");
        assert_eq!(self.available(), self.max, "budget not fully released");
        let state = self.trace.state.lock().unwrap();
        assert!(
            state.waiting.is_empty(),
            "acquisitions left waiting: {:?}",
            state.waiting
        );
    }

    pub(crate) async fn finish_quiet(self) {
        self.assert_quiet().await;
        self.manager.shutdown_immediate().await;
    }
}

/// Engine diagnostics captured from a task's log sink.
pub(crate) type Diagnostics = Arc<Mutex<Vec<String>>>;

/// Wait until `count` diagnostics were captured, returning them.
pub(crate) async fn wait_for_diagnostics(diagnostics: &Diagnostics, count: usize) -> Vec<String> {
    within("engine diagnostics", async {
        loop {
            let seen = diagnostics.lock().unwrap().clone();
            if seen.len() >= count {
                return seen;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// Keys of the `runSubtask` grants in arrival order, with weights.
pub(crate) async fn take_grants(conn: &mut Conn, count: usize) -> Vec<(String, u32)> {
    let mut grants = Vec::with_capacity(count);
    for _ in 0..count {
        let grant = conn.expect_subtask().await;
        grants.push((grant.key, grant.weight));
    }
    grants
}

/// Take the next `count` grants and report each one done.
pub(crate) async fn settle_grants(conn: &mut Conn, id: &str, count: usize) {
    for (key, _) in take_grants(conn, count).await {
        conn.subtask_done(id, &key).await;
    }
}

pub(crate) fn keys(grants: &[(String, u32)]) -> HashSet<String> {
    grants.iter().map(|(key, _)| key.clone()).collect()
}
