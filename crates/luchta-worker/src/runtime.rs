use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{stdin, stdout, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinSet;

use crate::process_items_in_parallel;
use crate::{
    is_valid_report_filename, LogStream, ResolveResult, ResolveTask, RunSubtask, SubtaskSpec,
    WorkerMessage, WorkerRequest, WorkerResponse, SUBTASK_PROTOCOL_VERSION,
};
use crate::{ItemProgress, ParallelProgress, TaskProgress};

/// What a worker wants spawned for a `Run` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobSpec {
    pub program: String,
    pub args: Vec<String>,
    pub env: std::collections::HashMap<String, String>,
}

impl JobSpec {
    /// The classic job shape: `sh -c <command>` with the given environment.
    pub fn shell(command: String, env: std::collections::HashMap<String, String>) -> Self {
        Self {
            program: "sh".to_owned(),
            args: vec!["-c".to_owned(), command],
            env,
        }
    }
}

pub trait Worker: Send + Sync + 'static {
    fn resolve_task(&self, req: &ResolveTask) -> ResolveResult;
    fn build_command(&self, req: &WorkerRequest) -> String;

    /// Program, arguments, and environment for the job child. The default runs
    /// `build_command` through `sh -c` with the request env. Returning `Err`
    /// fails the task: the message is written to the task's stderr log and the
    /// job completes with exit code 1.
    fn build_job(&self, req: &WorkerRequest) -> Result<JobSpec, String> {
        Ok(JobSpec::shell(self.build_command(req), req.env.clone()))
    }

    fn run_in_process(
        &self,
        _req: &WorkerRequest,
        _ctx: &JobContext,
    ) -> impl std::future::Future<Output = InProcessOutcome> + Send {
        async { InProcessOutcome::NotHandled }
    }

    fn done_response(&self, req: &WorkerRequest, exit_code: i32) -> WorkerResponse {
        WorkerResponse::done(req.id.clone(), exit_code)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InProcessOutcome {
    NotHandled,
    Done {
        exit_code: i32,
        outputs: Option<Vec<String>>,
    },
}

type SharedWriter = Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;

/// Receiving end of the `runSubtask` grants routed to one job.
pub type SubtaskGrants = mpsc::UnboundedReceiver<RunSubtask>;

#[derive(Clone)]
pub struct JobContext {
    id: String,
    writer: SharedWriter,
    progress_enabled: bool,
    /// Present only when the request offered subtasks (`subtasks >= 1`).
    subtask_grants: Option<Arc<Mutex<SubtaskGrants>>>,
    /// Version stamped on `spawnSubtasks`: the one negotiated from the
    /// request's offer, or [`SUBTASK_PROTOCOL_VERSION`] for contexts built
    /// directly.
    subtask_version: u32,
    /// Set, under the writer lock, just before the job's `done` is written.
    /// Subtask frames from clones that outlive the job are dropped instead of
    /// reaching the engine after `done`.
    job_ended: Arc<AtomicBool>,
}

impl JobContext {
    /// Construct a job context for a worker request.
    pub fn new(id: String, writer: SharedWriter) -> Self {
        Self::with_progress(id, writer, false)
    }

    /// Construct a context with an explicit progress capability, primarily for
    /// in-process worker composition and tests. Protocol runtimes derive this
    /// value from [`WorkerRequest::progress`](crate::WorkerRequest::progress).
    pub fn with_progress(id: String, writer: SharedWriter, progress_enabled: bool) -> Self {
        Self {
            id,
            writer,
            progress_enabled,
            subtask_grants: None,
            subtask_version: SUBTASK_PROTOCOL_VERSION,
            job_ended: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Construct a context with an explicit subtask grant channel. It is public
    /// for in-process worker composition and tests.
    // qual:api
    pub fn with_subtask_grants(
        id: String,
        writer: SharedWriter,
        progress_enabled: bool,
        grants: SubtaskGrants,
    ) -> Self {
        Self {
            subtask_grants: Some(Arc::new(Mutex::new(grants))),
            ..Self::with_progress(id, writer, progress_enabled)
        }
    }

    /// Context for a protocol request. Subtasks are enabled, at the version
    /// negotiated from the request's offer, only when the request offered
    /// them and the runtime has a grant channel for the job.
    fn negotiated(
        request: &WorkerRequest,
        writer: SharedWriter,
        grants: Option<SubtaskGrants>,
    ) -> Self {
        let (version, grants) = request.subtask_version().zip(grants).unzip();
        Self {
            subtask_version: version.unwrap_or(SUBTASK_PROTOCOL_VERSION),
            subtask_grants: grants.map(|grants| Arc::new(Mutex::new(grants))),
            ..Self::with_progress(request.id.clone(), writer, request.progress)
        }
    }

    /// Whether the engine offered dynamic subtask capacity for this job. When
    /// false, run the work inline with the job's own capacity.
    pub fn subtasks_offered(&self) -> bool {
        self.subtask_grants.is_some()
    }

    /// Ask the engine to schedule `subtasks` under this job. May be called
    /// more than once; keys must be unique within the job. Fails with
    /// [`WorkerError::SubtasksNotOffered`] when the request didn't offer
    /// subtasks.
    // qual:api
    pub async fn spawn_subtasks(
        &self,
        subtasks: impl IntoIterator<Item = SubtaskSpec>,
    ) -> Result<(), WorkerError> {
        self.require_subtasks()?;
        self.write_subtask_frame(&WorkerResponse::spawn_subtasks_at(
            self.id.clone(),
            self.subtask_version,
            subtasks,
        ))
        .await
    }

    /// Wait for the next `runSubtask` grant for this job. Returns `None` when
    /// subtasks weren't offered, or once the engine closes the protocol
    /// input (no grant can arrive after that).
    // qual:api
    pub async fn next_subtask_grant(&self) -> Option<RunSubtask> {
        let grants = self.subtask_grants.as_ref()?;
        grants.lock().await.recv().await
    }

    /// Tell the engine the work for `grant` has settled so its capacity is
    /// returned. Echoes the grant's key and token; call it once per grant,
    /// before the job returns, whatever the outcome.
    pub async fn subtask_done(&self, grant: &RunSubtask) -> Result<(), WorkerError> {
        self.require_subtasks()?;
        self.write_subtask_frame(&WorkerResponse::subtask_done(grant))
            .await
    }

    /// Write a subtask frame unless this job's `done` has already gone out.
    /// The check runs under the writer lock, so no frame can follow `done`.
    async fn write_subtask_frame(&self, response: &WorkerResponse) -> Result<(), WorkerError> {
        let mut writer = self.writer.lock().await;
        if self.job_ended.load(Ordering::SeqCst) {
            eprintln!(
                "dropping subtask frame for job {}: the job already finished",
                self.id
            );
            return Ok(());
        }
        write_line(&mut **writer, response).await
    }

    /// Write the job's final `done`, marking the job ended under the same
    /// writer lock so later subtask frames are dropped.
    async fn write_job_done(&self, response: &WorkerResponse) -> Result<(), WorkerError> {
        let mut writer = self.writer.lock().await;
        self.job_ended.store(true, Ordering::SeqCst);
        write_line(&mut **writer, response).await
    }

    fn require_subtasks(&self) -> Result<(), WorkerError> {
        if self.subtasks_offered() {
            Ok(())
        } else {
            Err(WorkerError::SubtasksNotOffered(self.id.clone()))
        }
    }

    pub async fn emit_stdout(&self, line: impl Into<String>) -> Result<(), WorkerError> {
        write_response(
            &self.writer,
            &WorkerResponse::log(self.id.clone(), LogStream::Stdout, line.into()),
        )
        .await
    }

    /// Emit many stdout lines with a single writer lock and flush.
    ///
    /// Prefer this over calling [`Self::emit_stdout`] in a loop: each single
    /// emit serializes, locks, writes, and flushes the shared pipe, which is
    /// a syscall per line.
    pub async fn emit_stdout_lines<I>(&self, lines: I) -> Result<(), WorkerError>
    where
        I: IntoIterator,
        I::Item: Into<String>,
    {
        let mut buffer = Vec::new();
        for line in lines {
            let response = WorkerResponse::log(self.id.clone(), LogStream::Stdout, line.into());
            serde_json::to_writer(&mut buffer, &response)?;
            buffer.push(b'\n');
        }
        if buffer.is_empty() {
            return Ok(());
        }
        let mut writer = self.writer.lock().await;
        writer.write_all(&buffer).await?;
        writer.flush().await?;
        Ok(())
    }

    pub async fn emit_stderr(&self, line: impl Into<String>) -> Result<(), WorkerError> {
        write_response(
            &self.writer,
            &WorkerResponse::log(self.id.clone(), LogStream::Stderr, line.into()),
        )
        .await
    }

    pub async fn emit_report(
        &self,
        filename: impl Into<String>,
        mime_type: impl Into<String>,
        content: impl Into<String>,
    ) -> Result<(), WorkerError> {
        let filename = filename.into();
        if !is_valid_report_filename(&filename) {
            self.emit_stderr(format!("ignored invalid report filename: {filename}"))
                .await?;
            return Ok(());
        }

        write_response(
            &self.writer,
            &WorkerResponse::report(self.id.clone(), filename, mime_type.into(), content.into()),
        )
        .await
    }

    /// Emit an absolute progress snapshot when the engine negotiated support.
    pub async fn emit_progress(&self, progress: TaskProgress) -> Result<(), WorkerError> {
        if !self.progress_enabled {
            return Ok(());
        }
        write_response(
            &self.writer,
            &WorkerResponse::progress(self.id.clone(), progress),
        )
        .await
    }

    /// Observe shared item counters while `work` runs.
    ///
    /// An initial snapshot and a final snapshot are always emitted when
    /// negotiated. Changed intermediate snapshots are emitted at most once per
    /// 250 milliseconds.
    pub async fn run_with_progress<F, T>(
        &self,
        progress: &ItemProgress,
        work: F,
    ) -> Result<T, WorkerError>
    where
        F: std::future::Future<Output = T>,
    {
        if !self.progress_enabled {
            return Ok(work.await);
        }

        let mut last = progress.snapshot();
        self.emit_progress(last).await?;
        tokio::pin!(work);
        let start = tokio::time::Instant::now() + Duration::from_millis(250);
        let mut updates = tokio::time::interval_at(start, Duration::from_millis(250));
        updates.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        let output = loop {
            tokio::select! {
                output = &mut work => break output,
                _ = updates.tick() => {
                    let snapshot = progress.snapshot();
                    if snapshot != last {
                        self.emit_progress(snapshot).await?;
                        last = snapshot;
                    }
                }
            }
        };

        self.emit_progress(progress.snapshot()).await?;
        Ok(output)
    }

    /// Process owned items on blocking threads while reporting coherent item
    /// progress. The blocking task is not spawned until after the initial
    /// pending snapshot has been emitted.
    pub async fn process_items_with_progress<I, T, F>(
        &self,
        items: Vec<I>,
        context: ParallelProgress,
        process: F,
    ) -> Result<Vec<T>, String>
    where
        I: Send + Sync + 'static,
        T: Send + 'static,
        F: Fn(&I, crate::ItemProgressGuard) -> T + Send + Sync + 'static,
    {
        let progress = ItemProgress::new(items.len());
        let processing_progress = progress.clone();
        let processing = async move {
            tokio::task::spawn_blocking(move || {
                process_items_in_parallel(&items, context.panic_message, |item| {
                    let progress_item = processing_progress.start_item();
                    process(item, progress_item)
                })
            })
            .await
        };

        let joined = self
            .run_with_progress(&progress, processing)
            .await
            .map_err(|error| format!("failed to emit {} progress: {error}", context.worker_name))?;
        joined.map_err(|error| format!("{} parallel task failed: {error}", context.worker_name))?
    }
}

/// Routes `runSubtask` grants from the protocol reader to the job that owns
/// the parent id. Registration happens on the reader task, before the job is
/// spawned, so a grant can never arrive ahead of its parent's registration.
///
/// The registry holds the only sender for each job's grant channel. Jobs keep
/// a registration token, not a sender, so clearing the registry at stdin EOF
/// closes every channel and wakes any job blocked in `next_subtask_grant`.
#[derive(Clone, Default)]
struct SubtaskRegistry {
    inner: Arc<std::sync::Mutex<RegistryState>>,
}

#[derive(Default)]
struct RegistryState {
    next_token: u64,
    closed: bool,
    senders: HashMap<String, (u64, mpsc::UnboundedSender<RunSubtask>)>,
}

impl SubtaskRegistry {
    fn register_parent(&self, id: &str) -> (u64, SubtaskGrants) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let mut state = self.locked();
        state.next_token += 1;
        let token = state.next_token;
        // After EOF no grant can arrive, so leave the channel closed and let
        // the job see `None` immediately.
        if !state.closed {
            state.senders.insert(id.to_owned(), (token, sender));
        }
        (token, receiver)
    }

    /// Remove `id` only if it still carries `token`, so a later job that
    /// reused the id keeps its registration.
    fn deregister(&self, id: &str, token: u64) {
        let mut state = self.locked();
        if state
            .senders
            .get(id)
            .is_some_and(|(current, _)| *current == token)
        {
            state.senders.remove(id);
        }
    }

    /// Drop every grant sender. Called when the protocol input ends: no more
    /// grants can arrive, so waiting jobs must stop waiting.
    fn close_all(&self) {
        let mut state = self.locked();
        state.closed = true;
        state.senders.clear();
    }

    fn deliver(&self, grant: RunSubtask) -> Result<(), RunSubtask> {
        match self.locked().senders.get(&grant.id) {
            Some((_, sender)) => sender.send(grant).map_err(|error| error.0),
            None => Err(grant),
        }
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, RegistryState> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Shared state the protocol reader hands to each spawned job.
struct ServeContext<W> {
    worker: Arc<W>,
    writer: SharedWriter,
    shutdown: Arc<AtomicBool>,
    subtasks: SubtaskRegistry,
}

pub async fn run_worker<W: Worker>(worker: W) -> Result<(), WorkerError> {
    let writer: SharedWriter = Arc::new(Mutex::new(Box::new(stdout())));
    serve_worker(worker, stdin(), writer).await
}

// qual:allow(iosp) — the protocol read loop dispatches each line and stops on EOF; splitting it hides the shutdown handling.
async fn serve_worker<W: Worker>(
    worker: W,
    reader: impl AsyncRead + Unpin,
    writer: SharedWriter,
) -> Result<(), WorkerError> {
    let serve = ServeContext {
        worker: Arc::new(worker),
        writer,
        shutdown: Arc::new(AtomicBool::new(false)),
        subtasks: SubtaskRegistry::default(),
    };
    let shutdown = Arc::clone(&serve.shutdown);
    let mut requests = BufReader::new(reader).lines();
    let mut jobs = JoinSet::new();

    loop {
        match requests.next_line().await {
            Ok(Some(line)) => {
                let message = serde_json::from_str(&line)?;
                spawn_request(message, &serve, &mut jobs);
            }
            Ok(None) => break,
            Err(error) if is_pipe_shutdown_error(&error) => {
                shutdown.store(true, Ordering::SeqCst);
                break;
            }
            Err(error) => return Err(error.into()),
        }
    }

    serve.subtasks.close_all();
    drain_jobs(&mut jobs).await;
    Ok(())
}

pub async fn run_worker_main<W: Worker>(worker: W) {
    if let Err(error) = run_worker(worker).await {
        eprintln!("worker error: {error}");
        std::process::exit(1);
    }
}

pub fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn spawn_request<W: Worker>(
    message: WorkerMessage,
    serve: &ServeContext<W>,
    jobs: &mut JoinSet<()>,
) {
    match message {
        WorkerMessage::Run(request) => spawn_run(request, serve, jobs),
        WorkerMessage::ResolveTask(resolve) => {
            spawn_resolve(resolve, Arc::clone(&serve.worker), &serve.writer, jobs)
        }
        WorkerMessage::RunSubtask(grant) => route_subtask_grant(grant, &serve.subtasks),
        // This runtime starts every run at once and never sends `runHeld`, so
        // no job is waiting for this.
        WorkerMessage::ResumeRun { id } => {
            eprintln!("ignoring resumeRun for job {id}: the job isn't held");
        }
    }
}

fn route_subtask_grant(grant: RunSubtask, subtasks: &SubtaskRegistry) {
    if let Err(grant) = subtasks.deliver(grant) {
        eprintln!(
            "ignoring runSubtask {} for job {}: no in-flight job accepts subtasks under that id",
            grant.key, grant.id
        );
    }
}

fn spawn_run<W: Worker>(request: WorkerRequest, serve: &ServeContext<W>, jobs: &mut JoinSet<()>) {
    let registration = request
        .subtask_version()
        .map(|_| serve.subtasks.register_parent(&request.id));
    let worker = Arc::clone(&serve.worker);
    let writer = Arc::clone(&serve.writer);
    let shutdown = Arc::clone(&serve.shutdown);
    let subtasks = serve.subtasks.clone();
    jobs.spawn(async move {
        let id = request.id.clone();
        let (token, grants) = registration.unzip();
        let result = handle_request(request, worker, writer, shutdown, grants).await;
        if let Some(token) = token {
            subtasks.deregister(&id, token);
        }
        if let Err(error) = result {
            if !error.is_pipe_shutdown() {
                eprintln!("job failed: {error}");
            }
        }
    });
}

fn spawn_resolve<W: Worker>(
    resolve: ResolveTask,
    worker: Arc<W>,
    writer: &SharedWriter,
    jobs: &mut JoinSet<()>,
) {
    let writer = Arc::clone(writer);
    jobs.spawn(async move {
        let id = resolve.id.clone();
        // Resolve delegates do blocking filesystem work (config discovery,
        // directory walks). Run them off the event loop so they don't stall
        // protocol reads and log writes, and so concurrent resolves don't
        // serialize behind each other on the current-thread runtime.
        let result = tokio::task::spawn_blocking(move || worker.resolve_task(&resolve))
            .await
            .unwrap_or_else(|join_error| {
                ResolveResult::reject(format!("resolve delegate panicked: {join_error}"))
            });
        if let Err(error) = write_response(&writer, &WorkerResponse::resolved(id, result)).await {
            if !error.is_pipe_shutdown() {
                eprintln!("resolve failed: {error}");
            }
        }
    });
}

async fn drain_jobs(jobs: &mut JoinSet<()>) {
    while let Some(result) = jobs.join_next().await {
        if let Err(error) = result {
            eprintln!("job task join error: {error}");
        }
    }
}

async fn handle_request<W: Worker>(
    request: WorkerRequest,
    worker: Arc<W>,
    writer: SharedWriter,
    shutdown: Arc<AtomicBool>,
    subtask_grants: Option<SubtaskGrants>,
) -> Result<(), WorkerError> {
    let id = request.id.clone();
    let context = JobContext::negotiated(&request, Arc::clone(&writer), subtask_grants);
    let done_response = match worker.run_in_process(&request, &context).await {
        InProcessOutcome::Done { exit_code, outputs } => {
            WorkerResponse::done_with_outputs(id.clone(), exit_code, outputs)
        }
        InProcessOutcome::NotHandled => {
            let exit_code = match run_one_job(&request, Arc::clone(&worker), &writer).await {
                Ok(code) => code,
                Err(error) if error.is_pipe_shutdown() => {
                    shutdown.store(true, Ordering::SeqCst);
                    return Ok(());
                }
                Err(error) => {
                    eprintln!("job {id} failed: {error}");
                    1
                }
            };
            worker.done_response(&request, exit_code)
        }
    };

    context.write_job_done(&done_response).await
}

async fn run_one_job<W: Worker>(
    request: &WorkerRequest,
    worker: Arc<W>,
    writer: &SharedWriter,
) -> Result<i32, WorkerError> {
    // build_job may do blocking filesystem work (the yarn worker parses the
    // PnP manifest and materializes shims), so run it off the event loop:
    // otherwise it would stall every other in-flight job's log pumping and the
    // protocol reader, which all run on this current-thread runtime.
    let spec = {
        let worker = Arc::clone(&worker);
        let request = request.clone();
        tokio::task::spawn_blocking(move || worker.build_job(&request)).await?
    };
    let spec = match spec {
        Ok(spec) => spec,
        Err(message) => {
            write_response(
                writer,
                &WorkerResponse::log(request.id.clone(), LogStream::Stderr, message),
            )
            .await?;
            return Ok(1);
        }
    };
    let mut child = spawn_child(request, &spec)?;
    let stdout = child
        .stdout
        .take()
        .ok_or(WorkerError::MissingPipe("stdout"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or(WorkerError::MissingPipe("stderr"))?;

    let stdout_task = tokio::spawn(stream_child_output(
        request.id.clone(),
        LogStream::Stdout,
        stdout,
        Arc::clone(writer),
    ));
    let stderr_task = tokio::spawn(stream_child_output(
        request.id.clone(),
        LogStream::Stderr,
        stderr,
        Arc::clone(writer),
    ));

    let status = child.wait().await?;
    stdout_task.await??;
    stderr_task.await??;
    Ok(status.code().unwrap_or(1))
}

fn spawn_child(
    request: &WorkerRequest,
    spec: &JobSpec,
) -> Result<tokio::process::Child, WorkerError> {
    let mut command = Command::new(&spec.program);
    command.args(&spec.args);
    // Detach the job from the worker's own stdin. The worker reads its JSONL
    // request protocol from fd 0; if a job child inherited that fd, a process in
    // its tree (notably Node/libuv, which flips inherited stdin to O_NONBLOCK on
    // the shared open file description when it activates `process.stdin`) could
    // mark the worker's control pipe non-blocking. The worker's next protocol
    // read would then fail with EAGAIN ("Resource temporarily unavailable",
    // os error 11) on an otherwise-fine pipe, killing the resident worker. Jobs
    // never need the protocol stdin, so give them `/dev/null` instead.
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());
    // Clear all inherited environment variables for strict isolation.
    // The spec's env contains the full effective env (whitelist + declared).
    command.env_clear();
    command.envs(&spec.env);

    if let Some(cwd) = &request.cwd {
        command.current_dir(cwd);
    }

    command.spawn().map_err(WorkerError::from)
}

async fn stream_child_output<R>(
    id: String,
    stream: LogStream,
    reader: R,
    writer: SharedWriter,
) -> Result<(), WorkerError>
where
    R: AsyncRead + Unpin,
{
    let mut lines = BufReader::new(reader).lines();

    while let Some(line) = lines.next_line().await? {
        write_response(&writer, &WorkerResponse::log(id.clone(), stream, line)).await?;
    }

    Ok(())
}

async fn write_response(
    writer: &SharedWriter,
    response: &WorkerResponse,
) -> Result<(), WorkerError> {
    let mut writer = writer.lock().await;
    write_line(&mut **writer, response).await
}

async fn write_line(
    writer: &mut (dyn AsyncWrite + Unpin + Send),
    response: &WorkerResponse,
) -> Result<(), WorkerError> {
    let mut line = serde_json::to_string(response)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

impl WorkerError {
    fn is_pipe_shutdown(&self) -> bool {
        match self {
            Self::Io(error) => is_pipe_shutdown_error(error),
            _ => false,
        }
    }
}

fn is_pipe_shutdown_error(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
    )
}

#[derive(Debug, Error)]
pub enum WorkerError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("join error: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("missing {0} pipe")]
    MissingPipe(&'static str),
    #[error("job {0} was not offered subtasks")]
    SubtasksNotOffered(String),
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use tokio::io::duplex;
    use tokio::io::DuplexStream;

    use super::*;
    use crate::MAX_SUBTASK_GRANT;

    #[derive(Clone)]
    struct TestWorker {
        command: String,
        resolve_result: ResolveResult,
        build_calls: Arc<AtomicUsize>,
        in_process: Option<InProcessBehavior>,
    }

    #[derive(Clone)]
    enum InProcessBehavior {
        EmitAndFinish,
        InvalidReportOnly,
    }

    impl TestWorker {
        fn new(command: impl Into<String>) -> Self {
            Self {
                command: command.into(),
                resolve_result: ResolveResult::accept(),
                build_calls: Arc::new(AtomicUsize::new(0)),
                in_process: None,
            }
        }

        fn with_in_process(mut self, behavior: InProcessBehavior) -> Self {
            self.in_process = Some(behavior);
            self
        }
    }

    impl Worker for TestWorker {
        fn resolve_task(&self, _req: &ResolveTask) -> ResolveResult {
            self.resolve_result.clone()
        }

        fn build_command(&self, _req: &WorkerRequest) -> String {
            self.build_calls.fetch_add(1, Ordering::SeqCst);
            self.command.clone()
        }

        fn run_in_process(
            &self,
            _req: &WorkerRequest,
            ctx: &JobContext,
        ) -> impl std::future::Future<Output = InProcessOutcome> + Send {
            let behavior = self.in_process.clone();
            let ctx = ctx.clone();
            async move {
                match behavior {
                    Some(InProcessBehavior::EmitAndFinish) => {
                        ctx.emit_stdout("in-process stdout")
                            .await
                            .expect("emit stdout succeeds");
                        ctx.emit_report("report.txt", "text/plain", "report-body")
                            .await
                            .expect("emit report succeeds");
                        InProcessOutcome::Done {
                            exit_code: 0,
                            outputs: None,
                        }
                    }
                    Some(InProcessBehavior::InvalidReportOnly) => {
                        ctx.emit_report("../evil", "text/plain", "report-body")
                            .await
                            .expect("invalid report is ignored");
                        InProcessOutcome::Done {
                            exit_code: 0,
                            outputs: None,
                        }
                    }
                    None => InProcessOutcome::NotHandled,
                }
            }
        }
    }

    fn writer_pair() -> (SharedWriter, DuplexStream) {
        let (writer_stream, reader) = duplex(16 * 1024);
        let writer: SharedWriter = Arc::new(Mutex::new(Box::new(writer_stream)));
        (writer, reader)
    }

    async fn read_responses(reader: DuplexStream) -> Vec<WorkerResponse> {
        let mut lines = BufReader::new(reader).lines();
        let mut responses = Vec::new();
        while let Some(line) = lines.next_line().await.expect("read line") {
            responses.push(serde_json::from_str(&line).expect("decode response"));
        }
        responses
    }

    #[tokio::test]
    async fn emit_stdout_lines_writes_one_log_response_per_line() {
        let (writer, reader) = writer_pair();
        let ctx = JobContext::new("job-1".to_owned(), Arc::clone(&writer));

        ctx.emit_stdout_lines(["first".to_owned(), "second".to_owned()])
            .await
            .expect("batch emit succeeds");
        ctx.emit_stdout_lines(Vec::<String>::new())
            .await
            .expect("empty batch is a no-op");
        drop(ctx);
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log("job-1", LogStream::Stdout, "first"),
                WorkerResponse::log("job-1", LogStream::Stdout, "second"),
            ]
        );
    }

    #[tokio::test]
    async fn progress_is_silent_without_negotiation() {
        let (writer, reader) = writer_pair();
        let ctx = JobContext::new("job-1".to_owned(), Arc::clone(&writer));
        ctx.emit_progress(TaskProgress {
            pending: 4,
            ..TaskProgress::default()
        })
        .await
        .expect("disabled progress is a no-op");
        drop(ctx);
        drop(writer);

        assert!(read_responses(reader).await.is_empty());
    }

    #[tokio::test]
    async fn tracked_progress_emits_initial_and_final_absolute_snapshots() {
        let (writer, reader) = writer_pair();
        let ctx = JobContext::with_progress("job-1".to_owned(), Arc::clone(&writer), true);
        let progress = ItemProgress::new(2);

        ctx.run_with_progress(&progress, async {
            drop(progress.start_item());
            progress.start_item().skip();
        })
        .await
        .expect("tracked work succeeds");
        drop(ctx);
        drop(writer);

        assert_eq!(
            read_responses(reader).await,
            vec![
                WorkerResponse::progress(
                    "job-1",
                    TaskProgress {
                        pending: 2,
                        ..TaskProgress::default()
                    }
                ),
                WorkerResponse::progress(
                    "job-1",
                    TaskProgress {
                        completed: 2,
                        skipped: 1,
                        ..TaskProgress::default()
                    }
                ),
            ]
        );
    }

    #[tokio::test]
    async fn tracked_progress_emits_running_snapshot_at_rate_limited_boundary() {
        let (writer, reader) = writer_pair();
        let ctx = JobContext::with_progress("job-1".to_owned(), Arc::clone(&writer), true);
        let progress = ItemProgress::new(1);
        let release = Arc::new(tokio::sync::Notify::new());
        let controller = {
            let release = Arc::clone(&release);
            async move {
                tokio::time::sleep(Duration::from_millis(300)).await;
                release.notify_one();
            }
        };
        let work = async {
            let _item = progress.start_item();
            release.notified().await;
        };

        let (result, ()) = tokio::join!(ctx.run_with_progress(&progress, work), controller);
        result.expect("tracked work succeeds");
        drop(ctx);
        drop(writer);

        assert_eq!(
            read_responses(reader).await,
            vec![
                WorkerResponse::progress(
                    "job-1",
                    TaskProgress {
                        pending: 1,
                        ..TaskProgress::default()
                    }
                ),
                WorkerResponse::progress(
                    "job-1",
                    TaskProgress {
                        running: 1,
                        ..TaskProgress::default()
                    }
                ),
                WorkerResponse::progress(
                    "job-1",
                    TaskProgress {
                        completed: 1,
                        ..TaskProgress::default()
                    }
                ),
            ]
        );
    }

    struct JobSpecWorker;

    impl Worker for JobSpecWorker {
        fn resolve_task(&self, _req: &ResolveTask) -> ResolveResult {
            ResolveResult::accept()
        }

        fn build_command(&self, _req: &WorkerRequest) -> String {
            unreachable!("build_job is overridden")
        }

        fn build_job(&self, req: &WorkerRequest) -> Result<JobSpec, String> {
            if req.command == "fail-setup" {
                return Err("cannot prepare job: synthetic failure".to_owned());
            }
            Ok(JobSpec {
                program: "sh".to_owned(),
                args: vec!["-c".to_owned(), "echo \"$MARKER\"".to_owned()],
                env: std::collections::HashMap::from([(
                    "MARKER".to_owned(),
                    "from-job-spec".to_owned(),
                )]),
            })
        }
    }

    /// Runs `command` through a fresh `JobSpecWorker` and collects its
    /// responses, the shared round trip behind the `build_job` tests below.
    async fn run_job_spec_request(id: &str, command: &str) -> Vec<WorkerResponse> {
        let worker = Arc::new(JobSpecWorker);
        let shutdown = Arc::new(AtomicBool::new(false));
        let (writer, reader) = writer_pair();

        handle_request(
            WorkerRequest::new(id, command),
            worker,
            Arc::clone(&writer),
            shutdown,
            None,
        )
        .await
        .expect("handle request succeeds");
        drop(writer);
        read_responses(reader).await
    }

    #[tokio::test]
    async fn build_job_controls_program_args_and_env() {
        let responses = run_job_spec_request("j1", "anything").await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log("j1", LogStream::Stdout, "from-job-spec"),
                WorkerResponse::done("j1", 0),
            ]
        );
    }

    #[tokio::test]
    async fn build_job_error_fails_task_with_message_in_log() {
        let responses = run_job_spec_request("j2", "fail-setup").await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log(
                    "j2",
                    LogStream::Stderr,
                    "cannot prepare job: synthetic failure"
                ),
                WorkerResponse::done("j2", 1),
            ]
        );
    }

    #[tokio::test]
    async fn build_command_is_invoked_and_executed() {
        let worker = Arc::new(TestWorker::new("printf 'alpha\\n' && printf 'beta\\n' >&2"));
        let request = WorkerRequest::new("job-1", "ignored");
        let (writer, reader) = writer_pair();

        let status = run_one_job(&request, Arc::clone(&worker), &writer)
            .await
            .expect("job runs");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(status, 0);
        assert_eq!(worker.build_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            responses,
            vec![
                WorkerResponse::log("job-1", LogStream::Stdout, "alpha"),
                WorkerResponse::log("job-1", LogStream::Stderr, "beta"),
            ]
        );
    }

    #[tokio::test]
    async fn handle_request_emits_terminal_done_on_success() {
        let worker = Arc::new(TestWorker::new("printf 'hello\\n'"));
        let shutdown = Arc::new(AtomicBool::new(false));
        let request = WorkerRequest::new("pkg#task", "ignored");
        let (writer, reader) = writer_pair();

        handle_request(
            request,
            worker,
            Arc::clone(&writer),
            Arc::clone(&shutdown),
            None,
        )
        .await
        .expect("handle request succeeds");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log("pkg#task", LogStream::Stdout, "hello"),
                WorkerResponse::done("pkg#task", 0),
            ]
        );
        assert!(!shutdown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_request_emits_in_process_log_report_then_done() {
        let worker = Arc::new(
            TestWorker::new("echo should not run")
                .with_in_process(InProcessBehavior::EmitAndFinish),
        );
        let shutdown = Arc::new(AtomicBool::new(false));
        let request = WorkerRequest::new("pkg#task", "ignored");
        let (writer, reader) = writer_pair();

        handle_request(
            request,
            worker.clone(),
            Arc::clone(&writer),
            Arc::clone(&shutdown),
            None,
        )
        .await
        .expect("handle request succeeds");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log("pkg#task", LogStream::Stdout, "in-process stdout"),
                WorkerResponse::report("pkg#task", "report.txt", "text/plain", "report-body"),
                WorkerResponse::done("pkg#task", 0),
            ]
        );
        assert_eq!(worker.build_calls.load(Ordering::SeqCst), 0);
        assert!(!shutdown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn emit_report_rejects_invalid_filename() {
        let worker = Arc::new(
            TestWorker::new("echo should not run")
                .with_in_process(InProcessBehavior::InvalidReportOnly),
        );
        let shutdown = Arc::new(AtomicBool::new(false));
        let request = WorkerRequest::new("pkg#task", "ignored");
        let (writer, reader) = writer_pair();

        handle_request(
            request,
            worker.clone(),
            Arc::clone(&writer),
            Arc::clone(&shutdown),
            None,
        )
        .await
        .expect("handle request succeeds");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(
            responses,
            vec![
                WorkerResponse::log(
                    "pkg#task",
                    LogStream::Stderr,
                    "ignored invalid report filename: ../evil",
                ),
                WorkerResponse::done("pkg#task", 0),
            ]
        );
        assert_eq!(worker.build_calls.load(Ordering::SeqCst), 0);
        assert!(!shutdown.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn handle_request_emits_terminal_done_on_failure() {
        let worker = Arc::new(TestWorker::new("echo should not run"));
        let shutdown = Arc::new(AtomicBool::new(false));
        let request = WorkerRequest::new("pkg#task", "ignored")
            .with_cwd("/definitely/missing/luchta-worker-test");
        let (writer, reader) = writer_pair();

        handle_request(
            request,
            worker,
            Arc::clone(&writer),
            Arc::clone(&shutdown),
            None,
        )
        .await
        .expect("handle request succeeds after spawn failure");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(responses, vec![WorkerResponse::done("pkg#task", 1)]);
        assert!(!shutdown.load(Ordering::SeqCst));
    }

    /// Regression: a job child must NOT inherit the worker's protocol stdin
    /// (fd 0). If it did, a process in the job tree could flip the worker's
    /// control pipe to O_NONBLOCK (Node/libuv does this on the shared open file
    /// description), making the worker's next protocol read fail with EAGAIN
    /// ("Resource temporarily unavailable", os error 11) and killing the worker.
    /// `spawn_child` gives jobs `/dev/null` on stdin, so reading the child's
    /// stdin yields immediate EOF (empty) rather than blocking on or mutating an
    /// inherited pipe.
    #[cfg(unix)]
    #[tokio::test]
    async fn job_child_stdin_is_detached_from_worker_protocol_stdin() {
        // The child reads its own stdin to completion and echoes how many bytes
        // it saw. With `/dev/null` as stdin this is always 0 and returns at once.
        // If stdin were an inherited pipe with no data, `cat` would block forever
        // and this test would hang — so a prompt, "count: 0" result proves the
        // detach.
        let worker = Arc::new(TestWorker::new("printf 'count: %d\\n' \"$(cat | wc -c)\""));
        let request = WorkerRequest::new("job-1", "ignored");
        let (writer, reader) = writer_pair();

        let status = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            run_one_job(&request, Arc::clone(&worker), &writer),
        )
        .await
        .expect("job must not hang on inherited stdin")
        .expect("job runs");
        drop(writer);
        let responses = read_responses(reader).await;

        assert_eq!(status, 0);
        assert_eq!(
            responses,
            vec![WorkerResponse::log("job-1", LogStream::Stdout, "count: 0")]
        );
    }

    #[test]
    fn shell_single_quote_escapes_embedded_single_quotes() {
        assert_eq!(shell_single_quote("a'b"), r"'a'\''b'");
    }

    #[test]
    fn broken_pipe_errors_are_treated_as_pipe_shutdown() {
        assert!(is_pipe_shutdown_error(&std::io::Error::from(
            std::io::ErrorKind::BrokenPipe,
        )));
        assert!(
            WorkerError::from(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                .is_pipe_shutdown()
        );
        assert!(!is_pipe_shutdown_error(&std::io::Error::other("boom")));
    }

    /// In-process worker that fans its job out into two subtasks when offered,
    /// and runs inline otherwise.
    struct SubtaskWorker;

    impl Worker for SubtaskWorker {
        fn resolve_task(&self, _req: &ResolveTask) -> ResolveResult {
            ResolveResult::accept()
        }

        fn build_command(&self, _req: &WorkerRequest) -> String {
            unreachable!("subtask worker runs in process")
        }

        fn run_in_process(
            &self,
            _req: &WorkerRequest,
            ctx: &JobContext,
        ) -> impl std::future::Future<Output = InProcessOutcome> + Send {
            let ctx = ctx.clone();
            async move {
                let exit_code = match run_subtask_job(&ctx).await {
                    Ok(()) => 0,
                    Err(_) => 1,
                };
                InProcessOutcome::Done {
                    exit_code,
                    outputs: None,
                }
            }
        }
    }

    async fn run_subtask_job(ctx: &JobContext) -> Result<(), WorkerError> {
        if !ctx.subtasks_offered() {
            return ctx.emit_stdout("inline").await;
        }
        ctx.spawn_subtasks([SubtaskSpec::new("a", 1), SubtaskSpec::new("b", 2)])
            .await?;
        for _ in 0..2 {
            let Some(grant) = ctx.next_subtask_grant().await else {
                return ctx.emit_stdout("grant channel closed").await;
            };
            ctx.emit_stdout(format!("ran {} at {}", grant.key, grant.weight))
                .await?;
            ctx.subtask_done(&grant).await?;
        }
        Ok(())
    }

    /// Serve `SubtaskWorker` over in-memory pipes; returns the engine-side
    /// request writer and response lines.
    fn serve_subtask_worker() -> (
        DuplexStream,
        tokio::io::Lines<BufReader<DuplexStream>>,
        tokio::task::JoinHandle<Result<(), WorkerError>>,
    ) {
        let (engine_requests, worker_stdin) = duplex(16 * 1024);
        let (writer, reader) = writer_pair();
        let server = tokio::spawn(serve_worker(SubtaskWorker, worker_stdin, writer));
        (engine_requests, BufReader::new(reader).lines(), server)
    }

    async fn send_message(requests: &mut DuplexStream, message: WorkerMessage) {
        let mut line = serde_json::to_vec(&message).expect("encode message");
        line.push(b'\n');
        requests.write_all(&line).await.expect("write message");
    }

    async fn next_response(
        responses: &mut tokio::io::Lines<BufReader<DuplexStream>>,
    ) -> WorkerResponse {
        let line = tokio::time::timeout(Duration::from_secs(5), responses.next_line())
            .await
            .expect("response arrives in time")
            .expect("read response")
            .expect("response stream open");
        serde_json::from_str(&line).expect("decode response")
    }

    #[tokio::test]
    async fn offered_job_spawns_subtasks_receives_grants_and_completes() {
        let (mut requests, mut responses, server) = serve_subtask_worker();
        let request = WorkerRequest::new("parent", "ignored").with_subtasks(true);
        send_message(&mut requests, request.into()).await;

        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::spawn_subtasks(
                "parent",
                [SubtaskSpec::new("a", 1), SubtaskSpec::new("b", 2)]
            )
        );
        // An unknown parent's grant is ignored and doesn't disturb the job.
        send_message(
            &mut requests,
            WorkerMessage::RunSubtask(RunSubtask::new("stranger", "x", 1, 7)),
        )
        .await;
        send_message(
            &mut requests,
            WorkerMessage::RunSubtask(RunSubtask::new("parent", "b", 1, 8)),
        )
        .await;
        send_message(
            &mut requests,
            WorkerMessage::RunSubtask(RunSubtask::new("parent", "a", 1, MAX_SUBTASK_GRANT)),
        )
        .await;

        let mut rest = Vec::new();
        for _ in 0..5 {
            rest.push(next_response(&mut responses).await);
        }
        assert_eq!(
            rest,
            vec![
                WorkerResponse::log("parent", LogStream::Stdout, "ran b at 1"),
                WorkerResponse::subtask_done(&RunSubtask::new("parent", "b", 1, 8)),
                WorkerResponse::log("parent", LogStream::Stdout, "ran a at 1"),
                WorkerResponse::subtask_done(&RunSubtask::new("parent", "a", 1, MAX_SUBTASK_GRANT)),
                WorkerResponse::done("parent", 0),
            ]
        );
        drop(requests);
        server.await.expect("join").expect("worker exits cleanly");
    }

    #[tokio::test]
    async fn version_one_offer_is_answered_at_version_one_and_resume_is_ignored() {
        let (mut requests, mut responses, server) = serve_subtask_worker();
        let mut request = WorkerRequest::new("parent", "ignored");
        request.subtasks = Some(1);
        send_message(&mut requests, request.into()).await;
        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::spawn_subtasks_at(
                "parent",
                1,
                [SubtaskSpec::new("a", 1), SubtaskSpec::new("b", 2)]
            )
        );

        let resume = WorkerMessage::ResumeRun {
            id: "parent".to_owned(),
        };
        send_message(&mut requests, resume).await;
        let grant = RunSubtask::new("parent", "a", 1, 1);
        send_message(&mut requests, WorkerMessage::RunSubtask(grant.clone())).await;
        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::log("parent", LogStream::Stdout, "ran a at 1")
        );
        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::subtask_done(&grant)
        );
        drop(requests);
        server.await.expect("join").expect("worker exits cleanly");
    }

    #[tokio::test]
    async fn stdin_eof_closes_grant_channel_of_waiting_job() {
        let (mut requests, mut responses, server) = serve_subtask_worker();
        let request = WorkerRequest::new("parent", "ignored").with_subtasks(true);
        send_message(&mut requests, request.into()).await;
        assert!(matches!(
            next_response(&mut responses).await,
            WorkerResponse::SpawnSubtasks { .. }
        ));

        // The engine goes away before granting anything. The job must stop
        // waiting for grants instead of hanging the drain forever.
        drop(requests);

        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::log("parent", LogStream::Stdout, "grant channel closed")
        );
        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::done("parent", 0)
        );
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("worker exits after EOF")
            .expect("join")
            .expect("worker exits cleanly");
    }

    #[tokio::test]
    async fn job_without_offer_runs_inline() {
        let (mut requests, mut responses, server) = serve_subtask_worker();
        send_message(
            &mut requests,
            WorkerRequest::new("parent", "ignored").into(),
        )
        .await;

        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::log("parent", LogStream::Stdout, "inline")
        );
        assert_eq!(
            next_response(&mut responses).await,
            WorkerResponse::done("parent", 0)
        );
        drop(requests);
        server.await.expect("join").expect("worker exits cleanly");
    }

    #[tokio::test]
    async fn subtask_calls_fail_when_not_offered() {
        let (writer, _reader) = writer_pair();
        let ctx = JobContext::new("job-1".to_owned(), writer);

        assert!(!ctx.subtasks_offered());
        assert!(matches!(
            ctx.spawn_subtasks([SubtaskSpec::new("a", 1)]).await,
            Err(WorkerError::SubtasksNotOffered(id)) if id == "job-1"
        ));
        assert!(matches!(
            ctx.subtask_done(&RunSubtask::new("job-1", "a", 1, 1)).await,
            Err(WorkerError::SubtasksNotOffered(_))
        ));
        assert_eq!(ctx.next_subtask_grant().await, None);
    }

    /// In-process worker that finishes at once but leaks a clone of its job
    /// context, like a background task that outlives the job.
    #[derive(Default)]
    struct LeakingWorker {
        leaked: std::sync::Mutex<Option<JobContext>>,
    }

    impl Worker for LeakingWorker {
        fn resolve_task(&self, _req: &ResolveTask) -> ResolveResult {
            ResolveResult::accept()
        }

        fn build_command(&self, _req: &WorkerRequest) -> String {
            unreachable!("leaking worker runs in process")
        }

        fn run_in_process(
            &self,
            _req: &WorkerRequest,
            ctx: &JobContext,
        ) -> impl std::future::Future<Output = InProcessOutcome> + Send {
            *self.leaked.lock().expect("leak slot") = Some(ctx.clone());
            std::future::ready(InProcessOutcome::Done {
                exit_code: 0,
                outputs: None,
            })
        }
    }

    #[tokio::test]
    async fn subtask_frames_after_done_are_dropped() {
        let (writer, reader) = writer_pair();
        let (_sender, grants) = mpsc::unbounded_channel();
        let worker = Arc::new(LeakingWorker::default());
        handle_request(
            WorkerRequest::new("job-1", "ignored").with_subtasks(true),
            Arc::clone(&worker),
            Arc::clone(&writer),
            Arc::new(AtomicBool::new(false)),
            Some(grants),
        )
        .await
        .expect("handle request");
        let late = worker
            .leaked
            .lock()
            .expect("leak slot")
            .take()
            .expect("worker leaked its context");
        assert!(late.subtasks_offered());
        late.subtask_done(&RunSubtask::new("job-1", "a", 1, 3))
            .await
            .expect("late frame dropped quietly");
        late.spawn_subtasks([SubtaskSpec::new("b", 1)])
            .await
            .expect("late frame dropped quietly");
        drop((late, writer));

        let mut lines = BufReader::new(reader).lines();
        let mut seen = Vec::new();
        while let Some(line) = lines.next_line().await.expect("read") {
            seen.push(serde_json::from_str::<WorkerResponse>(&line).expect("decode"));
        }
        assert_eq!(seen, vec![WorkerResponse::done("job-1", 0)]);
    }

    #[test]
    fn registry_deregister_keeps_a_newer_registration_for_the_same_id() {
        let registry = SubtaskRegistry::default();
        let (first, _first_grants) = registry.register_parent("job");
        let (_second, mut second_grants) = registry.register_parent("job");

        registry.deregister("job", first);
        registry
            .deliver(RunSubtask::new("job", "a", 1, 1))
            .expect("newer registration still routed");

        assert_eq!(
            second_grants.try_recv().expect("grant delivered"),
            RunSubtask::new("job", "a", 1, 1)
        );
    }
}
