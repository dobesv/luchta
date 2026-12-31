//! The one way a worker is stopped.
//!
//! Every path (shutdown, a protocol violation, a silent worker, a crash) goes
//! through [`WorkerHandle::start_teardown`], which runs the teardown once in a
//! task of its own. Callers only wait for it, so dropping a caller can't leave
//! processes running or other jobs waiting on their channels.

use std::{io::Write, sync::atomic::Ordering, sync::Arc, time::Duration};

use tokio::time::{timeout, Instant};

use super::{
    handle::WorkerHandle,
    io_tasks::{crash_all_jobs, wait_for_exit_signal},
};

/// Time between SIGTERM and SIGKILL. Long enough for a well-behaved child
/// (node/babel/yarn) to flush and exit cleanly, short enough to keep Ctrl-C
/// responsive.
const TERMINATE_GRACE: Duration = Duration::from_secs(1);

/// Time a worker that broke off the connection, but still runs, gets to exit by
/// itself once its stdin closes. A wrapper stops its delegate then and can't do
/// so on SIGTERM. One idle delegate takes it up to 5 seconds, and 1 more to read
/// the delegate's last output (`SHUTDOWN_TIMEOUT` and `RAW_STDOUT_DRAIN_TIMEOUT`
/// in `luchta-worker`). A wrapper that finishes running requests first, or has
/// several delegates, can need longer and is then cut off.
pub(crate) const CRASH_EXIT_WAIT: Duration = Duration::from_secs(7);

/// Time a process gets to disappear after SIGKILL. Only one stuck in the
/// kernel, for example on a dead network mount, needs longer.
const KILL_WAIT: Duration = Duration::from_secs(5);

/// Time to read what the worker wrote before it died. Its pipes stay open if a
/// process outside the group inherited them, so end of file may never come.
const DRAIN_WAIT: Duration = Duration::from_millis(250);

/// Time to write the warning about a worker that can't be killed. A stderr that
/// nobody reads can block for good.
const WARNING_WAIT: Duration = Duration::from_millis(250);

/// How often to check for descendants, which can't notify us when they exit.
/// Starts at the first value and doubles up to the second.
const POLL_INTERVAL: (Duration, Duration) = (Duration::from_millis(5), Duration::from_millis(50));

#[derive(Debug, Default)]
pub(crate) struct TeardownState {
    /// When to stop waiting for the worker to exit by itself. `None` until the
    /// teardown starts.
    signal_at: Option<Instant>,
    finished: bool,
}

impl TeardownState {
    /// Returns whether this started the teardown.
    fn start(&mut self, exit_wait: Duration) -> bool {
        let start = self.signal_at.is_none();
        if start {
            self.signal_at = Some(Instant::now() + exit_wait);
        }
        start
    }

    /// Returns whether this shortened the wait.
    fn hasten(&mut self, exit_wait: Duration) -> bool {
        let signal_at = Instant::now() + exit_wait;
        let sooner = self.signal_at.is_some_and(|current| signal_at < current);
        if sooner {
            self.signal_at = Some(signal_at);
        }
        sooner
    }
}

impl WorkerHandle {
    /// Stops the worker and returns once nothing is left of it, or once that
    /// was given up. It gets `exit_wait` to exit by itself after its stdin
    /// closes. If a teardown is already running, this shortens its wait to
    /// `exit_wait` and joins it.
    pub(crate) async fn shutdown(self: &Arc<Self>, exit_wait: Duration) {
        self.start_teardown(exit_wait);
        self.teardown
            .send_if_modified(|state| state.hasten(exit_wait));
        self.torn_down().await;
    }

    /// Starts the teardown unless one is already running, and leaves a running
    /// one as it is. Doesn't wait, so it takes effect even if the caller's
    /// future is dropped right after.
    // qual:allow(iosp) — the check and the spawn are one step: only the caller
    // that starts the teardown may spawn it.
    pub(crate) fn start_teardown(self: &Arc<Self>, exit_wait: Duration) {
        self.is_shutdown.store(true, Ordering::SeqCst);
        let started = self
            .teardown
            .send_if_modified(|state| state.start(exit_wait));
        if started {
            tokio::spawn(tear_down(Arc::clone(self)));
        }
    }

    /// Returns once a started teardown has finished.
    pub(crate) async fn torn_down(&self) {
        let mut state = self.teardown.subscribe();
        // The sender lives in `self`, so this can't fail.
        let _ = state.wait_for(|state| state.finished).await;
    }

    pub(crate) fn is_torn_down(&self) -> bool {
        self.teardown.borrow().finished
    }

