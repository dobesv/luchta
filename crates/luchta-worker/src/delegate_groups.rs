//! Stops a wrapper's delegates when the wrapper itself is told to stop.
//!
//! Each delegate leads its own process group, so a signal sent to the wrapper's
//! group doesn't reach it. [`DelegateGroups`] records the live groups so that
//! `run_wrapper_main` can pass the signal on and kill whatever doesn't stop.
//!
//! In a chain of wrappers, the innermost one has to kill a worker that ignores
//! the signal before the wrapper outside it gives up. SIGKILL would take the
//! inner wrapper away and leave the worker running. Each wrapper therefore waits
//! a little less than the one around it, going by [`WRAPPER_DEPTH_ENV`].

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::process::{Child, Command};
use tokio::time::{sleep, sleep_until, timeout_at, Instant};

#[cfg(doc)]
use crate::proxy::SHUTDOWN_TIMEOUT;
use crate::proxy::{is_process_group_gone, nix_killpg, ProxyError};

/// How many wrappers are outside this process. Wrappers set it on their
/// delegates; luchta clears it for the workers it starts.
pub const WRAPPER_DEPTH_ENV: &str = "LUCHTA_WRAPPER_DEPTH";

/// How long luchta waits after SIGTERM before it kills a worker's process group:
/// enough for a well-behaved worker (node, babel, yarn) to flush and exit, short
/// enough to keep Ctrl-C responsive. Well above [`URGENT_GRACE`], whose clock only
/// starts once the wrapper gets to run.
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// Grace when the run is being stopped. Has to end before [`TERMINATE_GRACE`].
const URGENT_GRACE: Duration = Duration::from_millis(800);
/// Grace when only this wrapper is being stopped, because the one outside it is
/// done with it or is restarting it. That one kills it after [`SHUTDOWN_TIMEOUT`].
const PATIENT_GRACE: Duration = Duration::from_millis(4500);
/// How much less each wrapper waits than the one outside it.
const GRACE_STEP: Duration = Duration::from_millis(100);
/// What a worker gets however deep it is. Wrappers more than six levels down all
/// wait this long, so an unresponsive worker behind them can still be orphaned.
const SHORTEST_GRACE: Duration = Duration::from_millis(200);
const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(crate) static DELEGATE_GROUPS: DelegateGroups = DelegateGroups::new();

pub(crate) fn wrapper_depth() -> u32 {
    std::env::var(WRAPPER_DEPTH_ENV)
        .ok()
        .and_then(|depth| depth.parse().ok())
        .unwrap_or(0)
}

fn grace(outermost: Duration, depth: u32) -> Duration {
    outermost
        .saturating_sub(GRACE_STEP.saturating_mul(depth))
        .max(SHORTEST_GRACE)
}

#[derive(Default)]
struct State {
    stopping: bool,
    /// Live delegate groups, and whether each was already told to stop.
    groups: BTreeMap<i32, bool>,
}

pub(crate) struct DelegateGroups {
    state: Mutex<State>,
}

impl DelegateGroups {
    const fn new() -> Self {
        Self {
            state: Mutex::new(State {
                stopping: false,
                groups: BTreeMap::new(),
            }),
        }
    }

    fn locked_state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts a delegate that leads its own process group. The lock is held
    /// across the spawn so that a concurrent [`stop`](Self::stop) either sees
    /// the new group or prevents it.
    pub(crate) fn spawn(&self, command: &mut Command) -> Result<Child, ProxyError> {
        let mut state = self.locked_state();
        if state.stopping {
            return Err(ProxyError::ShuttingDown);
        }
        let child = command.spawn()?;
        if let Some(pid) = child.id() {
            state.groups.insert(pid as i32, false);
        }
        Ok(child)
    }

    /// Drops the group of a delegate that was just reaped, since its id can now
    /// be reused. While stopping, the group is kept until it's empty, to catch
    /// processes the delegate left behind.
    pub(crate) fn forget(&self, child_pid: Option<u32>) {
        let mut state = self.locked_state();
        if let Some(pid) = child_pid.filter(|_| !state.stopping) {
            state.groups.remove(&(pid as i32));
        }
    }

    /// Sends SIGTERM to one group unless it was told to stop before. Many
    /// workers clean up on the first signal and die on the second.
    pub(crate) fn terminate(&self, pgid: i32) -> Result<(), ProxyError> {
        let mut state = self.locked_state();
        let signalled = state.groups.get_mut(&pgid);
        if signalled.is_some_and(|signalled| std::mem::replace(signalled, true)) {
            return Ok(());
        }
        nix_killpg(pgid, libc::SIGTERM)
    }

