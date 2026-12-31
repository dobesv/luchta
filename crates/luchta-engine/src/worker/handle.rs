use std::{
    collections::{HashMap, VecDeque},
    process::ExitStatus,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, MutexGuard, PoisonError,
    },
};

use tokio::{
    process::{ChildStderr, ChildStdin},
    sync::{mpsc, watch, Mutex, Notify},
    task::JoinHandle,
};

use super::{
    process_group::ProcessGroup,
    protocol::{WorkerMessage, WorkerResponse},
    reply_clock::ReplyClock,
    teardown::TeardownState,
};

pub(crate) type JobSender = mpsc::Sender<WorkerResponse>;
pub(crate) type WriterSender = mpsc::Sender<WorkerMessage>;
pub(crate) type SharedWriterTx = Arc<Mutex<Option<WriterSender>>>;
pub(crate) type JobMap = Arc<Mutex<HashMap<String, JobSender>>>;
pub(crate) type WorkerRegistry = Arc<Mutex<HashMap<String, Arc<WorkerHandle>>>>;

pub(crate) const STDERR_TAIL_LIMIT: usize = 32;

#[derive(Debug, Clone)]
pub(crate) struct WorkerCrashInfo {
    pub(crate) detail: String,
}

#[derive(Debug)]
pub(crate) struct WorkerCrashState {
    pub(crate) status: Option<ExitStatus>,
    pub(crate) wait_error: Option<String>,
    pub(crate) stderr_tail: VecDeque<String>,
    pub(crate) command_line: String,
    /// We signalled the worker while it ran, so its status isn't its own doing.
    stopped_by_luchta: bool,
}

impl Default for WorkerCrashState {
    fn default() -> Self {
        Self {
            status: None,
            wait_error: None,
            stderr_tail: VecDeque::with_capacity(STDERR_TAIL_LIMIT),
            command_line: String::new(),
            stopped_by_luchta: false,
        }
    }
}

impl WorkerCrashState {
    pub(crate) fn set_command_line(&mut self, command_line: String) {
        self.command_line = command_line;
    }

    pub(crate) fn record_stderr_line(&mut self, line: String) {
        if self.stderr_tail.len() == STDERR_TAIL_LIMIT {
            self.stderr_tail.pop_front();
        }
        self.stderr_tail.push_back(line);
    }

    pub(crate) fn set_status(&mut self, status: ExitStatus) {
        self.status = Some(status);
    }

    pub(crate) fn set_stopped_by_luchta(&mut self) {
        self.stopped_by_luchta = true;
    }

    pub(crate) fn set_wait_error(&mut self, error: std::io::Error) {
        self.wait_error = Some(error.to_string());
    }

    pub(crate) fn crash_info(&self, worker_name: &str) -> Option<WorkerCrashInfo> {
        let mut detail = Vec::new();

        if let Some(status) = self.status {
            let by_luchta = if self.stopped_by_luchta {
                " when luchta stopped it"
            } else {
                ""
            };
            detail.push(format!("{}{by_luchta}", format_exit_status(status)));
        }

        if let Some(wait_error) = &self.wait_error {
            detail.push(format!("wait error: {wait_error}"));
        }

        let mut detail = detail.join("; ");

        if !self.stderr_tail.is_empty() {
            let stderr_block = format_stderr_block(worker_name, &self.stderr_tail);
            if !detail.is_empty() {
                detail.push('\n');
            }
            detail.push_str(&stderr_block);
        }

        if detail.is_empty() {
            None
        } else {
            if !self.command_line.is_empty() {
                detail = format!("command: {}\n{detail}", self.command_line);
            }
            Some(WorkerCrashInfo { detail })
        }
    }

    /// The command and stderr tail, for a worker that was killed because it
    /// stopped answering. Leaves out the exit status, which only shows the
    /// signal we sent.
    pub(crate) fn unresponsive_detail(&self, worker_name: &str) -> String {
        let mut detail = format!("command: {}", self.command_line);
        if !self.stderr_tail.is_empty() {
            detail.push('\n');
            detail.push_str(&format_stderr_block(worker_name, &self.stderr_tail));
        }
        detail
    }
}

