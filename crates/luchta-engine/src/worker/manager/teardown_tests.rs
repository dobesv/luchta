//! Stopping workers that don't stop by themselves, with real processes.

use std::{sync::Arc, time::Duration};

use luchta_worker::{WorkerRequest, TERMINATE_GRACE};
use tokio::{
    sync::mpsc,
    time::{timeout, Instant},
};

use super::{
    resolve::tests::{is_running, read, Fixture},
    WorkerError,
};
use crate::worker::{handle::WorkerHandle, io_tasks::crash_all_jobs};

/// Leaves a process in the worker's group that ignores SIGTERM.
const STUBBORN_CHILD: &str = r#"
sh -c 'trap "" TERM; echo $$ > "$0/pid"; exec sleep 1000' "$DIR" &
while [ ! -s "$DIR/pid" ]; do sleep 0.01; done
"#;

/// A worker that ignores SIGTERM and a closed stdin.
const STUBBORN: &str = "trap '' TERM\necho $$ >> \"$DIR/pid\"\nwhile :; do sleep 60; done\n";

/// Shorter than the time between SIGTERM and SIGKILL.
const SHORT: Duration = Duration::from_millis(100);

fn worker(body: &str) -> Fixture {
    Fixture::with_workers(&["fake"], body)
}

fn pids(worker: &Fixture) -> Vec<String> {
    let pids = read(&worker.dir.path().join("pid"));
    pids.lines().map(str::to_owned).collect()
}

fn assert_stopped(worker: &Fixture) {
    for pid in pids(worker) {
        assert!(!is_running(&pid), "process {pid} still runs");
    }
}