    /// Passes `signal` on to every group, waits for them to empty and kills what
    /// is left. No delegate starts after this is called.
    ///
    /// Once `urgent` completes, the short grace applies here and in the wrappers
    /// further in, which take SIGCONT as the request to hurry. Other workers
    /// ignore SIGCONT unless they were suspended. A late request doesn't extend
    /// the stop, since the wrapper outside this one is counting from its start.
    pub(crate) async fn stop(&self, signal: i32, depth: u32, urgent: impl Future<Output = ()>) {
        let deadline = Instant::now() + grace(PATIENT_GRACE, depth);
        self.forward(signal);
        tokio::select! {
            biased;
            () = urgent => {}
            () = self.wait_until_empty() => return,
            () = sleep_until(deadline) => return self.signal_all(libc::SIGKILL),
        }
        self.signal_all(libc::SIGCONT);
        let deadline = deadline.min(Instant::now() + grace(URGENT_GRACE, depth));
        let stopped = timeout_at(deadline, self.wait_until_empty()).await;
        if stopped.is_err() {
            self.signal_all(libc::SIGKILL);
        }
    }

    fn forward(&self, signal: i32) {
        let mut state = self.locked_state();
        state.stopping = true;
        for (pgid, signalled) in &mut state.groups {
            if !std::mem::replace(signalled, true) {
                let _ = nix_killpg(*pgid, signal);
            }
        }
    }

    fn signal_all(&self, signal: i32) {
        for pgid in self.locked_state().groups.keys() {
            let _ = nix_killpg(*pgid, signal);
        }
    }

    async fn wait_until_empty(&self) {
        while self.any_left() {
            sleep(EXIT_POLL_INTERVAL).await;
        }
    }

    fn any_left(&self) -> bool {
        let mut state = self.locked_state();
        state.groups.retain(|pgid, _| process_group_exists(*pgid));
        !state.groups.is_empty()
    }
}