#[derive(Debug)]
pub(crate) struct WorkerHandle {
    pub(crate) name: String,
    pub(crate) writer_tx: SharedWriterTx,
    pub(crate) jobs: JobMap,
    pub(crate) exit_notify: Arc<Notify>,
    /// The `sh -c` that leads the group exited and was reaped. Its descendants
    /// may still be running.
    pub(crate) exited: Arc<AtomicBool>,
    pub(crate) group: ProcessGroup,
    /// Reader, stderr and writer tasks.
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
    /// Set when the teardown starts. From then on only the teardown closes job
    /// channels.
    pub(crate) is_shutdown: Arc<AtomicBool>,
    pub(crate) crash_state: Arc<Mutex<WorkerCrashState>>,
    pub(crate) reply_clock: Arc<ReplyClock>,
    pub(super) teardown: watch::Sender<TeardownState>,
}

/// Normally there is nothing left to kill. This is for a runtime that stops
/// in the middle of a teardown.
impl Drop for WorkerHandle {
    fn drop(&mut self) {
        self.kill_now();
        self.lock_tasks().iter().for_each(|task| task.abort());
    }
}

pub(crate) struct WriterContext {
    pub(crate) worker: String,
    pub(crate) stdin: ChildStdin,
    pub(crate) writer_rx: mpsc::Receiver<WorkerMessage>,
    pub(crate) jobs: JobMap,
    pub(crate) is_shutdown: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) io: Arc<crate::sched_trace::IoCounters>,
}

pub(crate) struct StderrContext {
    pub(crate) worker: String,
    pub(crate) stderr: ChildStderr,
    pub(crate) crash_state: Arc<Mutex<WorkerCrashState>>,
}

pub(crate) struct WriterRuntime<'a> {
    pub(crate) worker: &'a str,
    pub(crate) stdin: &'a mut ChildStdin,
    pub(crate) jobs: &'a JobMap,
    pub(crate) is_shutdown: &'a Arc<std::sync::atomic::AtomicBool>,
    pub(crate) io: &'a crate::sched_trace::IoCounters,
}

impl WorkerHandle {
    pub(crate) fn new(name: &str, command: &str, pgid: i32, writer: WriterSender) -> Self {
        let mut crash_state = WorkerCrashState::default();
        crash_state.set_command_line(format!("sh -c {command}"));
        Self {
            name: name.to_owned(),
            writer_tx: Arc::new(Mutex::new(Some(writer))),
            jobs: JobMap::default(),
            exit_notify: Arc::new(Notify::new()),
            exited: Arc::new(AtomicBool::new(false)),
            group: ProcessGroup::new(pgid),
            tasks: std::sync::Mutex::default(),
            is_shutdown: Arc::new(AtomicBool::new(false)),
            crash_state: Arc::new(Mutex::new(crash_state)),
            reply_clock: Arc::new(ReplyClock::new()),
            teardown: watch::Sender::default(),
        }
    }

    pub(super) fn lock_tasks(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// SIGKILL the group without waiting. For callers that can't wait; everyone
    /// else goes through the teardown.
    pub(crate) fn kill_now(&self) {
        self.group.signal(libc::SIGKILL);
    }

    /// Whether the teardown has started.
    pub(crate) fn is_stopping(&self) -> bool {
        self.is_shutdown.load(Ordering::SeqCst)
    }

    pub(crate) async fn is_alive(&self) -> bool {
        if self.exited.load(Ordering::SeqCst) || self.is_stopping() {
            return false;
        }

        self.writer_tx.lock().await.is_some()
    }

    pub(crate) async fn crash_info(&self) -> Option<WorkerCrashInfo> {
        self.crash_state.lock().await.crash_info(&self.name)
    }
}

fn format_exit_status(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(code) = status.code() {
            return format!("exited with code {code}");
        }
        if let Some(signal) = status.signal() {
            return match signal_name(signal) {
                Some(name) => format!("killed by signal {name} ({signal})"),
                None => format!("killed by signal {signal}"),
            };
        }
    }

