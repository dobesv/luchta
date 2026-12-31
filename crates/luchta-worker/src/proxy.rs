use std::collections::HashMap;
use std::process::{ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex as StdMutex,
};
use std::time::Duration;

use thiserror::Error;
use tokio::io::{stderr, stdout, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tokio::task::JoinHandle;
use tokio::time::timeout;

#[cfg(unix)]
use crate::delegate_groups::{wrapper_depth, DELEGATE_GROUPS, WRAPPER_DEPTH_ENV};
use crate::{WorkerMessage, WorkerResponse};

pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(not(unix))]
const REAPER_POLL_WAIT: Duration = Duration::from_millis(25);
/// Give exit-status monitor brief window to publish child exit before logging.
const EXIT_STATUS_POLL_WAIT: Duration = Duration::from_millis(25);
const EXIT_STATUS_POLL_ATTEMPTS: usize = 3;

pub type SharedWriter = Arc<Mutex<Box<dyn AsyncWrite + Unpin + Send>>>;
type SharedChildStdin = Arc<Mutex<ChildStdin>>;
type ChildSignaler =
    fn(
        Option<u32>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProxyError>> + Send>>;
type ResponseResult = Result<WorkerResponse, String>;
/// In-flight requests keyed by correlation id. Each entry holds the
/// `oneshot::Sender` half whose receiver the calling `send` future awaits, so a
/// response delivered before the caller parks can never be lost (the oneshot
/// buffers the single value). The reader task removes and fires the sender when
/// the matching response arrives.
type ResponseWaiters = Arc<Mutex<HashMap<String, oneshot::Sender<ResponseResult>>>>;

fn is_terminal_response(response: &WorkerResponse) -> bool {
    matches!(
        response,
        WorkerResponse::Resolved { .. } | WorkerResponse::Done { .. }
    )
}
#[derive(Clone)]
struct DelegateLifecycle {
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    shutting_down: Arc<AtomicBool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DelegateArgvSplit {
    pub stage_args: Vec<String>,
    pub delegate_command: Vec<String>,
}

pub fn split_delegate_argv<I, S>(args: I) -> DelegateArgvSplit
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut stage_args = Vec::new();
    let mut delegate_command = Vec::new();
    let mut seen_split = false;

    for arg in args {
        let arg = arg.into();
        if seen_split {
            delegate_command.push(arg);
        } else if arg == "--" {
            seen_split = true;
        } else {
            stage_args.push(arg);
        }
    }

    DelegateArgvSplit {
        stage_args,
        delegate_command,
    }
}

pub fn split_current_process_argv() -> DelegateArgvSplit {
    split_delegate_argv(std::env::args())
}

pub struct DelegateHandle {
    delegate_command: Vec<String>,
    state: Mutex<Option<DelegateState>>,
    stdout_writer: SharedWriter,
    stderr_writer: SharedWriter,
    stderr_prefix: Option<String>,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    shutting_down: Arc<AtomicBool>,
}

struct DelegateState {
    child: Arc<Mutex<Option<Child>>>,
    child_pid: Option<u32>,
    stdin: SharedChildStdin,
    waiters: ResponseWaiters,
    stdout_task: tokio::task::JoinHandle<Result<(), ProxyError>>,
    stderr_task: tokio::task::JoinHandle<Result<(), ProxyError>>,
    reaper_task: tokio::task::JoinHandle<()>,
}

/// A failed write to a [`RawDelegate`]'s stdin: the error and when the
/// writer hit it, so a reader that notices later can still time its grace
/// period from the failure itself.
#[derive(Debug)]
pub struct StdinFailure {
    pub error: String,
    pub at: tokio::time::Instant,
}

pub struct RawDelegate {
    state: Arc<Mutex<Option<RawDelegateState>>>,
    stdin_tx: StdMutex<Option<mpsc::UnboundedSender<String>>>,
    stdout_rx: Option<mpsc::Receiver<String>>,
    /// Fires once if writing to the delegate's stdin fails. [`RawDelegate::send_line`]
    /// only enqueues, so this is how a caller learns that a line it was told
    /// was sent never reached the delegate.
    stdin_failure: Option<oneshot::Receiver<StdinFailure>>,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    shutting_down: Arc<AtomicBool>,
}

struct RawDelegateState {
    child: Arc<Mutex<Option<Child>>>,
    child_pid: Option<u32>,
    command: Vec<String>,
    /// Where shutdown reports output it had to discard.
    stderr_writer: SharedWriter,
    stdin_task: JoinHandle<Result<(), ProxyError>>,
    stdout_task: JoinHandle<Result<(), ProxyError>>,
    stderr_task: JoinHandle<Result<(), ProxyError>>,
    reaper_task: tokio::task::JoinHandle<()>,
}

impl DelegateHandle {
    pub fn new(delegate_command: Vec<String>) -> Self {
        Self::with_stderr_prefix(delegate_command, None)
    }

    pub fn with_stderr_prefix(
        delegate_command: Vec<String>,
        stderr_prefix: Option<String>,
    ) -> Self {
        let stdout_writer: SharedWriter = Arc::new(Mutex::new(Box::new(stdout())));
        let stderr_writer: SharedWriter = Arc::new(Mutex::new(Box::new(stderr())));
        Self::with_writers(
            delegate_command,
            stdout_writer,
            stderr_writer,
            stderr_prefix,
        )
    }

    pub fn with_writers(
        delegate_command: Vec<String>,
        stdout_writer: SharedWriter,
        stderr_writer: SharedWriter,
        stderr_prefix: Option<String>,
    ) -> Self {
        Self {
            delegate_command,
            state: Mutex::new(None),
            stdout_writer,
            stderr_writer,
            stderr_prefix,
            exit_status: Arc::new(Mutex::new(None)),
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Forwards `message` to the delegate and waits for its correlated response.
    ///
    /// No response timeout is applied: a `Run` can legitimately stream `Log`
    /// lines for a long time before its terminal `Done`, so bounding it here
    /// would kill long-running builds. Delegate *death* is still handled — when
    /// the delegate's stdout closes, every in-flight waiter is failed with
    /// [`ProxyError::DelegateClosed`] (no hang). For paths where the delegate
    /// must respond promptly (e.g. graph-build `resolve`), use
    /// [`DelegateHandle::send_with_timeout`].
    pub async fn send(&self, message: WorkerMessage) -> Result<WorkerResponse, ProxyError> {
        self.send_inner(message, None).await
    }

    /// Like [`send`](DelegateHandle::send) but fails with
    /// [`ProxyError::ResponseTimeout`] if no response arrives within `timeout`.
    ///
    /// Use this for `resolve` forwards (graph-build must not hang on a delegate
    /// that is alive but silent/deadlocked).
    pub async fn send_with_timeout(
        &self,
        message: WorkerMessage,
        timeout: Duration,
    ) -> Result<WorkerResponse, ProxyError> {
        self.send_inner(message, Some(timeout)).await
    }

    async fn send_inner(
        &self,
        message: WorkerMessage,
        response_timeout: Option<Duration>,
    ) -> Result<WorkerResponse, ProxyError> {
        // This handle relays the delegate's subtask frames through this
        // crate's types, so never offer more than it can relay.
        let message = message.clamp_subtask_offer();
        let state = self.ensure_spawned().await?;
        let (response_tx, response_rx) = oneshot::channel::<ResponseResult>();
        let id = message.id().to_owned();

        {
            let mut waiters = state.waiters.lock().await;
            if waiters.insert(id.clone(), response_tx).is_some() {
                return Err(ProxyError::DuplicateInflightId(id));
            }
        }

        let line = serde_json::to_string(&message)?;
        if let Err(_error) = write_stdin_line(&state.stdin, &line).await {
            // Drop our registration so the reader doesn't try to deliver later.
            state.waiters.lock().await.remove(&id);
            return Err(self.delegate_closed_error().await);
        }

        // The oneshot buffers the single value, so a response delivered by the
        // reader before we park here is still received (no lost-wakeup race).
        let received = match response_timeout {
            Some(limit) => match timeout(limit, response_rx).await {
                Ok(received) => received,
                Err(_) => {
                    // Abandon the waiter so a late reader delivery is dropped.
                    state.waiters.lock().await.remove(&id);
                    return Err(ProxyError::ResponseTimeout(id));
                }
            },
            None => response_rx.await,
        };

        match received {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(message)) => Err(ProxyError::DelegateClosed(message)),
            // Sender dropped without sending (reader task gone/aborted).
            Err(_) => Err(ProxyError::DelegateClosed(
                "delegate response channel closed".to_owned(),
            )),
        }
    }

    /// Writes a continuation of an in-flight job (`runSubtask` or `resumeRun`) to
    /// the delegate without registering a response waiter.
    ///
    /// Continuations share their parent's id, so going through
    /// [`send`](DelegateHandle::send) would fail with
    /// [`ProxyError::DuplicateInflightId`] or, worse, replace the parent's
    /// waiter. The delegate is never spawned here: a continuation for a
    /// delegate that isn't running has no parent to continue, so it fails with
    /// [`ProxyError::DelegateClosed`]. The message is forwarded whether or not
    /// this proxy still has a waiter for the id; the end worker ignores
    /// continuations of jobs it doesn't know.
    pub async fn send_continuation(&self, message: &WorkerMessage) -> Result<(), ProxyError> {
        let stdin = self.running_stdin().await?;
        let line = serde_json::to_string(message)?;
        match write_stdin_line(&stdin, &line).await {
            Ok(()) => Ok(()),
            Err(_error) => Err(self.delegate_closed_error().await),
        }
    }

    async fn running_stdin(&self) -> Result<SharedChildStdin, ProxyError> {
        match self.state.lock().await.as_ref() {
            Some(state) => Ok(Arc::clone(&state.stdin)),
            None => Err(ProxyError::DelegateClosed(
                "delegate not running".to_owned(),
            )),
        }
    }

    async fn delegate_closed_error(&self) -> ProxyError {
        let message = match self.exit_status().await {
            Some(status) => format!("delegate stdout closed (delegate exit: {status})"),
            None => "delegate stdout closed".to_owned(),
        };
        ProxyError::DelegateClosed(message)
    }

    async fn ensure_spawned(&self) -> Result<SpawnedDelegate, ProxyError> {
        let mut state_guard = self.state.lock().await;
        if let Some(state) = state_guard.as_mut() {
            return Ok(SpawnedDelegate {
                stdin: Arc::clone(&state.stdin),
                waiters: Arc::clone(&state.waiters),
            });
        }

        *self.exit_status.lock().await = None;
        self.shutting_down.store(false, Ordering::SeqCst);

        let mut child = spawn_delegate_child(&self.delegate_command)?;
        let child_pid = child.id();
        let stdin = Arc::new(Mutex::new(
            child.stdin.take().ok_or(ProxyError::MissingPipe("stdin"))?,
        ));
        let stdout = child
            .stdout
            .take()
            .ok_or(ProxyError::MissingPipe("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ProxyError::MissingPipe("stderr"))?;
        let child = Arc::new(Mutex::new(Some(child)));
        let waiters: ResponseWaiters = Arc::new(Mutex::new(HashMap::new()));
        let lifecycle = DelegateLifecycle {
            exit_status: Arc::clone(&self.exit_status),
            shutting_down: Arc::clone(&self.shutting_down),
        };
        let stdout_ctx = DelegateStdoutCtx {
            waiters: Arc::clone(&waiters),
            writer: Arc::clone(&self.stdout_writer),
            stderr_writer: Arc::clone(&self.stderr_writer),
            stderr_prefix: self.stderr_prefix.clone(),
            delegate_command: self.delegate_command.clone(),
            lifecycle,
        };
        let stdout_task = tokio::spawn(read_delegate_stdout(
            BufReader::new(stdout).lines(),
            stdout_ctx,
        ));
        let stderr_task = tokio::spawn(forward_delegate_stderr(
            BufReader::new(stderr).lines(),
            Arc::clone(&self.stderr_writer),
            self.stderr_prefix.clone(),
        ));
        let reaper_task = tokio::spawn(reap_delegate_child(
            Arc::clone(&child),
            Arc::clone(&self.exit_status),
        ));

        *state_guard = Some(DelegateState {
            child,
            child_pid,
            stdin: Arc::clone(&stdin),
            waiters: Arc::clone(&waiters),
            stdout_task,
            stderr_task,
            reaper_task,
        });

        Ok(SpawnedDelegate { stdin, waiters })
    }

    pub fn delegate_command(&self) -> &[String] {
        &self.delegate_command
    }

    pub async fn exit_status(&self) -> Option<ExitStatus> {
        self.exit_status.lock().await.as_ref().copied()
    }

    /// Forwards a `runSubtask` or `resumeRun` with [`send_continuation`](Self::send_continuation),
    /// describing a failure the way middleware reports other delegate errors.
    pub async fn forward_continuation(&self, message: &WorkerMessage) -> Result<(), String> {
        match self.send_continuation(message).await {
            Ok(()) => Ok(()),
            Err(error) => Err(self
                .failure_message(
                    &format!("delegate failed to accept {}", message.kind()),
                    error,
                )
                .await),
        }
    }

    /// Format a diagnostic for a delegate failure with command and exit status.
    pub async fn failure_message(&self, context: &str, error: ProxyError) -> String {
        let exit = match self.exit_status().await {
            Some(status) => status.to_string(),
            None => "<unknown>".to_owned(),
        };
        format!(
            "{context}: command={:?}, exit={}, error={}",
            self.delegate_command(),
            exit,
            error
        )
    }

    pub async fn shutdown(&self) -> Result<(), ProxyError> {
        let state = self.state.lock().await.take();
        if let Some(state) = state {
            shutdown_delegate(
                state,
                Arc::clone(&self.exit_status),
                Arc::clone(&self.shutting_down),
            )
            .await?;
        }
        Ok(())
    }
}

impl RawDelegate {
    pub fn spawn(command: Vec<String>) -> Result<Self, ProxyError> {
        Self::spawn_with_stderr(command, default_shared_stderr_writer())
    }

    pub fn spawn_with_stderr(
        command: Vec<String>,
        stderr_writer: SharedWriter,
    ) -> Result<Self, ProxyError> {
        let mut child = spawn_delegate_child(&command)?;
        let child_pid = child.id();
        let stdin = child.stdin.take().ok_or(ProxyError::MissingPipe("stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or(ProxyError::MissingPipe("stdout"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or(ProxyError::MissingPipe("stderr"))?;

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let (stdout_tx, stdout_rx) = mpsc::channel(64);
        let child = Arc::new(Mutex::new(Some(child)));
        let exit_status = Arc::new(Mutex::new(None));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let (failure_tx, failure_rx) = oneshot::channel();
        let stdin_task = tokio::spawn(async move {
            let result = drain_raw_stdin(stdin, stdin_rx).await;
            if let Err(error) = &result {
                let _ = failure_tx.send(StdinFailure {
                    error: error.to_string(),
                    at: tokio::time::Instant::now(),
                });
            }
            result
        });
        let stdout_task = tokio::spawn(read_raw_stdout(stdout, stdout_tx));
        let stderr_task = tokio::spawn(forward_raw_stderr(stderr, Arc::clone(&stderr_writer)));
        let reaper_task = tokio::spawn(reap_delegate_child(
            Arc::clone(&child),
            Arc::clone(&exit_status),
        ));

        Ok(Self {
            state: Arc::new(Mutex::new(Some(RawDelegateState {
                child,
                child_pid,
                command,
                stderr_writer,
                stdin_task,
                stdout_task,
                stderr_task,
                reaper_task,
            }))),
            stdin_tx: StdMutex::new(Some(stdin_tx)),
            stdout_rx: Some(stdout_rx),
            stdin_failure: Some(failure_rx),
            exit_status,
            shutting_down,
        })
    }

    pub fn take_stdout(&mut self) -> Option<mpsc::Receiver<String>> {
        self.stdout_rx.take()
    }

    /// Takes the receiver that resolves with the failure if a write to the
    /// delegate's stdin fails. It is dropped without a value when the writer
    /// stops cleanly (stdin closed or the delegate shut down).
    pub fn take_stdin_failure(&mut self) -> Option<oneshot::Receiver<StdinFailure>> {
        self.stdin_failure.take()
    }

    pub fn send_line(&self, line: String) -> Result<(), ProxyError> {
        let Some(stdin_tx) = self
            .stdin_tx
            .lock()
            .map_err(|_| ProxyError::StdinChannelPoisoned)?
            .as_ref()
            .cloned()
        else {
            return Err(ProxyError::StdinClosed);
        };

        // The writer only drops its receiver after a failed write; closing
        // stdin on purpose takes the sender above instead.
        stdin_tx
            .send(line)
            .map_err(|_| ProxyError::StdinWriterFailed)
    }

    pub async fn close_stdin(&self) {
        if let Ok(mut guard) = self.stdin_tx.lock() {
            guard.take();
        }
    }

    pub async fn exit_status(&self) -> Option<ExitStatus> {
        self.exit_status.lock().await.as_ref().copied()
    }

    pub async fn shutdown(self) -> Result<(), ProxyError> {
        self.close_stdin().await;
        let state = self.state.lock().await.take();
        if let Some(state) = state {
            shutdown_raw_delegate(
                state,
                Arc::clone(&self.exit_status),
                Arc::clone(&self.shutting_down),
            )
            .await?;
        }
        Ok(())
    }
}

struct SpawnedDelegate {
    stdin: SharedChildStdin,
    waiters: ResponseWaiters,
}

struct DelegateStdoutCtx {
    waiters: ResponseWaiters,
    writer: SharedWriter,
    stderr_writer: SharedWriter,
    stderr_prefix: Option<String>,
    delegate_command: Vec<String>,
    lifecycle: DelegateLifecycle,
}

async fn write_stdin_line(stdin: &SharedChildStdin, line: &str) -> std::io::Result<()> {
    let mut stdin = stdin.lock().await;
    stdin.write_all(line.as_bytes()).await?;
    stdin.write_all(b"\n").await?;
    stdin.flush().await
}

fn spawn_delegate_child(delegate_command: &[String]) -> Result<Child, ProxyError> {
    let program = delegate_command
        .first()
        .cloned()
        .ok_or(ProxyError::MissingDelegateCommand)?;
    let mut command = Command::new(program);
    command.args(delegate_command.iter().skip(1));
    command.stdin(Stdio::piped());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    #[cfg(unix)]
    {
        command.process_group(0);
        let depth = wrapper_depth().saturating_add(1);
        command.env(WRAPPER_DEPTH_ENV, depth.to_string());
        DELEGATE_GROUPS.spawn(&mut command)
    }
    #[cfg(not(unix))]
    Ok(command.spawn()?)
}

async fn read_delegate_stdout(
    mut lines: tokio::io::Lines<BufReader<ChildStdout>>,
    ctx: DelegateStdoutCtx,
) -> Result<(), ProxyError> {
    loop {
        let line = match lines.next_line().await {
            Ok(Some(line)) => line,
            Ok(None) => {
                handle_delegate_stdout_eof(&ctx).await?;
                return Ok(());
            }
            Err(error) => return handle_delegate_stdout_read_error(&ctx, error).await,
        };

        process_delegate_line(line, &ctx).await?;
    }
}

async fn handle_delegate_stdout_eof(ctx: &DelegateStdoutCtx) -> Result<(), ProxyError> {
    let status = best_effort_exit_status(&ctx.lifecycle.exit_status).await;
    let has_in_flight_waiters = !ctx.waiters.lock().await.is_empty();
    let shutting_down = ctx.lifecycle.shutting_down.load(Ordering::SeqCst);
    let dirty = has_in_flight_waiters || (!shutting_down && status.is_none_or(|s| !s.success()));
    if dirty {
        log_delegate_failure(
            &ctx.stderr_writer,
            ctx.stderr_prefix.as_deref(),
            &ctx.delegate_command,
            status,
        )
        .await?;
    }
    fail_all_waiters(&ctx.waiters, "delegate stdout closed".to_owned()).await;
    Ok(())
}

async fn handle_delegate_stdout_read_error(
    ctx: &DelegateStdoutCtx,
    error: std::io::Error,
) -> Result<(), ProxyError> {
    log_delegate_failure(
        &ctx.stderr_writer,
        ctx.stderr_prefix.as_deref(),
        &ctx.delegate_command,
        best_effort_exit_status(&ctx.lifecycle.exit_status).await,
    )
    .await?;
    fail_all_waiters(
        &ctx.waiters,
        format!("delegate stdout read failed: {error}"),
    )
    .await;
    Err(error.into())
}

async fn process_delegate_line(line: String, ctx: &DelegateStdoutCtx) -> Result<(), ProxyError> {
    let response = parse_delegate_response(&line, ctx).await?;
    if let Err(error) = write_worker_response(&ctx.writer, &response).await {
        fail_all_waiters(&ctx.waiters, format!("proxy stdout write failed: {error}")).await;
        return Err(error);
    }
    deliver_terminal_response(&ctx.waiters, response).await;
    Ok(())
}

async fn parse_delegate_response(
    line: &str,
    ctx: &DelegateStdoutCtx,
) -> Result<WorkerResponse, ProxyError> {
    match serde_json::from_str(line) {
        Ok(response) => Ok(response),
        Err(error) => {
            log_delegate_failure(
                &ctx.stderr_writer,
                ctx.stderr_prefix.as_deref(),
                &ctx.delegate_command,
                best_effort_exit_status(&ctx.lifecycle.exit_status).await,
            )
            .await?;
            fail_all_waiters(
                &ctx.waiters,
                format!("delegate stdout contained invalid JSON: {error}"),
            )
            .await;
            Err(error.into())
        }
    }
}

async fn deliver_terminal_response(waiters: &ResponseWaiters, response: WorkerResponse) {
    if is_terminal_response(&response) {
        let waiter = { waiters.lock().await.remove(response.id()) };
        if let Some(waiter) = waiter {
            // Receiver may have gone away (caller cancelled); ignore that.
            let _ = waiter.send(Ok(response));
        }
    }
}

#[cfg(unix)]
async fn reap_delegate_child(
    child: Arc<Mutex<Option<Child>>>,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
) {
    let child = {
        let mut child_guard = child.lock().await;
        child_guard.take()
    };
    let Some(mut child) = child else {
        return;
    };

    let child_pid = child.id();
    let status = child.wait().await;
    // No await in between: once reaped, the pid can be reused.
    DELEGATE_GROUPS.forget(child_pid);
    if let Ok(status) = status {
        *exit_status.lock().await = Some(status);
    }
}

#[cfg(not(unix))]
async fn reap_delegate_child(
    child: Arc<Mutex<Option<Child>>>,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
) {
    loop {
        let status = {
            let mut child_guard = child.lock().await;
            let Some(child) = child_guard.as_mut() else {
                return;
            };
            match child.try_wait() {
                Ok(Some(status)) => {
                    child_guard.take();
                    Some(status)
                }
                Ok(None) => None,
                Err(_) => None,
            }
        };

        if let Some(status) = status {
            *exit_status.lock().await = Some(status);
            return;
        }

        tokio::time::sleep(REAPER_POLL_WAIT).await;
    }
}

async fn log_delegate_failure(
    writer: &SharedWriter,
    prefix: Option<&str>,
    delegate_command: &[String],
    status: Option<ExitStatus>,
) -> Result<(), ProxyError> {
    let exit = match status {
        Some(status) => status.to_string(),
        None => "<unknown>".to_owned(),
    };
    let rendered = match prefix {
        Some(prefix) => {
            format!("{prefix}delegate process failed: command={delegate_command:?} exit={exit}")
        }
        None => format!("delegate process failed: command={delegate_command:?} exit={exit}"),
    };
    let mut writer = writer.lock().await;
    writer.write_all(rendered.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn best_effort_exit_status(
    exit_status: &Arc<Mutex<Option<ExitStatus>>>,
) -> Option<ExitStatus> {
    for attempt in 0..=EXIT_STATUS_POLL_ATTEMPTS {
        if let Ok(status_guard) = exit_status.try_lock() {
            if let Some(status) = *status_guard {
                return Some(status);
            }
        }

        if attempt < EXIT_STATUS_POLL_ATTEMPTS {
            tokio::time::sleep(EXIT_STATUS_POLL_WAIT).await;
        }
    }

    exit_status.lock().await.as_ref().copied()
}

async fn drain_raw_stdin(
    mut stdin: ChildStdin,
    mut lines: mpsc::UnboundedReceiver<String>,
) -> Result<(), ProxyError> {
    while let Some(line) = lines.recv().await {
        stdin.write_all(line.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.flush().await?;
    }
    Ok(())
}

async fn read_raw_stdout(
    stdout: ChildStdout,
    stdout_tx: mpsc::Sender<String>,
) -> Result<(), ProxyError> {
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines.next_line().await? {
        if stdout_tx.send(line).await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn forward_delegate_stderr(
    mut lines: tokio::io::Lines<BufReader<ChildStderr>>,
    writer: SharedWriter,
    prefix: Option<String>,
) -> Result<(), ProxyError> {
    while let Some(line) = lines.next_line().await? {
        let rendered = match &prefix {
            Some(prefix) => format!("{prefix}{line}"),
            None => line,
        };
        let mut writer = writer.lock().await;
        writer.write_all(rendered.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
    Ok(())
}

async fn forward_raw_stderr(
    stderr_pipe: ChildStderr,
    writer: SharedWriter,
) -> Result<(), ProxyError> {
    forward_delegate_stderr(BufReader::new(stderr_pipe).lines(), writer, None).await
}

fn default_shared_stderr_writer() -> SharedWriter {
    Arc::new(Mutex::new(Box::new(stderr())))
}

/// Serialize one worker response as JSONL and flush it atomically with respect
/// to other writers sharing the same output stream.
pub async fn write_worker_response(
    writer: &SharedWriter,
    response: &WorkerResponse,
) -> Result<(), ProxyError> {
    let line = serde_json::to_string(response)?;
    let mut writer = writer.lock().await;
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

async fn shutdown_delegate(
    state: DelegateState,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    shutting_down: Arc<AtomicBool>,
) -> Result<(), ProxyError> {
    drop(state.stdin);

    shutting_down.store(true, Ordering::SeqCst);
    shutdown_delegate_process(
        &state.child,
        state.child_pid,
        Arc::clone(&exit_status),
        state.reaper_task,
    )
    .await?;

    state.stdout_task.await??;
    state.stderr_task.await??;
    Ok(())
}

async fn wait_for_delegate_exit(
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    mut exit_status_rx: watch::Receiver<Option<ExitStatus>>,
    timeout_duration: Duration,
) -> Result<Option<ExitStatus>, tokio::time::error::Elapsed> {
    timeout(timeout_duration, async move {
        if let Some(status) = *exit_status_rx.borrow() {
            return Some(status);
        }
        if let Some(status) = *exit_status.lock().await {
            return Some(status);
        }

        loop {
            if exit_status_rx.changed().await.is_err() {
                return *exit_status_rx.borrow();
            }
            if let Some(status) = *exit_status_rx.borrow() {
                return Some(status);
            }
        }
    })
    .await
}

async fn shutdown_delegate_process(
    child: &Arc<Mutex<Option<Child>>>,
    child_pid: Option<u32>,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    reaper_task: tokio::task::JoinHandle<()>,
) -> Result<(), ProxyError> {
    let (exit_status_tx, exit_status_rx) = watch::channel(None);
    let monitor_task = tokio::spawn(monitor_delegate_exit(
        Arc::clone(&exit_status),
        exit_status_tx,
        reaper_task,
    ));

    signal_delegate(child, child_pid, terminate_child).await?;
    let timed_out =
        wait_for_delegate_exit(Arc::clone(&exit_status), exit_status_rx, SHUTDOWN_TIMEOUT)
            .await
            .is_err();
    if timed_out {
        signal_delegate(child, child_pid, kill_child).await?;
    }
    await_delegate_exit_monitor(monitor_task).await;

    Ok(())
}

async fn signal_delegate(
    child: &Arc<Mutex<Option<Child>>>,
    child_pid: Option<u32>,
    signaler: ChildSignaler,
) -> Result<(), ProxyError> {
    #[cfg(unix)]
    {
        let _ = child;
        signaler(child_pid).await
    }
    #[cfg(not(unix))]
    {
        let _ = child_pid;
        let _ = signaler;
        let mut child_guard = child.lock().await;
        let Some(child) = child_guard.as_mut() else {
            return Ok(());
        };
        child.start_kill()?;
        Ok(())
    }
}

async fn monitor_delegate_exit(
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    exit_status_tx: watch::Sender<Option<ExitStatus>>,
    reaper_task: tokio::task::JoinHandle<()>,
) {
    let _ = reaper_task.await;
    let status = *exit_status.lock().await;
    let _ = exit_status_tx.send(status);
}

async fn await_delegate_exit_monitor(monitor_task: tokio::task::JoinHandle<()>) {
    let _ = monitor_task.await;
}

async fn shutdown_raw_delegate(
    state: RawDelegateState,
    exit_status: Arc<Mutex<Option<ExitStatus>>>,
    shutting_down: Arc<AtomicBool>,
) -> Result<(), ProxyError> {
    state.stdin_task.abort();
    shutting_down.store(true, Ordering::SeqCst);
    shutdown_delegate_process(
        &state.child,
        state.child_pid,
        Arc::clone(&exit_status),
        state.reaper_task,
    )
    .await?;

    finish_raw_stdout(state.stdout_task, &state.command, &state.stderr_writer).await?;
    state.stderr_task.await??;
    Ok(())
}

/// Once the delegate is gone its stdout hits EOF, and the reader finishes as
/// soon as the holder of the line receiver takes the last lines. That holder
/// may be the very caller shutting the delegate down (a router waiting here
/// while its own event queue is full), so the reader could sit on a full
/// channel forever. Give it a moment, then abort it: the delegate is dead, and
/// whatever is left in the pipe belongs to a generation being torn down. The
/// abort is logged, since it drops output the delegate wrote.
const RAW_STDOUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

async fn finish_raw_stdout(
    mut stdout_task: JoinHandle<Result<(), ProxyError>>,
    command: &[String],
    stderr_writer: &SharedWriter,
) -> Result<(), ProxyError> {
    match timeout(RAW_STDOUT_DRAIN_TIMEOUT, &mut stdout_task).await {
        Ok(joined) => joined?,
        Err(_) => {
            stdout_task.abort();
            log_discarded_raw_stdout(command, stderr_writer).await;
            Ok(())
        }
    }
}

/// Best effort: shutdown goes ahead even if stderr is gone.
async fn log_discarded_raw_stdout(command: &[String], stderr_writer: &SharedWriter) {
    let message = format!(
        "delegate stdout was not taken within {RAW_STDOUT_DRAIN_TIMEOUT:?} of shutdown; discarding its remaining output: command={command:?}\n"
    );
    let mut writer = stderr_writer.lock().await;
    let _ = writer.write_all(message.as_bytes()).await;
    let _ = writer.flush().await;
}

#[cfg(unix)]
fn terminate_child(
    child_pid: Option<u32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProxyError>> + Send>> {
    Box::pin(async move {
        let id = child_pid.ok_or(ProxyError::MissingChildId)? as i32;
        DELEGATE_GROUPS.terminate(id)
    })
}

#[cfg(unix)]
fn kill_child(
    child_pid: Option<u32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProxyError>> + Send>> {
    Box::pin(async move {
        let id = child_pid.ok_or(ProxyError::MissingChildId)? as i32;
        nix_killpg(id, libc::SIGKILL)?;
        Ok(())
    })
}

#[cfg(unix)]
pub(crate) fn nix_killpg(pgid: i32, signal: i32) -> Result<(), ProxyError> {
    let result = unsafe { libc::kill(-pgid, signal) };
    if result == 0 {
        return Ok(());
    }

    let error = std::io::Error::last_os_error();
    if is_process_group_gone(error.raw_os_error(), cfg!(target_vendor = "apple")) {
        Ok(())
    } else {
        Err(ProxyError::Io(error))
    }
}

/// Whether a failed `kill(-pgid)` just means the group has no members left,
/// which is a normal shutdown outcome for a delegate that already exited.
///
/// POSIX reports that as ESRCH. Darwin instead reports EPERM while the group
/// record still exists but holds no live process (Apple FB21938996), so a
/// fast-exiting delegate that the reaper collects before shutdown signals it
/// would otherwise fail the shutdown. `apple` is passed in rather than read
/// from `cfg!` here so both platform behaviors stay testable everywhere.
#[cfg(unix)]
pub(crate) fn is_process_group_gone(errno: Option<i32>, apple: bool) -> bool {
    match errno {
        Some(libc::ESRCH) => true,
        Some(libc::EPERM) => apple,
        _ => false,
    }
}

// Windows has no process-group signalling equivalent to SIGTERM/SIGKILL, so both
// the graceful and forceful paths fall back to `Child::start_kill`, which issues
// a direct termination request to the child process itself.
#[cfg(windows)]
fn terminate_child(
    child_pid: Option<u32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProxyError>> + Send>> {
    let _ = child_pid;
    Box::pin(async move { Ok(()) })
}

#[cfg(windows)]
fn kill_child(
    child_pid: Option<u32>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), ProxyError>> + Send>> {
    let _ = child_pid;
    Box::pin(async move { Ok(()) })
}

async fn fail_all_waiters(waiters: &ResponseWaiters, message: String) {
    let senders = {
        let mut waiters = waiters.lock().await;
        waiters.drain().map(|(_, tx)| tx).collect::<Vec<_>>()
    };

    for sender in senders {
        let _ = sender.send(Err(message.clone()));
    }
}

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("delegate command missing after -- separator")]
    MissingDelegateCommand,
    #[error("missing child pipe: {0}")]
    MissingPipe(&'static str),
    #[error("delegate not started: the wrapper is shutting down")]
    ShuttingDown,
    #[error("missing child id")]
    MissingChildId,
    #[error("duplicate in-flight id: {0}")]
    DuplicateInflightId(String),
    #[error("delegate closed before responding: {0}")]
    DelegateClosed(String),
    #[error("delegate response timed out: {0}")]
    ResponseTimeout(String),
    #[error("stdin forwarding channel already closed")]
    StdinClosed,
    #[error("stdin writer stopped after a write to the delegate failed")]
    StdinWriterFailed,
    #[error("stdin forwarding channel mutex poisoned")]
    StdinChannelPoisoned,
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("join error: {0}")]
    Join(#[from] tokio::task::JoinError),
}

impl Drop for DelegateHandle {
    fn drop(&mut self) {
        let Ok(mut guard) = self.state.try_lock() else {
            return;
        };
        let Some(state) = guard.take() else {
            return;
        };

        // Best-effort cleanup in Drop: never await, never panic, never block.
        if let Ok(mut child_guard) = state.child.try_lock() {
            if let Some(child) = child_guard.as_mut() {
                let _ = child.start_kill();
            }
        }
        state.stdout_task.abort();
        state.stderr_task.abort();
        state.reaper_task.abort();
    }
}

impl Drop for RawDelegate {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.stdin_tx.lock() {
            guard.take();
        }

        let Ok(mut state_guard) = self.state.try_lock() else {
            return;
        };
        let Some(state) = state_guard.take() else {
            return;
        };

        // Best-effort cleanup only: no await in Drop.
        if let Ok(mut child_guard) = state.child.try_lock() {
            if let Some(child) = child_guard.as_mut() {
                let _ = child.start_kill();
            }
        }
        state.stdin_task.abort();
        state.stdout_task.abort();
        state.stderr_task.abort();
        state.reaper_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use serde_json::Value;
    use tokio::io::{self, AsyncBufReadExt, AsyncReadExt, DuplexStream};
    use tokio::sync::mpsc;

    use crate::{
        ResolveResult, ResolveTask, RunSubtask, TaskProgress, WorkerRequest, MAX_SUBTASK_GRANT,
    };

    use super::*;

    struct SharedBufferWriter {
        stream: DuplexStream,
    }

    impl AsyncWrite for SharedBufferWriter {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.stream).poll_write(cx, buf)
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }

    fn writer_pair() -> (SharedWriter, DuplexStream) {
        let (writer, reader) = io::duplex(8192);
        (
            Arc::new(Mutex::new(Box::new(SharedBufferWriter { stream: writer }))),
            reader,
        )
    }

    async fn read_json_lines(reader: DuplexStream) -> Vec<Value> {
        let mut buffer = Vec::new();
        let mut reader = reader;
        reader
            .read_to_end(&mut buffer)
            .await
            .expect("read writer output");
        if buffer.is_empty() {
            return Vec::new();
        }
        String::from_utf8(buffer)
            .expect("utf8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("valid JSON line"))
            .collect()
    }

    async fn read_text_lines(reader: DuplexStream) -> Vec<String> {
        let mut buffer = Vec::new();
        let mut reader = reader;
        reader
            .read_to_end(&mut buffer)
            .await
            .expect("read writer output");
        if buffer.is_empty() {
            return Vec::new();
        }
        String::from_utf8(buffer)
            .expect("utf8")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn loopback_delegate_command() -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"
while IFS= read -r line; do
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
    case $line in
        *'"type":"run"'*)
            printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
            ;;
        *)
            printf '{"type":"resolved","id":"%s","result":{"decision":"accept"}}\n' "$id"
            ;;
    esac
done
"#
            .to_owned(),
        ]
    }

    #[test]
    fn split_delegate_argv_uses_first_separator_only() {
        let split = split_delegate_argv([
            "wrapper",
            "--flag",
            "value",
            "--",
            "python3",
            "-c",
            "print('two words')",
            "arg with spaces",
            "--",
            "tail",
        ]);
        assert_eq!(
            split,
            DelegateArgvSplit {
                stage_args: vec!["wrapper", "--flag", "value"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
                delegate_command: vec![
                    "python3",
                    "-c",
                    "print('two words')",
                    "arg with spaces",
                    "--",
                    "tail",
                ]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            }
        );
    }

    #[tokio::test]
    async fn forwarded_run_and_resolve_emit_delegate_stdout() {
        let (stdout_writer, stdout_reader) = writer_pair();
        let (stderr_writer, stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            loopback_delegate_command(),
            stdout_writer,
            stderr_writer,
            Some("delegate: ".to_owned()),
        );

        let done = handle
            .send(WorkerMessage::Run(WorkerRequest::new("job-1", "build")))
            .await
            .expect("run forwarded");
        assert_eq!(done, WorkerResponse::done("job-1", 0));

        let resolved = handle
            .send(WorkerMessage::ResolveTask(ResolveTask {
                id: "pkg#build".to_owned(),
                name: "build".to_owned(),
                command: String::new(),
                package: "pkg".to_owned(),
                cwd: None,
                scripts: Vec::new(),
                inputs: Vec::new(),
                mode: crate::ResolveMode::Run,
            }))
            .await
            .expect("resolve forwarded");
        assert_eq!(
            resolved,
            WorkerResponse::resolved("pkg#build", ResolveResult::accept())
        );

        handle.shutdown().await.expect("shutdown ok");
        // Drop the handle so its retained stdout/stderr writer halves close and
        // the reader sees EOF (otherwise read_json_lines blocks forever).
        drop(handle);
        let stdout_values = read_json_lines(stdout_reader).await;
        let stderr_values = read_text_lines(stderr_reader).await;

        assert_eq!(stdout_values.len(), 2);
        assert_eq!(stdout_values[0]["type"], "done");
        assert_eq!(stdout_values[1]["type"], "resolved");
        assert!(
            stderr_values.is_empty(),
            "clean exit should not log delegate failure: {stderr_values:?}"
        );
    }

    #[tokio::test]
    async fn progress_is_forwarded_without_completing_delegate_send() {
        let (stdout_writer, stdout_reader) = writer_pair();
        let (stderr_writer, stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                r#"while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{"type":"progress","id":"%s","completed":2,"pending":3}\n' "$id"
  printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
done
"#
                .to_owned(),
            ],
            stdout_writer,
            stderr_writer,
            None,
        );

        let response = handle
            .send(WorkerMessage::Run(WorkerRequest::new(
                "job-progress",
                "build",
            )))
            .await
            .expect("terminal response arrives");
        assert_eq!(response, WorkerResponse::done("job-progress", 0));
        handle.shutdown().await.expect("shutdown succeeds");
        drop(handle);

        let forwarded = read_json_lines(stdout_reader).await;
        assert_eq!(
            forwarded,
            vec![
                serde_json::to_value(WorkerResponse::progress(
                    "job-progress",
                    TaskProgress {
                        completed: 2,
                        pending: 3,
                        ..TaskProgress::default()
                    }
                ))
                .expect("progress serializes"),
                serde_json::to_value(WorkerResponse::done("job-progress", 0))
                    .expect("done serializes"),
            ]
        );
        assert!(read_text_lines(stderr_reader).await.is_empty());
    }

    fn subtask_delegate_command() -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"while IFS= read -r line; do
  case $line in
    *'"type":"run"'*)
      printf '{"type":"spawnSubtasks","id":"parent","version":1,"subtasks":[{"key":"a","weight":2}]}\n'
      ;;
    *'"type":"runSubtask"'*)
      grant=${line##*'"grant":'}
      grant=${grant%%[!0-9]*}
      printf '{"type":"subtaskDone","id":"parent","key":"a","grant":%s}\n' "$grant"
      printf '{"type":"done","id":"parent","exitCode":0}\n'
      ;;
  esac
done
"#
            .to_owned(),
        ]
    }

    async fn next_json_line(lines: &mut tokio::io::Lines<io::BufReader<DuplexStream>>) -> Value {
        let line = lines
            .next_line()
            .await
            .expect("read forwarded line")
            .expect("forwarded line before EOF");
        serde_json::from_str(&line).expect("valid JSON line")
    }

    #[tokio::test]
    async fn subtask_offer_is_clamped_to_this_build_before_forwarding() {
        let (stdout_writer, _stdout_reader) = writer_pair();
        let (stderr_writer, _stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            luchta_test_support::subtasks::offer_echo_delegate_command(),
            stdout_writer,
            stderr_writer,
            None,
        );
        // The delegate exits with the offer it received, 0 for none.
        for (id, offer, received) in [
            ("future", Some(7), crate::SUBTASK_PROTOCOL_VERSION),
            ("zero", Some(0), 0),
            ("current", Some(1), 1),
        ] {
            let mut request = WorkerRequest::new(id, "build");
            request.subtasks = offer;
            let response = handle
                .send(WorkerMessage::Run(request))
                .await
                .expect("delegate answers");
            assert_eq!(
                response,
                WorkerResponse::done(id, i32::try_from(received).expect("small")),
                "offer {offer:?}"
            );
        }
    }

    #[tokio::test]
    async fn subtask_grant_reaches_delegate_without_disturbing_parent_waiter() {
        let (stdout_writer, stdout_reader) = writer_pair();
        let (stderr_writer, _stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            subtask_delegate_command(),
            stdout_writer,
            stderr_writer,
            None,
        );
        let mut forwarded = io::BufReader::new(stdout_reader).lines();

        let parent = handle.send(WorkerMessage::Run(
            WorkerRequest::new("parent", "build").with_subtasks(true),
        ));
        let grant = async {
            let spawn = next_json_line(&mut forwarded).await;
            assert_eq!(spawn["type"], "spawnSubtasks");
            assert_eq!(spawn["version"], 1);
            handle
                .send_continuation(&WorkerMessage::RunSubtask(RunSubtask::new(
                    "parent",
                    "a",
                    2,
                    MAX_SUBTASK_GRANT,
                )))
                .await
                .expect("grant written to delegate");
            let done = next_json_line(&mut forwarded).await;
            assert_eq!(
                done,
                serde_json::json!({
                    "type": "subtaskDone",
                    "id": "parent",
                    "key": "a",
                    "grant": MAX_SUBTASK_GRANT,
                })
            );
        };
        let (response, ()) = tokio::join!(parent, grant);

        assert_eq!(
            response.expect("parent completes"),
            WorkerResponse::done("parent", 0)
        );
        handle.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn continuation_before_delegate_start_reports_closed_delegate() {
        let (stdout_writer, _stdout_reader) = writer_pair();
        let (stderr_writer, _stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            subtask_delegate_command(),
            stdout_writer,
            stderr_writer,
            None,
        );

        let grant = WorkerMessage::RunSubtask(RunSubtask::new("parent", "a", 1, 1));
        let resume = WorkerMessage::ResumeRun {
            id: "parent".to_owned(),
        };
        for (message, kind) in [(grant, "runSubtask"), (resume, "resumeRun")] {
            let error = handle
                .send_continuation(&message)
                .await
                .expect_err("no delegate to receive the continuation");
            assert!(matches!(error, ProxyError::DelegateClosed(_)), "{error:?}");

            let reported = handle
                .forward_continuation(&message)
                .await
                .expect_err("no delegate to receive the continuation");
            let context = format!("delegate failed to accept {kind}: command=");
            assert!(reported.starts_with(&context), "{reported}");
        }
    }

    #[tokio::test]
    async fn concurrent_requests_route_by_id() {
        let (stdout_writer, stdout_reader) = writer_pair();
        let (stderr_writer, _stderr_reader) = writer_pair();
        let handle = Arc::new(DelegateHandle::with_writers(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                r#"while IFS= read -r line; do
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
    case $id in
        first)
            delay=0.2
            ;;
        *)
            delay=0.05
            ;;
    esac
    (
        sleep "$delay"
        printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
    ) &
done
wait
"#
                .to_owned(),
            ],
            stdout_writer,
            stderr_writer,
            None,
        ));

        let first_handle = Arc::clone(&handle);
        let second_handle = Arc::clone(&handle);
        let first = tokio::spawn(async move {
            first_handle
                .send(WorkerMessage::Run(WorkerRequest::new("first", "build")))
                .await
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = tokio::spawn(async move {
            second_handle
                .send(WorkerMessage::Run(WorkerRequest::new("second", "test")))
                .await
        });

        let first_response = first.await.expect("join first").expect("first response");
        let second_response = second.await.expect("join second").expect("second response");
        assert_eq!(first_response.id(), "first");
        assert_eq!(second_response.id(), "second");

        handle.shutdown().await.expect("shutdown ok");
        // Release the last handle Arc so the retained writer halves close and the
        // reader sees EOF (the spawned tasks already dropped their clones).
        drop(handle);
        let stdout_values = read_json_lines(stdout_reader).await;
        assert_eq!(stdout_values.len(), 2);
        assert_eq!(stdout_values[0]["id"], "second");
        assert_eq!(stdout_values[1]["id"], "first");
    }

    #[tokio::test]
    async fn delegate_stdout_close_surfaces_clean_error() {
        let handle = DelegateHandle::new(vec![
            "python3".to_owned(),
            "-c".to_owned(),
            "import sys; sys.exit(1)".to_owned(),
        ]);

        let error = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send(WorkerMessage::Run(WorkerRequest::new("job-1", "build"))),
        )
        .await
        .expect("must not hang")
        .expect_err("delegate should fail");

        match error {
            ProxyError::DelegateClosed(message) => {
                assert!(message.contains("delegate stdout closed"));
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn delegate_stdout_close_logs_failure_on_nonzero_exit() {
        let (stdout_writer, _stdout_reader) = writer_pair();
        let (stderr_writer, stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            vec![
                "python3".to_owned(),
                "-c".to_owned(),
                "import sys; sys.exit(1)".to_owned(),
            ],
            stdout_writer,
            stderr_writer,
            Some("delegate: ".to_owned()),
        );

        let error = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send(WorkerMessage::Run(WorkerRequest::new(
                "job-exit-1",
                "build",
            ))),
        )
        .await
        .expect("must not hang")
        .expect_err("delegate should fail");

        match error {
            ProxyError::DelegateClosed(message) => {
                assert!(message.contains("delegate stdout closed"));
            }
            other => panic!("unexpected error: {other}"),
        }

        handle.shutdown().await.expect("shutdown ok");
        drop(handle);
        let stderr_values = read_text_lines(stderr_reader).await;
        assert_eq!(stderr_values.len(), 1);
        assert!(stderr_values[0].starts_with("delegate: delegate process failed: command="));
        assert!(stderr_values[0].contains("exit=exit status: 1"));
    }

    #[tokio::test]
    async fn send_with_timeout_surfaces_clean_error_when_delegate_stays_silent() {
        // Delegate stays ALIVE (reads stdin forever) but never writes a
        // response. Without a timeout this would hang; send_with_timeout must
        // surface ResponseTimeout instead.
        let handle = DelegateHandle::new(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "while IFS= read -r _line; do :; done".to_owned(),
        ]);

        let error = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send_with_timeout(
                WorkerMessage::Run(WorkerRequest::new("job-silent", "build")),
                Duration::from_millis(150),
            ),
        )
        .await
        .expect("must not hang")
        .expect_err("silent delegate should time out");

        match error {
            ProxyError::ResponseTimeout(id) => assert_eq!(id, "job-silent"),
            other => panic!("unexpected error: {other}"),
        }

        handle.shutdown().await.expect("shutdown ok");
    }

    #[tokio::test]
    async fn send_with_timeout_waits_for_terminal_response_after_log() {
        let (stdout_writer, stdout_reader) = writer_pair();
        let (stderr_writer, _stderr_reader) = writer_pair();
        let handle = DelegateHandle::with_writers(
            vec![
                "python3".to_owned(),
                "-c".to_owned(),
                r#"import sys, json
for line in sys.stdin:
    message = json.loads(line)
    ident = message["id"]
    sys.stdout.write(json.dumps({"type":"log","id":ident,"stream":"stdout","line":"before resolved"}) + "\n")
    sys.stdout.flush()
    sys.stdout.write(json.dumps({"type":"resolved","id":ident,"result":{"decision":"accept"}}) + "\n")
    sys.stdout.flush()
"#
                .to_owned(),
            ],
            stdout_writer,
            stderr_writer,
            Some("delegate: ".to_owned()),
        );

        let response = handle
            .send_with_timeout(
                WorkerMessage::ResolveTask(ResolveTask {
                    id: "pkg#build-log-first".to_owned(),
                    name: "build".to_owned(),
                    command: String::new(),
                    package: "pkg".to_owned(),
                    cwd: None,
                    scripts: Vec::new(),
                    inputs: Vec::new(),
                    mode: crate::ResolveMode::Run,
                }),
                Duration::from_secs(2),
            )
            .await
            .expect("resolve should wait for terminal response");

        assert_eq!(
            response,
            WorkerResponse::resolved("pkg#build-log-first", ResolveResult::accept())
        );

        handle.shutdown().await.expect("shutdown ok");
        drop(handle);
        let stdout_values = read_json_lines(stdout_reader).await;
        assert_eq!(stdout_values.len(), 2);
        assert_eq!(stdout_values[0]["type"], "log");
        assert_eq!(stdout_values[0]["id"], "pkg#build-log-first");
        assert_eq!(stdout_values[0]["line"], "before resolved");
        assert_eq!(stdout_values[1]["type"], "resolved");
        assert_eq!(stdout_values[1]["id"], "pkg#build-log-first");
        assert_eq!(stdout_values[1]["result"]["decision"], "accept");
    }

    #[tokio::test]
    async fn malformed_delegate_stdout_fails_inflight_waiter_instead_of_hanging() {
        let handle = DelegateHandle::new(vec![
            "python3".to_owned(),
            "-c".to_owned(),
            "import sys\nsys.stdout.write(\"not json\\n\")\nsys.stdout.flush()\nwhile sys.stdin.readline():\n    pass\n"
                .to_owned(),
        ]);

        let error = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send(WorkerMessage::Run(WorkerRequest::new(
                "job-bad-json",
                "build",
            ))),
        )
        .await
        .expect("must not hang")
        .expect_err("malformed delegate stdout should fail send");

        match error {
            ProxyError::DelegateClosed(message) => {
                assert!(
                    message.contains("invalid JSON"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    fn raw_delegate_command(command: &[&str]) -> Vec<String> {
        command.iter().map(|part| (*part).to_owned()).collect()
    }

    fn spawn_cat_raw_delegate() -> (RawDelegate, mpsc::Receiver<String>) {
        spawn_raw_delegate(raw_delegate_command(&["cat"]))
    }

    fn spawn_raw_delegate(command: Vec<String>) -> (RawDelegate, mpsc::Receiver<String>) {
        let mut handle = RawDelegate::spawn(command).expect("spawn raw delegate");
        let stdout = handle.take_stdout().expect("stdout receiver available");
        (handle, stdout)
    }

    async fn recv_raw_line(stdout: &mut mpsc::Receiver<String>) -> String {
        tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should not time out")
            .expect("stdout should yield line")
    }

    async fn assert_raw_line_round_trip(line: &str) {
        let (handle, mut stdout) = spawn_cat_raw_delegate();
        handle.send_line(line.to_owned()).expect("send line");
        assert_eq!(recv_raw_line(&mut stdout).await, line);
        handle.close_stdin().await;
        handle.shutdown().await.expect("shutdown ok");
    }

    #[tokio::test]
    async fn raw_delegate_echoes_lines() {
        assert_raw_line_round_trip("hello").await;
    }

    #[tokio::test]
    async fn raw_delegate_exit_status_captured_after_process_exit() {
        let (handle, mut stdout) = spawn_raw_delegate(raw_delegate_command(&[
            "sh",
            "-c",
            "printf 'ready\n'; exit 7",
        ]));

        let line = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should complete")
            .expect("stdout line");
        assert_eq!(line, "ready");

        let closed = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should complete after exit");
        assert!(closed.is_none());

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(status) = handle.exit_status().await {
                    assert_eq!(status.code(), Some(7));
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("exit status should resolve");

        handle.shutdown().await.expect("shutdown ok");
    }
    #[tokio::test]
    async fn raw_delegate_exits_on_stdin_close() {
        let (handle, _stdout) =
            spawn_raw_delegate(raw_delegate_command(&["sh", "-c", "cat >/dev/null"]));
        handle.close_stdin().await;
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown should finish quickly")
            .expect("shutdown ok");
    }

    #[tokio::test]
    async fn send_line_from_sync_context_round_trips() {
        assert_raw_line_round_trip("sync-context").await;
    }

    #[tokio::test]
    async fn raw_delegate_shutdown_closes_clean_child() {
        let (handle, _stdout) = spawn_cat_raw_delegate();
        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown should finish quickly")
            .expect("shutdown ok");
    }

    #[tokio::test]
    async fn delegate_shutdown_kills_stuck_child() {
        let handle = DelegateHandle::new(vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "trap \"\" TERM; cat >/dev/null & wait".to_owned(),
        ]);

        handle
            .send_with_timeout(
                WorkerMessage::Run(WorkerRequest::new("job-stuck", "build")),
                Duration::from_millis(100),
            )
            .await
            .expect_err("delegate should stay silent");

        tokio::time::timeout(Duration::from_secs(12), handle.shutdown())
            .await
            .expect("shutdown should complete via kill path")
            .expect("shutdown ok");
    }

    #[cfg(unix)]
    #[test]
    fn empty_process_group_errno_is_gone() {
        // POSIX says ESRCH; Darwin says EPERM for a group that still exists but
        // has no live members. Both mean "nothing left to signal".
        assert!(is_process_group_gone(Some(libc::ESRCH), false));
        assert!(is_process_group_gone(Some(libc::ESRCH), true));
        assert!(is_process_group_gone(Some(libc::EPERM), true));
    }

    #[cfg(unix)]
    #[test]
    fn real_signal_failures_are_not_treated_as_gone() {
        // EPERM off Darwin is a genuine permission failure, not an empty group.
        assert!(!is_process_group_gone(Some(libc::EPERM), false));
        assert!(!is_process_group_gone(Some(libc::EINVAL), true));
        assert!(!is_process_group_gone(None, true));
    }

    #[tokio::test]
    async fn raw_delegate_shutdown_succeeds_after_child_already_reaped() {
        let (handle, mut stdout) = spawn_raw_delegate(raw_delegate_command(&["true"]));

        // Wait for the reaper to collect the child so shutdown signals a process
        // group with no members left.
        let closed = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("stdout should close after exit");
        assert!(closed.is_none());
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.exit_status().await.is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("child should be reaped");

        tokio::time::timeout(Duration::from_secs(2), handle.shutdown())
            .await
            .expect("shutdown should finish quickly")
            .expect("shutdown ok");
    }

    #[tokio::test]
    async fn raw_delegate_shutdown_kills_stuck_child() {
        let (handle, _stdout) = spawn_raw_delegate(raw_delegate_command(&[
            "sh",
            "-c",
            "trap \"\" TERM; sleep 60",
        ]));
        tokio::time::timeout(Duration::from_secs(12), handle.shutdown())
            .await
            .expect("shutdown should complete via kill path")
            .expect("shutdown ok");
    }

    /// The caller holds the stdout receiver but never reads it, so the
    /// delegate's stdout reader ends up parked on a full channel. Shutdown
    /// must still finish once the child is gone, by aborting the reader,
    /// and must log that it discarded output.
    #[tokio::test]
    async fn raw_delegate_shutdown_finishes_while_stdout_receiver_is_full() {
        let (stderr_writer, mut stderr_reader) = writer_pair();
        let mut handle = RawDelegate::spawn_with_stderr(
            raw_delegate_command(&["sh", "-c", "while :; do echo flood; done"]),
            stderr_writer,
        )
        .expect("spawn raw delegate");
        let stdout = handle.take_stdout().expect("stdout receiver available");
        // Once the line channel is full the reader is parked on it, and the
        // flood keeps the pipe behind it from ever reaching EOF.
        tokio::time::timeout(Duration::from_secs(10), async {
            while stdout.capacity() > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("flood fills the stdout channel");
        tokio::time::timeout(Duration::from_secs(12), handle.shutdown())
            .await
            .expect("shutdown should not wait on the unread stdout channel")
            .expect("shutdown ok");
        drop(stdout);

        let mut logged = String::new();
        stderr_reader
            .read_to_string(&mut logged)
            .await
            .expect("read delegate stderr log");
        assert!(
            logged.contains("discarding its remaining output"),
            "shutdown must report the aborted stdout reader: {logged:?}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn send_line_from_async_context_does_not_panic() {
        assert_raw_line_round_trip("async-context").await;
    }

    #[test]
    fn dropping_delegate_handle_without_runtime_does_not_panic() {
        let join = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let handle = runtime.block_on(async {
                let handle = DelegateHandle::new(vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "sleep 30".to_owned(),
                ]);
                handle
                    .send_with_timeout(
                        WorkerMessage::Run(WorkerRequest::new("job-drop", "build")),
                        Duration::from_millis(50),
                    )
                    .await
                    .expect_err("delegate should stay silent");
                handle
            });
            drop(runtime);
            drop(handle);
        });

        assert!(join.join().is_ok(), "drop should not panic without runtime");
    }

    #[test]
    fn dropping_raw_delegate_without_runtime_does_not_panic() {
        let join = std::thread::spawn(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            let handle = runtime.block_on(async {
                RawDelegate::spawn(vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "sleep 30".to_owned(),
                ])
                .expect("spawn raw delegate")
            });
            drop(runtime);
            drop(handle);
        });

        assert!(join.join().is_ok(), "drop should not panic without runtime");
    }
}