/// Whether the process group still has members. On Linux that includes zombies,
/// so under an init that never reaps, a stop takes its full grace.
// qual:allow(complexity, unsafe) reason: "kill(2) has no safe wrapper in this crate"
fn process_group_exists(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks whether the group exists.
    if unsafe { libc::kill(-pgid, 0) } == 0 {
        return true;
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    !is_process_group_gone(errno, cfg!(target_vendor = "apple"))
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::process::Stdio;

    use tokio::io::{AsyncBufReadExt, BufReader, Lines};
    use tokio::process::ChildStdout;
    use tokio::time::timeout;

    use super::*;
    use crate::proxy::SHUTDOWN_TIMEOUT;

    /// Runs `script` as a delegate and waits for its first line of output, by
    /// which time its traps are set. `LOOP` in it stands for a wait that ends by
    /// itself after a while, in case a failed test leaves the process running.
    async fn spawn_script(
        groups: &DelegateGroups,
        script: &str,
    ) -> (Child, Lines<BufReader<ChildStdout>>) {
        let mut child = groups
            .spawn(shell(&script.replace("LOOP", LOOP)).stdout(Stdio::piped()))
            .expect("spawn delegate");
        let stdout = child.stdout.take().expect("stdout");
        let mut lines = BufReader::new(stdout).lines();
        assert_eq!(next_line(&mut lines).await, "ready");
        (child, lines)
    }

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.args(["-c", script]).process_group(0);
        command.kill_on_drop(true);
        command
    }

    async fn next_line(lines: &mut Lines<BufReader<ChildStdout>>) -> String {
        timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("delegate output in time")
            .expect("read delegate output")
            .expect("delegate output")
    }

    const LOOP: &str = "n=0; while [ $n -lt 1200 ]; do n=$((n+1)); sleep 0.05; done";
    const STUBBORN: &str = "trap '' TERM; echo ready; LOOP";

    #[tokio::test]
    async fn stop_kills_a_delegate_that_ignores_the_signal() {
        let groups = DelegateGroups::new();
        let (mut child, _lines) = spawn_script(&groups, STUBBORN).await;

        groups.stop(libc::SIGTERM, 6, ready(())).await;

        let status = timeout(Duration::from_secs(30), child.wait()).await;
        assert!(!status.expect("delegate killed").expect("wait").success());
    }

    #[tokio::test]
    async fn no_delegate_starts_once_stopping() {
        let groups = DelegateGroups::new();
        groups.stop(libc::SIGTERM, 0, ready(())).await;
        assert!(matches!(
            groups.spawn(&mut shell("exit 0")),
            Err(ProxyError::ShuttingDown)
        ));
    }

    #[tokio::test]
    async fn urgent_request_shortens_a_patient_stop() {
        let groups = DelegateGroups::new();
        let (_child, _lines) = spawn_script(&groups, STUBBORN).await;
        let started = Instant::now();
        groups
            .stop(libc::SIGTERM, 1, sleep(Duration::from_millis(50)))
            .await;
        assert!(started.elapsed() < grace(PATIENT_GRACE, 1));
    }

    /// Runs a patient stop of a delegate that ignores the signal, on a clock that
    /// skips the waiting. Returns how long the stop took on that clock.
    async fn time_stubborn_stop(urgent: impl Future<Output = ()>) -> Duration {
        let groups = DelegateGroups::new();
        let (mut child, _lines) = spawn_script(&groups, STUBBORN).await;
        tokio::time::pause();
        let started = Instant::now();
        groups.stop(libc::SIGTERM, 0, urgent).await;
        let elapsed = started.elapsed();
        tokio::time::resume();
        let status = timeout(Duration::from_secs(30), child.wait()).await;
        assert!(!status.expect("delegate killed").expect("wait").success());
        elapsed
    }

    #[tokio::test]
    async fn patient_stop_kills_at_its_deadline() {
        let elapsed = time_stubborn_stop(pending()).await;
        assert!(elapsed >= PATIENT_GRACE, "gave up after {elapsed:?}");
    }

    #[tokio::test]
    async fn late_urgent_request_does_not_extend_a_patient_stop() {
        // Created lazily, so that it counts from the stop and not from the setup.
        let urgent = async { sleep(PATIENT_GRACE - URGENT_GRACE / 4).await };
        let elapsed = time_stubborn_stop(urgent).await;
        assert!(
            elapsed < PATIENT_GRACE + URGENT_GRACE / 4,
            "took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn reaped_delegate_is_forgotten() {
        let groups = DelegateGroups::new();
        let mut child = groups.spawn(&mut shell("exit 0")).expect("spawn delegate");
        let pid = child.id();
        assert_eq!(groups.locked_state().groups.len(), 1);
        child.wait().await.expect("wait");
        groups.forget(pid);
        assert!(groups.locked_state().groups.is_empty());
    }

    #[tokio::test]
    async fn delegate_is_signalled_only_once() {
        let groups = DelegateGroups::new();
        let (mut child, mut lines) = spawn_script(
            &groups,
            "trap 'echo term' TERM; trap 'echo cont; exit' CONT; echo ready; LOOP",
        )
        .await;
        let pgid = child.id().expect("pid") as i32;

        groups.terminate(pgid).expect("terminate");
        assert_eq!(next_line(&mut lines).await, "term");
        // The shell runs pending traps in signal order, TERM before CONT, so
        // another SIGTERM from either call would show up first.
        groups.terminate(pgid).expect("terminate again");
        groups.forward(libc::SIGTERM);
        groups.signal_all(libc::SIGCONT);
        assert_eq!(next_line(&mut lines).await, "cont");
        child.wait().await.expect("wait");
    }

    #[tokio::test]
    async fn stop_waits_for_what_a_reaped_delegate_left_in_its_group() {
        let groups = DelegateGroups::new();
        let (mut child, mut lines) =
            spawn_script(&groups, "(trap '' TERM; echo ready; LOOP) & wait").await;
        let pid = child.id();

        let reaped = async {
            child.wait().await.expect("wait");
            groups.forget(pid);
            assert!(groups.any_left());
        };
        groups.stop(libc::SIGTERM, 6, reaped).await;

        // EOF: the leftover was the last holder of the pipe.
        let end = timeout(Duration::from_secs(30), lines.next_line()).await;
        assert_eq!(end.expect("leftover killed").expect("read"), None);
    }

    #[test]
    fn each_wrapper_gives_up_before_the_one_outside_it() {
        for (outermost, limit) in [
            (URGENT_GRACE, TERMINATE_GRACE),
            (PATIENT_GRACE, SHUTDOWN_TIMEOUT),
        ] {
            assert!(grace(outermost, 0) < limit);
            for depth in 0..6 {
                assert!(grace(outermost, depth + 1) < grace(outermost, depth));
            }
            assert_eq!(grace(outermost, u32::MAX), SHORTEST_GRACE);
        }
    }
}