    match status.code() {
        Some(code) => format!("exited with code {code}"),
        None => "exit status unknown".to_owned(),
    }
}

#[cfg(unix)]
fn signal_name(signal: i32) -> Option<&'static str> {
    match signal {
        6 => Some("SIGABRT"),
        8 => Some("SIGFPE"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

fn format_stderr_block(worker_name: &str, stderr_tail: &VecDeque<String>) -> String {
    let line_count = stderr_tail.len();
    let mut block = format!("--- worker '{worker_name}' stderr (last {line_count} lines) ---");

    for line in stderr_tail {
        block.push('\n');
        block.push_str(line);
    }

    block.push_str(&format!("\n--- end worker '{worker_name}' stderr ---"));
    block
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crash_detail(state: WorkerCrashState, worker_name: &str) -> String {
        state
            .crash_info(worker_name)
            .expect("crash info present")
            .detail
    }

    #[cfg(unix)]
    fn exit_status_from_code(code: i32) -> ExitStatus {
        use std::os::unix::process::ExitStatusExt;

        ExitStatus::from_raw(code << 8)
    }

    #[cfg(not(unix))]
    fn exit_status_from_code(code: i32) -> ExitStatus {
        std::process::Command::new(if cfg!(windows) { "cmd" } else { "sh" })
            .args(if cfg!(windows) {
                vec!["/C", &format!("exit {code}")]
            } else {
                vec!["-c", &format!("exit {code}")]
            })
            .status()
            .expect("spawn exit-status helper")
    }

    #[test]
    fn crash_info_renders_exit_code() {
        let mut state = WorkerCrashState::default();
        state.set_command_line("sh -c echo hi".to_owned());
        state.set_status(exit_status_from_code(1));

        assert_eq!(
            crash_detail(state, "yarn"),
            "command: sh -c echo hi\nexited with code 1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn crash_info_renders_known_signal_name() {
        use std::os::unix::process::ExitStatusExt;

        let mut state = WorkerCrashState::default();
        state.set_command_line("sh -c echo hi".to_owned());
        state.set_status(ExitStatus::from_raw(9));

        assert_eq!(
            crash_detail(state, "yarn"),
            "command: sh -c echo hi\nkilled by signal SIGKILL (9)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn crash_info_renders_unknown_signal_number() {
        use std::os::unix::process::ExitStatusExt;

        let mut state = WorkerCrashState::default();
        state.set_command_line("sh -c echo hi".to_owned());
        state.set_status(ExitStatus::from_raw(31));

        assert_eq!(
            crash_detail(state, "yarn"),
            "command: sh -c echo hi\nkilled by signal 31"
        );
    }

    #[test]
    fn crash_info_includes_stderr_block_when_tail_present() {
        let mut state = WorkerCrashState::default();
        state.set_command_line("sh -c cargo build".to_owned());
        state.set_status(exit_status_from_code(1));
        state.record_stderr_line("line 1".to_owned());
        state.record_stderr_line("line 2".to_owned());

        assert_eq!(
            crash_detail(state, "builder"),
            "command: sh -c cargo build\nexited with code 1\n--- worker 'builder' stderr (last 2 lines) ---\nline 1\nline 2\n--- end worker 'builder' stderr ---"
        );
    }

    #[test]
    fn crash_info_omits_stderr_block_when_tail_empty() {
        let mut state = WorkerCrashState::default();
        state.set_command_line("sh -c cargo test".to_owned());
        state.set_wait_error(std::io::Error::other("wait blew up"));

        let detail = crash_detail(state, "builder");
        assert_eq!(
            detail,
            "command: sh -c cargo test\nwait error: wait blew up"
        );
        assert!(!detail.contains("stderr"));
    }
}
