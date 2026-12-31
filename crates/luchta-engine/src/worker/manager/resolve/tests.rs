//! Real worker processes, so these run on real time. Limits are a second or
//! more to leave room for a loaded machine; exact timing is covered with paused
//! time in `reply_clock`.

use std::{
    fs,
    path::Path,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};

use futures::future::join_all;
use luchta_types::WorkerDefinition;
use luchta_worker::{ResolveDecision, ResolveMode, ResolveTask, WorkerRequest};
use tempfile::TempDir;
use tokio::time::Instant;

use super::super::tests::{wait_for_startup_file, write_worker_script};
use crate::{worker::handle::WorkerHandle, TaskResolver, WorkerManager};

const LIMIT: Duration = Duration::from_secs(1);

/// For requests that should be answered: no test waits this long, and a slow
/// machine doesn't reach it.
const AMPLE: Duration = Duration::from_secs(60);

/// Upper bound for one limit plus killing the worker, with slack for load.
/// Fewer than the limits a retry or a second batch per request would add up to.
const ONE_LIMIT_AND_SLACK: Duration = Duration::from_secs(10);

/// Prefix for worker scripts: record the start in `$DIR/starts`, and define
/// `reply TYPE REST`, which answers the request in `$line`.
const PRELUDE: &str = r#"echo $$ >> "$DIR/starts"
reply() {
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{"type":"%s","id":"%s",%s}\n' "$1" "$id" "$2"
}
accept() { reply resolved '"result":{"decision":"accept"}'; }
"#;

pub(in crate::worker::manager) struct Fixture {
    pub(in crate::worker::manager) dir: TempDir,
    pub(in crate::worker::manager) manager: WorkerManager,
}

impl Fixture {
    fn new(body: &str, limit: Duration) -> Self {
        let mut fixture = Self::with_workers(&["fake"], body);
        fixture.manager = fixture.manager.with_resolve_timeout(limit);
        fixture
    }

    /// One worker per name, all running the same script.
    pub(in crate::worker::manager) fn with_workers(names: &[&str], body: &str) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let script = format!("#!/bin/sh\nDIR='{}'\n{PRELUDE}{body}", dir.path().display());
        let path = write_worker_script(dir.path(), "worker.sh", &script);
        let definition = WorkerDefinition {
            // Without `exec`, some shells stay around as the group leader and
            // exit on SIGTERM whatever the script does with it.
            command: format!("exec {}", path.display()),
            depends_on: Vec::new(),
            env: std::collections::BTreeMap::new(),
            cache: None,
        };
        let definitions = names
            .iter()
            .map(|name| ((*name).to_owned(), definition.clone()));
        let manager = WorkerManager::new(definitions.collect());
        Self { dir, manager }
    }

    /// Starts the worker and waits until its script has written `$DIR/{file}`,
    /// so that slow process startup doesn't use up a request's limit.
    pub(in crate::worker::manager) async fn start(&self, file: &str) -> Arc<WorkerHandle> {
        let handle = self.manager.get_or_spawn("fake").await.expect("spawn");
        wait_for_startup_file(&self.dir.path().join(file)).await;
        handle
    }

    fn starts(&self) -> usize {
        read(&self.dir.path().join("starts")).lines().count()
    }
}

pub(in crate::worker::manager) fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

fn task(id: &str) -> ResolveTask {
    ResolveTask {
        id: id.to_owned(),
        name: "build".to_owned(),
        command: String::new(),
        package: "pkg".to_owned(),
        cwd: None,
        scripts: Vec::new(),
        inputs: Vec::new(),
        mode: ResolveMode::Run,
    }
}

/// Whether the process runs. An orphan stays a zombie where nothing reaps it,
/// as in some containers, so a zombie doesn't count.
pub(in crate::worker::manager) fn is_running(pid: &str) -> bool {
    let output = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", pid])
        .output()
        .expect("run ps");
    let state = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    !state.is_empty() && !state.starts_with('Z')
}