/// Without an async runtime, for processes nobody waits for.
fn assert_stops(worker: &Fixture) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while pids(worker).iter().any(|pid| is_running(pid)) {
        assert!(std::time::Instant::now() < deadline, "worker still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test]
async fn shutdown_stops_a_child_that_outlives_the_shell() {
    let worker = worker(&format!("{STUBBORN_CHILD}cat >/dev/null\nexit\n"));
    worker.start("pid").await;
    worker.manager.shutdown().await;
    assert_stopped(&worker);
}

#[tokio::test]
async fn immediate_shutdown_stops_a_child_that_outlives_the_shell() {
    let worker = worker(&format!("{STUBBORN_CHILD}cat >/dev/null\nexit\n"));
    worker.start("pid").await;
    worker.manager.shutdown_immediate().await;
    assert_stopped(&worker);
}

#[tokio::test]
async fn child_that_outlives_the_shell_gets_time_to_exit_cleanly() {
    let worker = worker(
        r#"
sh -c 'trap "sleep 0.3; echo yes > \"$0/flushed\"; exit" TERM
echo $$ > "$0/pid"
while :; do sleep 0.05; done' "$DIR" &
cat >/dev/null
exit
"#,
    );
    worker.start("pid").await;
    worker.manager.shutdown().await;
    assert_stopped(&worker);
    assert!(worker.dir.path().join("flushed").exists(), "was killed");
}

#[tokio::test]
async fn shutdown_does_not_wait_for_an_empty_group() {
    // The fastest of a few, so that one hiccup of a loaded machine is fine.
    let mut fastest = Duration::MAX;
    for _ in 0..4 {
        let worker = worker("cat >/dev/null\nexit\n");
        worker.start("starts").await;
        let start = Instant::now();
        worker.manager.shutdown().await;
        fastest = fastest.min(start.elapsed());
    }
    assert!(fastest < Duration::from_millis(900), "took {fastest:?}");
}

#[tokio::test]
async fn workers_are_stopped_at_the_same_time() {
    let names = ["a", "b", "c", "d"];
    let worker = Fixture::with_workers(&names, STUBBORN);
    for name in names {
        worker.manager.get_or_spawn(name).await.expect("spawn");
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while !worker.dir.path().join("pid").exists() || pids(&worker).len() < names.len() {
        assert!(Instant::now() < deadline, "workers didn't start");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let start = Instant::now();
    worker.manager.shutdown_immediate().await;
    let elapsed = start.elapsed();

    assert_stopped(&worker);
    // Each one takes the full `TERMINATE_GRACE` until SIGKILL.
    assert!(elapsed < TERMINATE_GRACE * 3, "took {elapsed:?}");
}

/// What a second Ctrl-C does: drop the graceful shutdown for an immediate one.
#[tokio::test]
async fn immediate_shutdown_takes_over_from_a_dropped_graceful_one() {
    let worker = worker(STUBBORN);
    worker.start("pid").await;
    let graceful = timeout(SHORT, worker.manager.shutdown()).await;
    assert!(graceful.is_err(), "finished before it was dropped");

    let start = Instant::now();
    worker.manager.shutdown_immediate().await;
    let elapsed = start.elapsed();

    assert_stopped(&worker);
    // The graceful one alone would let the worker have 5 seconds first.
    assert!(elapsed < Duration::from_secs(5), "took {elapsed:?}");
}

/// The first worker process runs `first` and then never answers its job. The
/// second one notes in `$DIR/overlap` if the process in `$DIR/pid` still runs.
async fn assert_retry_waits_for_old_processes(first: &str) {
    let worker = worker(&format!(
        r#"
if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then
  IFS= read -r line
  {first}
fi
case "$(ps -o stat= -p "$(cat "$DIR/pid")")" in
  ''|Z*) ;;
  *) echo yes > "$DIR/overlap" ;;
esac
while IFS= read -r line; do reply done '"exitCode":0'; done
"#
    ));
    let request = WorkerRequest::new("pkg#build", "build");
    let done = worker.manager.run_job("fake", request, None).await;
    assert_eq!(done.expect("the retry succeeds").exit_code, 0);
    let overlap = worker.dir.path().join("overlap");
    assert!(!overlap.exists(), "retried next to the first attempt");
    worker.manager.shutdown().await;
    assert_stopped(&worker);
}

#[tokio::test]
async fn retry_after_a_crash_waits_for_the_processes_it_left() {
    assert_retry_waits_for_old_processes(&format!("{STUBBORN_CHILD}exit 3")).await;
}

#[tokio::test]
async fn retry_waits_for_a_worker_that_only_closed_its_stdout() {
    assert_retry_waits_for_old_processes(
        r#"trap '' TERM; echo $$ > "$DIR/pid"; exec >&-; while :; do sleep 60; done"#,
    )
    .await;
}

/// Like a wrapper, which gives its delegate time to clean up once stdin closes.
#[tokio::test]
async fn worker_that_closed_its_stdout_has_time_to_clean_up() {
    let worker = worker(
        r#"
if [ "$(wc -l < "$DIR/starts")" -eq 1 ]; then
  exec >&-
  cat >/dev/null
  sleep 1
  echo yes > "$DIR/cleaned"
  exit
fi
while IFS= read -r line; do reply done '"exitCode":0'; done
"#,
    );
    let request = WorkerRequest::new("pkg#build", "build");
    let done = worker.manager.run_job("fake", request, None).await;
    assert_eq!(done.expect("the retry succeeds").exit_code, 0);
    assert!(worker.dir.path().join("cleaned").exists(), "was killed");
    worker.manager.shutdown().await;
}

#[tokio::test]
async fn idle_worker_that_closes_its_stdout_is_stopped() {
    let worker = worker("exec >&-\ncat >/dev/null\nexit\n");
    let handle = worker.start("starts").await;
    timeout(Duration::from_secs(30), handle.torn_down())
        .await
        .expect("nothing stopped the worker");
}

#[tokio::test]
async fn shutdown_waits_for_a_worker_that_was_evicted_before() {
    let worker = worker(STUBBORN);
    let handle = worker.start("pid").await;
    let kill = timeout(SHORT, worker.manager.kill_unresponsive(&handle)).await;
    assert!(kill.is_err(), "finished before it was dropped");
    assert!(
        worker.manager.workers.lock().await.is_empty(),
        "not evicted"
    );

    worker.manager.shutdown().await;

    assert_stopped(&worker);
}

/// A job can pass the shutdown check just before the shutdown starts.
#[tokio::test]
async fn worker_that_starts_after_the_shutdown_is_stopped() {
    let worker = worker(STUBBORN);
    worker.manager.shutdown().await;
    let handle = worker.manager.get_or_spawn("fake").await.expect("spawn");
    timeout(Duration::from_secs(30), handle.torn_down())
        .await
        .expect("nothing stopped the worker");
}

/// Registers a worker that never exits, like one stuck in the kernel.
async fn register_unkillable(worker: &Fixture) -> Arc<WorkerHandle> {
    let (writer, mut requests) = mpsc::channel(64);
    tokio::spawn(async move { while requests.recv().await.is_some() {} });
    // No process has this pid. Nothing ever reports the worker's exit, which
    // is what the teardown waits for.
    let handle = Arc::new(WorkerHandle::new("fake", "stuck", i32::MAX, writer));
    worker.manager.track(&handle);
    let mut workers = worker.manager.workers.lock().await;
    workers.insert("fake".to_owned(), Arc::clone(&handle));
    handle
}

async fn wait_for_job(handle: &WorkerHandle) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while handle.jobs.lock().await.is_empty() {
        assert!(
            Instant::now() < deadline,
            "the job never reached the worker"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_on_a_worker_that_cannot_be_killed() {
    let worker = worker("exit\n");
    let handle = register_unkillable(&worker).await;
    let start = Instant::now();

    let job = worker
        .manager
        .run_job("fake", WorkerRequest::new("pkg#build", "build"), None);
    let shutdown = async {
        wait_for_job(&handle).await;
        worker.manager.shutdown_immediate().await;
    };
    let both = async { tokio::join!(job, shutdown) };
    let (outcome, ()) = timeout(Duration::from_secs(10), both)
        .await
        .expect("shutdown is bounded and closes the job's channel");

    assert!(matches!(outcome, Err(WorkerError::Crashed { .. })));
    // `KILL_WAIT` on top.
    let least = TERMINATE_GRACE + Duration::from_secs(5);
    assert!(start.elapsed() >= least, "gave up early");
}

#[tokio::test(start_paused = true)]
async fn retry_does_not_wait_forever_for_a_worker_that_cannot_be_killed() {
    let worker = worker("while IFS= read -r line; do reply done '\"exitCode\":0'; done\n");
    let handle = register_unkillable(&worker).await;

    let job = worker
        .manager
        .run_job("fake", WorkerRequest::new("pkg#build", "build"), None);
    let crash = async {
        wait_for_job(&handle).await;
        crash_all_jobs(&handle.jobs).await;
    };
    // Paused time only moves for the teardown's own timers, so a `timeout`
    // around this would go off while the new worker starts.
    let start = Instant::now();
    let (outcome, ()) = tokio::join!(job, crash);

    assert_eq!(outcome.expect("retried on a new worker").exit_code, 0);
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_secs(20), "waited {elapsed:?}");
}

/// The CLI ends with `std::process::exit`: the manager is dropped and no task
/// runs any more. The runtime isn't driven after `block_on`, which is the same.
#[test]
fn dropping_the_manager_kills_a_worker_that_is_being_stopped() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let mut worker = worker(STUBBORN);
    runtime.block_on(async {
        worker.start("pid").await;
        let shutdown = timeout(SHORT, worker.manager.shutdown_immediate()).await;
        assert!(shutdown.is_err(), "finished before it was dropped");
    });

    worker.manager = super::WorkerManager::new(Default::default());

    assert_stops(&worker);
}

/// An evicted worker is only known to its teardown, which ends with the
/// runtime.
#[test]
fn stopping_the_runtime_kills_a_worker_that_is_being_stopped() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let worker = worker(STUBBORN);
    runtime.block_on(async {
        let handle = worker.start("pid").await;
        let kill = worker.manager.kill_unresponsive(&handle);
        let killed = timeout(SHORT, kill).await;
        assert!(killed.is_err(), "finished before it was dropped");
    });

    drop(runtime);

    assert_stops(&worker);
}