    async fn wait_until_time_to_signal(&self) {
        let mut state = self.teardown.subscribe();
        loop {
            let signal_at = state.borrow_and_update().signal_at;
            let left = signal_at.map_or(Duration::ZERO, |at| at - Instant::now());
            tokio::select! {
                _ = wait_for_exit_signal(&self.exit_notify, &self.exited, left) => return,
                _ = state.changed() => {}
            }
        }
    }

    /// Whether the shell is reaped and its group empty. `false` if that isn't
    /// so within `limit`.
    async fn wait_until_stopped(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        let (mut interval, longest) = POLL_INTERVAL;
        loop {
            // The shell first: until it's reaped it is a member itself.
            if self.exited.load(Ordering::SeqCst) && !self.group.has_live_member() {
                return true;
            }
            let left = deadline - Instant::now();
            if left.is_zero() {
                return false;
            }
            if self.exited.load(Ordering::SeqCst) {
                tokio::time::sleep(interval.min(left)).await;
                interval = (interval * 2).min(longest);
            } else {
                let _ = wait_for_exit_signal(&self.exit_notify, &self.exited, left).await;
            }
        }
    }

    /// SIGTERM, then SIGKILL for whatever ignores it. Returns whether
    /// everything stopped.
    async fn stop_processes(&self) -> bool {
        if self.wait_until_stopped(Duration::ZERO).await {
            return true;
        }
        if !self.exited.load(Ordering::SeqCst) {
            self.crash_state.lock().await.set_stopped_by_luchta();
        }
        self.group.signal(libc::SIGTERM);
        if self.wait_until_stopped(TERMINATE_GRACE).await {
            return true;
        }
        self.group.signal(libc::SIGKILL);
        self.wait_until_stopped(KILL_WAIT).await
    }

    /// Let the I/O tasks read to the end of the worker's output, then stop them.
    async fn finish_io_tasks(&self) {
        let mut tasks = std::mem::take(&mut *self.lock_tasks());
        let _ = timeout(DRAIN_WAIT, futures::future::join_all(tasks.iter_mut())).await;
        tasks.iter().for_each(|task| task.abort());
    }
}

async fn tear_down(handle: Arc<WorkerHandle>) {
    // Closing stdin asks the worker to exit once its jobs are done.
    handle.writer_tx.lock().await.take();
    handle.wait_until_time_to_signal().await;
    let stopped = handle.stop_processes().await;
    // Only zombies are left, or SIGKILL is pending. Either way there is nothing
    // more to send, and the pgid may become someone else's.
    handle.group.forget();
    handle.finish_io_tasks().await;
    // The reader, writer and reaper leave this to the teardown, so without it
    // every job still on the worker would wait forever.
    crash_all_jobs(&handle.jobs).await;
    if !stopped {
        let warning = still_running_warning(&handle.name, handle.group.pgid);
        write_briefly(std::io::stderr(), warning).await;
    }
    handle.teardown.send_modify(|state| state.finished = true);
}

/// Writes a line, but goes on without it after `WARNING_WAIT`. The CLI may exit
/// right after the teardown, so the line is waited for that long. On a thread
/// of its own, because a runtime waits for its blocking tasks when it stops.
async fn write_briefly(mut writer: impl Write + Send + 'static, line: String) {
    let (written, done) = tokio::sync::oneshot::channel();
    // If the thread can't start, `written` is dropped and nothing waits.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = writeln!(writer, "{line}");
        let _ = written.send(());
    });
    let _ = timeout(WARNING_WAIT, done).await;
}

fn still_running_warning(worker: &str, pgid: i32) -> String {
    format!(
        "warning: worker '{worker}' is still running {}s after SIGKILL (process group {pgid}); \
         continuing without it",
        KILL_WAIT.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use std::{io::Write, sync::mpsc, time::Duration};

    /// Reports each write, after a moment.
    struct SlowWriter(mpsc::Sender<()>);

    impl Write for SlowWriter {
        fn write(&mut self, line: &[u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(20));
            let _ = self.0.send(());
            Ok(line.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn warning_is_written_before_the_teardown_goes_on() {
        let (writes, written) = mpsc::channel();
        super::write_briefly(SlowWriter(writes), "careful".to_owned()).await;
        assert!(written.try_recv().is_ok(), "went on without the warning");
    }

    #[tokio::test]
    async fn warning_that_nobody_reads_does_not_hold_up_the_teardown() {
        let (_reader, writer) = std::io::pipe().expect("pipe");
        // More than a pipe holds.
        let write = super::write_briefly(writer, "x".repeat(1 << 22));
        tokio::time::timeout(Duration::from_secs(20), write)
            .await
            .expect("blocked on a full pipe");
    }

    #[test]
    fn warning_names_the_worker_and_its_group() {
        let warning = super::still_running_warning("tsc", 42);
        assert!(
            warning.contains("worker 'tsc' is still running"),
            "{warning}"
        );
        assert!(warning.contains("process group 42"), "{warning}");
    }
}