/// Waits until the process named in `pid_file` stops running.
async fn assert_stops_running(pid_file: &Path) {
    let pid = read(pid_file).trim().to_owned();
    let deadline = Instant::now() + Duration::from_secs(10);
    while is_running(&pid) {
        assert!(Instant::now() < deadline, "process {pid} still runs");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The worker writes to stderr all along, which must not restart the clock.
#[tokio::test]
async fn silent_worker_fails_with_worker_task_limit_and_stderr() {
    let worker = Fixture::new(
        "while :; do echo 'waiting for a license' >&2; sleep 0.1; done &\ncat >/dev/null\nexit\n",
        Duration::from_secs(2),
    );
    worker.start("starts").await;

    let resolve = worker.manager.resolve("fake", task("pkg#build"));
    let error = tokio::time::timeout(AMPLE, resolve)
        .await
        .expect("stderr output must not extend the limit")
        .expect_err("a silent worker must fail the request");

    for part in [
        "worker 'fake'",
        "task 'pkg#build'",
        "sent nothing for 2s",
        "LUCHTA_RESOLVE_TIMEOUT_SECS",
        "waiting for a license",
    ] {
        assert!(error.contains(part), "missing {part:?} in: {error}");
    }
    assert!(!error.contains("SIGTERM"), "our own signal shown: {error}");
    assert_eq!(worker.starts(), 1, "must not be retried");
}

/// Far more requests than the worker's stdin pipe and the request queue hold,
/// so most are blocked sending when the limit expires.
#[tokio::test]
async fn worker_that_never_reads_stdin_fails_every_pending_request_at_once() {
    let worker = Fixture::new("exec sleep 1000\n", LIMIT);
    worker.start("starts").await;
    let start = Instant::now();

    let outcomes = join_all((0..300).map(|index| {
        let mut request = task(&format!("pkg#task{index}"));
        request.command = "x".repeat(4096);
        worker.manager.resolve("fake", request)
    }))
    .await;

    let elapsed = start.elapsed();
    assert!(elapsed >= LIMIT, "gave up early, after {elapsed:?}");
    assert!(elapsed < ONE_LIMIT_AND_SLACK, "took {elapsed:?}");
    for (index, outcome) in outcomes.into_iter().enumerate() {
        let error = outcome.expect_err("no request was answered");
        let expected = format!("did not answer the resolve request for task 'pkg#task{index}'");
        assert!(error.contains(&expected), "{error}");
    }
    assert_eq!(worker.starts(), 1, "no request may start another process");
}

/// Runs a worker that never answers and checks that the process whose pid it
/// wrote to `$DIR/pid` is dead afterwards.
async fn assert_killed_after_timeout(body: &str) {
    let worker = Fixture::new(body, LIMIT);
    worker.start("pid").await;
    let error = worker
        .manager
        .resolve("fake", task("pkg#build"))
        .await
        .expect_err("a silent worker must fail the request");
    assert!(error.contains("did not answer"), "{error}");
    assert_stops_running(&worker.dir.path().join("pid")).await;
}

#[tokio::test]
async fn worker_that_ignores_sigterm_is_killed() {
    assert_killed_after_timeout(
        "trap '' TERM\necho $$ > \"$DIR/pid\"\nwhile :; do sleep 60; done\n",
    )
    .await;
}

#[tokio::test]
async fn child_that_ignores_sigterm_is_killed_when_the_worker_exits_first() {
    assert_killed_after_timeout(
        r#"sh -c 'trap "" TERM; echo $$ > "$0/pid"; exec sleep 1000' "$DIR" &
cat >/dev/null
exit
"#,
    )
    .await;
}

#[tokio::test]
async fn cancelling_the_kill_still_kills_the_process_group() {
    let worker = Fixture::new(
        r#"trap '' TERM
sh -c 'echo $$ > "$0/child"; exec sleep 1000' "$DIR" &
echo $$ > "$DIR/pid"
while :; do sleep 60; done
"#,
        LIMIT,
    );
    let handle = worker.start("pid").await;
    wait_for_startup_file(&worker.dir.path().join("child")).await;

    // Shorter than the wait between SIGTERM and SIGKILL.
    let kill = worker.manager.kill_unresponsive(&handle);
    let cancelled = tokio::time::timeout(Duration::from_millis(100), kill).await;

    assert!(
        cancelled.is_err(),
        "the kill finished before it was cancelled"
    );
    assert_stops_running(&worker.dir.path().join("pid")).await;
    assert_stops_running(&worker.dir.path().join("child")).await;
}

#[tokio::test]
async fn steady_replies_may_take_longer_than_the_limit_in_total() {
    let limit = Duration::from_secs(2);
    let worker = Fixture::new(
        "while IFS= read -r line; do sleep 0.3; accept; done\n",
        limit,
    );
    worker.start("starts").await;
    let start = Instant::now();

    let ids: Vec<String> = (0..10).map(|index| format!("pkg#task{index}")).collect();
    let requests = ids
        .iter()
        .map(|id| worker.manager.resolve("fake", task(id)));
    for outcome in join_all(requests).await {
        let result = outcome.expect("the worker kept answering");
        assert!(matches!(result.decision, ResolveDecision::Accept));
    }

    assert!(start.elapsed() > limit, "the queue was too short to matter");
    assert_eq!(worker.starts(), 1);
    worker.manager.shutdown().await;
}

/// The first process breaks off the connection and then takes longer to stop
/// than the limit.
#[tokio::test]
async fn crash_is_retried_even_if_stopping_the_worker_takes_longer_than_the_limit() {
    let worker = Fixture::new(
        r#"if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then
  trap '' TERM
  IFS= read -r line
  exec >&-
  while :; do sleep 60; done
fi
while IFS= read -r line; do accept; done
"#,
        Duration::from_secs(3),
    );
    worker.start("starts").await;

    let resolves = ["pkg#a", "pkg#b"].map(|id| worker.manager.resolve("fake", task(id)));
    for outcome in join_all(resolves).await {
        let result = outcome.expect("the crash is retried");
        assert!(matches!(result.decision, ResolveDecision::Accept));
    }

    assert_eq!(worker.starts(), 2);
    worker.manager.shutdown().await;
}

/// Silent in its first process, normal in later ones. The shell stays around to
/// keep stdout open: closing it counts as a crash.
const RECOVERS: &str = r#"if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then cat >/dev/null; exit; fi
while IFS= read -r line; do
  case "$line" in
    *'"type":"run"'*) reply done '"exitCode":0' ;;
    *) accept ;;
  esac
done
"#;

#[tokio::test]
async fn same_manager_resolves_through_a_fresh_process_after_a_timeout() {
    let mut worker = Fixture::new(RECOVERS, LIMIT);
    worker.start("starts").await;
    worker
        .manager
        .resolve("fake", task("pkg#build"))
        .await
        .expect_err("the first process is silent");

    worker.manager.resolve_timeout = AMPLE;
    worker
        .manager
        .resolve("fake", task("pkg#build"))
        .await
        .expect("the second process answers");

    assert_eq!(worker.starts(), 2);
    worker.manager.shutdown().await;
}

#[tokio::test]
async fn request_is_retried_once_when_the_worker_crashes() {
    let worker = Fixture::new(
        r#"IFS= read -r line
if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then exit 3; fi
accept
cat >/dev/null
exit
"#,
        AMPLE,
    );

    let result = worker
        .manager
        .resolve("fake", task("pkg#build"))
        .await
        .expect("the second process answers");

    assert!(matches!(result.decision, ResolveDecision::Accept));
    assert_eq!(worker.starts(), 2);
    worker.manager.shutdown().await;
}

#[tokio::test]
async fn run_job_on_a_killed_worker_is_retried() {
    let worker = Fixture::new(RECOVERS, LIMIT);
    worker.start("starts").await;
    let run = WorkerRequest::new("pkg#run", "echo hi");

    let (run, resolve) = tokio::join!(
        worker.manager.run_job("fake", run, None),
        worker.manager.resolve("fake", task("pkg#build")),
    );

    let error = resolve.expect_err("the first process is silent");
    assert!(error.contains("did not answer"), "{error}");
    assert_eq!(run.expect("the run is retried").exit_code, 0);
    assert_eq!(worker.starts(), 2);
    worker.manager.shutdown().await;
}

/// The first process ignores SIGTERM, so that the kill takes long enough to be
/// cancelled halfway.
#[tokio::test]
async fn run_job_is_retried_when_the_resolve_is_cancelled_during_the_kill() {
    let worker = Fixture::new(
        r#"if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then
  trap '' TERM
  IFS= read -r line
  echo "$line" > "$DIR/received"
  while :; do sleep 60; done
fi
while IFS= read -r line; do reply done '"exitCode":0'; done
"#,
        LIMIT,
    );
    let handle = worker.start("starts").await;
    let run = worker
        .manager
        .run_job("fake", WorkerRequest::new("pkg#run", "echo hi"), None);
    let cancel_resolve_during_kill = async {
        wait_for_startup_file(&worker.dir.path().join("received")).await;
        let kill_started = async {
            while !handle.is_shutdown.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            outcome = worker.manager.resolve("fake", task("pkg#build")) => {
                panic!("the resolve ended before it was cancelled: {outcome:?}")
            }
            () = kill_started => {}
        }
    };

    let (run, ()) = tokio::time::timeout(AMPLE, async {
        tokio::join!(run, cancel_resolve_during_kill)
    })
    .await
    .expect("the run must not wait for the killed worker");

    assert_eq!(run.expect("the run is retried").exit_code, 0);
    assert_eq!(worker.starts(), 2);
    worker.manager.shutdown().await;
}

#[tokio::test]
async fn run_jobs_have_no_time_limit() {
    let worker = Fixture::new(
        "while IFS= read -r line; do sleep 1; reply done '\"exitCode\":0'; done\n",
        Duration::from_millis(100),
    );
    let done = worker
        .manager
        .run_job("fake", WorkerRequest::new("pkg#run", "echo hi"), None)
        .await
        .expect("a slow run succeeds");
    assert_eq!(done.exit_code, 0);
    assert_eq!(worker.starts(), 1);
    worker.manager.shutdown().await;
}

#[tokio::test]
async fn waiting_past_the_warning_delay_uses_up_the_warning() {
    let mut worker = Fixture::new("cat >/dev/null\nexit\n", LIMIT);
    worker.manager.resolve_warning_delay = Duration::from_millis(50);
    let handle = worker.start("starts").await;

    worker
        .manager
        .resolve("fake", task("pkg#build"))
        .await
        .expect_err("a silent worker must fail the request");

    assert!(
        !handle.reply_clock.claim_warning(),
        "no warning was printed"
    );
}
