// The fixture worker is a Python script and the wrapper relies on Unix
// process groups; CI runs the test suite on Linux only.
#![cfg(unix)]

//! End-to-end tests for worker subtasks: a real `luchta run` against the
//! resident fixture worker in `tests/fixtures/subtask_worker.py`.
//!
//! The worker records every `run` request in `runs.log` and its progress as
//! `<id> <event>` lines in `events.log` (both in a state directory outside the
//! workspace). Its per-job behaviour comes from `plan.json` in that directory.
//! Each run also writes a `LUCHTA_SCHED_TRACE`, which some tests read back to
//! check who held weight when.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use assert_fs::prelude::*;
use luchta_test_support::require_nextest;
use luchta_worker::shell_single_quote;
use serde_json::Value;

mod common;

const SUBTASK_WORKER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/subtask_worker.py"
);
const LEGACY_WRAPPER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/legacy_wrapper.py"
);

/// Generous bound for the worker to reach a step; the worker itself gives up
/// after 60 s, so a regression fails instead of hanging.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);

/// What sits between luchta and the fixture worker.
#[derive(Clone, Copy)]
enum Wrapper {
    /// luchta talks to the worker directly.
    None,
    /// A wrapper that predates subtasks and strips the offer.
    Legacy,
    /// `luchta-lazy-worker`, which spawns the worker on its first `run`.
    LazyWorker,
    /// `luchta-worker-watcher`, watching a file nobody touches.
    Watcher,
    /// `luchta-worker-watcher`, watching [`RELOAD_FILE`]. What luchta sends it
    /// is copied to [`TO_WATCHER_LOG`], and its lifecycle log goes to
    /// [`WATCHER_LOG`], so a test can wait for either.
    ReloadedWatcher,
}

/// Files in the state directory, see [`Wrapper::ReloadedWatcher`].
const RELOAD_FILE: &str = "reload.txt";
const TO_WATCHER_LOG: &str = "to-watcher.log";
const WATCHER_LOG: &str = "watcher.log";

fn build_bin(name: &str) -> PathBuf {
    escargot::CargoBuild::new()
        .bin(name)
        .package(name)
        .run()
        .unwrap_or_else(|e| panic!("build {name}: {e}"))
        .path()
        .to_path_buf()
}

fn lazy_worker_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| build_bin("luchta-lazy-worker"))
}

fn watcher_bin() -> &'static Path {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| build_bin("luchta-worker-watcher"))
}

/// Shell-quotes a path for the worker command line, which luchta runs
/// through `sh -c`.
fn quoted(path: &Path) -> String {
    shell_single_quote(&path.to_string_lossy())
}

/// The worker command line for `wrapper` around `worker`.
fn worker_command(wrapper: Wrapper, worker: String, state: &Path) -> String {
    match wrapper {
        Wrapper::None => worker,
        Wrapper::Legacy => format!("python3 {} {worker}", quoted(Path::new(LEGACY_WRAPPER))),
        Wrapper::LazyWorker => format!("{} -- {worker}", quoted(lazy_worker_bin())),
        Wrapper::Watcher => format!(
            "{} --watch never-touched.txt -- {worker}",
            quoted(watcher_bin())
        ),
        Wrapper::ReloadedWatcher => format!(
            "tee {} | LUCHTA_WORKER_WATCHER_DEBUG=1 {} --watch {} --debounce-ms 50 -- {worker} 2>{}",
            quoted(&state.join(TO_WATCHER_LOG)),
            quoted(watcher_bin()),
            quoted(&state.join(RELOAD_FILE)),
            quoted(&state.join(WATCHER_LOG)),
        ),
    }
}

/// A workspace package: its name, the scripts it defines and the workspace
/// packages it depends on.
struct Pkg<'a> {
    name: &'a str,
    scripts: &'a [&'a str],
    deps: &'a [&'a str],
}

/// A temp workspace wired to the fixture worker, plus the worker's state dir.
struct Fixture {
    workspace: assert_fs::TempDir,
    state: assert_fs::TempDir,
}

impl Fixture {
    /// Writes the packages, a config whose `tasks` map is `tasks_json` (every
    /// task gets `"worker":"fx"`), and the worker plan. The worker runs
    /// behind `wrapper`.
    fn new(packages: &[Pkg<'_>], tasks_json: &str, plan: Value, wrapper: Wrapper) -> Self {
        let workspace = assert_fs::TempDir::new().expect("create workspace");
        let state = assert_fs::TempDir::new().expect("create worker state dir");
        common::write_root_workspace(&workspace);
        for pkg in packages {
            write_package(&workspace, pkg);
        }
        state
            .child("plan.json")
            .write_str(&plan.to_string())
            .expect("write worker plan");

        let worker = format!(
            "python3 {} {}",
            quoted(Path::new(SUBTASK_WORKER)),
            quoted(state.path())
        );
        // A JSON string literal, quotes included.
        let command = Value::from(worker_command(wrapper, worker, state.path())).to_string();
        common::write_executable(
            workspace.child("luchta-config.sh").path(),
            &format!(
                "#!/bin/sh\ncat <<'EOF'\n{{\"concurrency\":{{\"maxWeight\":4}},\"workers\":{{\"fx\":{{\"command\":{command}}}}},\"tasks\":{tasks_json}}}\nEOF\n"
            ),
        );
        common::init_git(&workspace);
        Self { workspace, state }
    }

    fn luchta(&self, tasks: &[&str]) -> Command {
        self.luchta_command("run", tasks)
    }

    fn luchta_command(&self, subcommand: &str, tasks: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_luchta"));
        cmd.env("NO_COLOR", "1")
            .env("LUCHTA_SCHED_TRACE", self.trace_path())
            .env_remove("LUCHTA_NO_WORKER_SUBTASKS")
            .arg(subcommand)
            .args(tasks)
            .arg("--no-mem-pressure")
            .arg("--output")
            .arg("summary")
            .arg("--workspace-root")
            .arg(self.workspace.path());
        cmd
    }

    fn run(&self, tasks: &[&str]) -> Output {
        self.luchta(tasks).output().expect("run luchta")
    }

    fn spawn(&self, tasks: &[&str]) -> Child {
        self.luchta(tasks)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn luchta")
    }

    fn trace_path(&self) -> PathBuf {
        self.state.path().join("trace.jsonl")
    }

    fn events(&self) -> Vec<String> {
        read_lines(&self.state.path().join("events.log"))
    }

    /// Index of the first event starting with `prefix`.
    fn event_index(&self, prefix: &str) -> Option<usize> {
        self.events()
            .iter()
            .position(|line| line.starts_with(prefix))
    }

    fn has_event(&self, prefix: &str) -> bool {
        self.event_index(prefix).is_some()
    }

    fn wait_for_event(&self, prefix: &str) {
        let deadline = Instant::now() + STEP_TIMEOUT;
        while !self.has_event(prefix) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for worker event {prefix:?}; events: {:#?}",
                self.events()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asserts event `first` was logged before event `second`.
    fn assert_before(&self, first: &str, second: &str) {
        let events = self.events();
        let a = self.event_index(first);
        let b = self.event_index(second);
        assert!(
            matches!((a, b), (Some(a), Some(b)) if a < b),
            "expected {first:?} before {second:?}; events: {events:#?}"
        );
    }

    /// `run` requests the worker received for `id`.
    fn runs_for(&self, id: &str) -> Vec<Value> {
        read_lines(&self.state.path().join("runs.log"))
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).expect("run request is JSON"))
            .filter(|request| request["id"] == id)
            .collect()
    }

    fn trace(&self) -> Vec<Value> {
        read_lines(&self.trace_path())
            .iter()
            .map(|line| serde_json::from_str::<Value>(line).expect("trace line is JSON"))
            .collect()
    }

    fn has_cache_record(&self, task_id: &str) -> bool {
        luchta_cache::Cache::open(&self.workspace.path().join(".luchta/cache"))
            .expect("open local cache")
            .read(task_id)
            .is_some()
    }

    /// Adds a line to the worker's event log, for a `wait_event` in the plan.
    fn log_event(&self, event: &str) {
        self.append_line("events.log", event);
    }

    fn append_line(&self, name: &str, line: &str) {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.state.path().join(name))
            .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()))
            .unwrap_or_else(|error| panic!("append to {name}: {error}"));
    }

    /// Whether a line of the state file `name` contains all of `parts`.
    fn logged(&self, name: &str, parts: &[&str]) -> bool {
        read_lines(&self.state.path().join(name))
            .iter()
            .any(|line| parts.iter().all(|part| line.contains(part)))
    }

    /// Changes the watched file until the watcher has started a drain. The
    /// first change can come before the watch is set up; changes during a
    /// drain are ignored.
    fn reload_until_draining(&self) -> bool {
        self.append_line(RELOAD_FILE, "changed");
        self.logged(WATCHER_LOG, &["draining generation 0"])
    }

    fn release(&self, barrier: &str) {
        self.state
            .child(barrier)
            .write_str("")
            .expect("release barrier");
    }
}

fn write_package(workspace: &assert_fs::TempDir, pkg: &Pkg<'_>) {
    let scripts = pkg
        .scripts
        .iter()
        .map(|script| format!("\"{script}\":\"echo {script}\""))
        .collect::<Vec<_>>()
        .join(",");
    let deps = pkg
        .deps
        .iter()
        .map(|dep| format!("\"{dep}\":\"workspace:*\""))
        .collect::<Vec<_>>()
        .join(",");
    let dir = workspace.child(format!("packages/{}", pkg.name));
    dir.child("package.json")
        .write_str(&format!(
            "{{\"name\":\"{}\",\"version\":\"1.0.0\",\"scripts\":{{{scripts}}},\"dependencies\":{{{deps}}}}}",
            pkg.name
        ))
        .expect("write package.json");
    dir.child("src.txt")
        .write_str(&format!("{}\n", pkg.name))
        .expect("write package input");
}

fn read_lines(path: &Path) -> Vec<String> {
    match fs::read_to_string(path) {
        Ok(text) => text.lines().map(str::to_owned).collect(),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => panic!("read {}: {error}", path.display()),
    }
}

fn describe(output: &Output) -> String {
    format!(
        "status: {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn wait_with_timeout(child: Child) -> Output {
    Drained::new(child).wait()
}

/// A child whose stdout and stderr are drained on their own threads so a
/// chatty child can't block on a full pipe while we poll for its exit.
struct Drained {
    child: Child,
    stdout: std::thread::JoinHandle<Vec<u8>>,
    stderr: std::thread::JoinHandle<Vec<u8>>,
}

impl Drained {
    fn new(mut child: Child) -> Self {
        fn drain(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut pipe) = pipe {
                    let _ = pipe.read_to_end(&mut buf);
                }
                buf
            })
        }
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());
        Self {
            child,
            stdout,
            stderr,
        }
    }

    /// Polls until `ready()` holds, panicking with the child's output if it
    /// exits first or the step times out.
    fn wait_until(mut self, what: &str, ready: impl Fn() -> bool) -> Self {
        let deadline = Instant::now() + STEP_TIMEOUT;
        while !ready() {
            if self.child.try_wait().expect("poll luchta").is_some() {
                panic!(
                    "luchta exited while waiting for {what}\n{}",
                    describe(&self.wait())
                );
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                panic!("timed out waiting for {what}\n{}", describe(&self.wait()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        self
    }

    fn wait(mut self) -> Output {
        let deadline = Instant::now() + STEP_TIMEOUT;
        let status = loop {
            if let Some(status) = self.child.try_wait().expect("poll luchta") {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                panic!("luchta did not exit within {STEP_TIMEOUT:?}");
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        Output {
            status,
            stdout: self.stdout.join().expect("stdout reader"),
            stderr: self.stderr.join().expect("stderr reader"),
        }
    }
}

/// Index of the first trace event matching `pred`.
fn trace_index(trace: &[Value], pred: impl Fn(&Value) -> bool) -> Option<usize> {
    trace.iter().position(pred)
}

fn is_task_event(event: &Value, ev: &str, task: &str) -> bool {
    event["ev"] == ev && event["kind"] == "task" && event["task"] == task
}

/// Packages for the overlap tests: `gate#prep` holds a slot until the test
/// task has reached `prep_waits_for`; `lib#build` depends on it, so it only
/// asks for weight after the test task is already running.
const OVERLAP_PACKAGES: &[Pkg<'static>] = &[
    Pkg {
        name: "app",
        scripts: &["test"],
        deps: &[],
    },
    Pkg {
        name: "gate",
        scripts: &["prep"],
        deps: &[],
    },
    Pkg {
        name: "lib",
        scripts: &["build"],
        deps: &[],
    },
];

/// Budget 4: test weight 3 plus prep weight 1 fill it; the build needs 2.
/// `test` is defined for `app` only: weight-3 `test` tasks in the other
/// packages would queue ahead of `gate#prep` and starve it.
const OVERLAP_TASKS: &str = r#"{"app#test":{"worker":"fx","weight":3},"prep":{"worker":"fx","weight":1},"build":{"worker":"fx","weight":2,"dependsOn":["gate#prep"]}}"#;

/// (a) A weight-2 build that becomes ready while the subtask-spawning test
/// task runs is admitted before that task finishes: the test task gave up its
/// weight 3 when it spawned, and its two weight-1 subtasks leave room.
#[test]
fn build_starts_while_subtask_spawning_test_task_runs() {
    require_nextest();
    let fx = Fixture::new(
        OVERLAP_PACKAGES,
        OVERLAP_TASKS,
        serde_json::json!({
            "gate#prep": {"wait_event": "app#test spawned"},
            "app#test": {
                "subtasks": [["unit-1", 1], ["unit-2", 1]],
                "hold_until": "lib#build start",
            },
        }),
        Wrapper::None,
    );

    let output = fx.run(&["test", "build"]);
    assert!(
        output.status.success(),
        "{}\nevents: {:#?}",
        describe(&output),
        fx.events()
    );

    assert!(!fx.has_event("gate#test") && !fx.has_event("lib#test"));
    assert_eq!(fx.runs_for("app#test")[0]["subtasks"], 2);
    // The worker holds both grants until the build has started, so the build
    // ran while the test task (and its subtasks) were still in flight.
    fx.assert_before("lib#build start", "app#test settled unit-1");
    fx.assert_before("lib#build start", "app#test done 0");
    assert!(fx.has_event("app#test grant unit-1 1"));
    assert!(fx.has_event("app#test grant unit-2 1"));

    let trace = fx.trace();
    let parent_released = trace_index(&trace, |e| is_task_event(e, "released", "app#test"))
        .expect("parent permit release traced");
    let build_granted = trace_index(&trace, |e| is_task_event(e, "acquire_granted", "lib#build"))
        .expect("build grant traced");
    assert!(
        parent_released < build_granted,
        "parent weight must be released before the build is admitted: {trace:#?}"
    );
    let subtask_grants = trace
        .iter()
        .filter(|e| e["ev"] == "acquire_granted" && e["kind"] == "subtask")
        .count();
    assert_eq!(subtask_grants, 2, "{trace:#?}");
}

/// Packages for the caching tests: `consumer#test` depends on `app#test`.
const CHAIN_PACKAGES: &[Pkg<'static>] = &[
    Pkg {
        name: "app",
        scripts: &["test"],
        deps: &[],
    },
    Pkg {
        name: "consumer",
        scripts: &["test"],
        deps: &["app"],
    },
];

const CHAIN_TASKS: &str =
    r#"{"test":{"worker":"fx","weight":1,"dependsOn":["^test"],"cache":{},"inputs":["src.txt"]}}"#;

/// (b) The test task's `done` waits behind the worker's teardown barrier.
/// Until the barrier opens, every subtask has settled but the package is not
/// finished: no cache record exists and the dependent has not started.
#[test]
fn teardown_barrier_holds_cache_record_and_dependent_until_done() {
    require_nextest();
    let fx = Fixture::new(
        CHAIN_PACKAGES,
        CHAIN_TASKS,
        serde_json::json!({
            "app#test": {
                "subtasks": [["unit-1", 1], ["unit-2", 1]],
                "teardown_barrier": "release-teardown",
            },
        }),
        Wrapper::None,
    );

    let child = fx.spawn(&["test"]);
    fx.wait_for_event("app#test teardown-waiting");
    assert!(fx.has_event("app#test settled unit-1"));
    assert!(fx.has_event("app#test settled unit-2"));
    // Give a wrongly early completion time to show up before checking.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !fx.has_cache_record("app#test"),
        "no cache record may exist before done"
    );
    assert!(
        !fx.has_event("consumer#test start"),
        "dependent must not start before done; events: {:#?}",
        fx.events()
    );

    fx.release("release-teardown");
    let output = wait_with_timeout(child);
    assert!(
        output.status.success(),
        "{}\nevents: {:#?}",
        describe(&output),
        fx.events()
    );
    assert!(fx.has_cache_record("app#test"));
    fx.assert_before("app#test done 0", "consumer#test start");
}

/// (c) A second run over unchanged inputs is a cache hit for every task and
/// sends no `run` to the worker.
#[test]
fn warm_cache_sends_no_run_to_the_worker() {
    require_nextest();
    let fx = Fixture::new(
        CHAIN_PACKAGES,
        CHAIN_TASKS,
        serde_json::json!({
            "app#test": {"subtasks": [["unit-1", 1], ["unit-2", 2]]},
        }),
        Wrapper::None,
    );

    let first = fx.run(&["test"]);
    assert!(first.status.success(), "{}", describe(&first));
    assert_eq!(fx.runs_for("app#test").len(), 1);
    assert_eq!(fx.runs_for("consumer#test").len(), 1);
    let runs_after_first = read_lines(&fx.state.path().join("runs.log"));

    let second = fx.run(&["test"]);
    assert!(second.status.success(), "{}", describe(&second));
    assert_eq!(
        read_lines(&fx.state.path().join("runs.log")),
        runs_after_first,
        "warm run must not send any run request; {}",
        describe(&second)
    );
}

/// (d) A failing subtask makes the worker finish with a non-zero `done`. The
/// package fails, its dependent does not run, and the next run executes it
/// again instead of skipping it.
#[test]
fn failing_subtask_fails_package_and_is_not_cached() {
    require_nextest();
    let fx = Fixture::new(
        CHAIN_PACKAGES,
        CHAIN_TASKS,
        serde_json::json!({
            "app#test": {
                "subtasks": [["unit-1", 1], ["unit-2", 1]],
                "fail_key": "unit-2",
            },
        }),
        Wrapper::None,
    );

    for attempt in 1..=2 {
        let output = fx.run(&["test"]);
        assert!(
            !output.status.success(),
            "run {attempt} must fail; {}",
            describe(&output)
        );
        assert_eq!(
            fx.runs_for("app#test").len(),
            attempt,
            "run {attempt} must execute app#test again"
        );
        assert!(fx.runs_for("consumer#test").is_empty());
    }
    // Every key settled before the worker reported the failure.
    fx.assert_before("app#test settled unit-2", "app#test done 1");
    assert!(!fx.has_event("consumer#test"));
}

/// (e) `done 0` while an announced key never got `subtaskDone` is a protocol
/// error: the task fails even though the worker reported success, and the
/// next run executes it again.
#[test]
fn done_zero_with_unsettled_subtask_fails() {
    require_nextest();
    let fx = Fixture::new(
        CHAIN_PACKAGES,
        CHAIN_TASKS,
        serde_json::json!({
            "app#test": {
                "subtasks": [["unit-1", 1], ["unit-2", 1]],
                "unsettled_key": "unit-2",
            },
        }),
        Wrapper::None,
    );

    let output = fx.run(&["test"]);
    assert!(!output.status.success(), "{}", describe(&output));
    assert!(fx.has_event("app#test done 0"), "{:#?}", fx.events());
    assert!(!fx.has_event("app#test settled unit-2"));
    let all_output = describe(&output);
    assert!(
        all_output.contains("protocol error") && all_output.contains("unsettled"),
        "expected an unsettled-subtask protocol error; {all_output}"
    );
    assert!(fx.runs_for("consumer#test").is_empty());

    // The failed run left logs behind, but it is no cache hit.
    let rerun = fx.run(&["test"]);
    assert!(!rerun.status.success(), "{}", describe(&rerun));
    assert_eq!(fx.runs_for("app#test").len(), 2);
}

/// (f) A wrapper that predates subtasks drops the offer. The worker takes its
/// own fallback path and the test task keeps its weight 3 until `done`, so
/// the weight-2 build that becomes ready meanwhile waits for it.
#[test]
fn wrapper_that_strips_offer_keeps_worker_on_fallback_with_parent_permit() {
    require_nextest();
    let fx = Fixture::new(
        OVERLAP_PACKAGES,
        OVERLAP_TASKS,
        serde_json::json!({
            "gate#prep": {"wait_event": "app#test fallback"},
            "app#test": {
                "subtasks": [["unit-1", 1], ["unit-2", 1]],
                "fallback_after": "gate#prep done",
                "fallback_watch_event": "lib#build start",
                "fallback_watch": 2,
            },
        }),
        Wrapper::Legacy,
    );

    let output = fx.run(&["test", "build"]);
    assert!(
        output.status.success(),
        "{}\nevents: {:#?}",
        describe(&output),
        fx.events()
    );

    assert!(!fx.has_event("gate#test") && !fx.has_event("lib#test"));
    let request = &fx.runs_for("app#test")[0];
    assert!(
        request.get("subtasks").is_none(),
        "the wrapper must strip the offer: {request}"
    );
    assert!(fx.has_event("app#test fallback"));
    assert!(!fx.has_event("app#test spawned"));
    assert!(!fx.has_event("app#test saw lib#build start"));
    fx.assert_before("app#test done 0", "lib#build start");

    let trace = fx.trace();
    assert!(
        trace
            .iter()
            .all(|e| e["kind"] != "subtask" && e["ev"] != "subtasks_announced"),
        "no subtask may be admitted: {trace:#?}"
    );
    let parent_granted = trace_index(&trace, |e| is_task_event(e, "acquire_granted", "app#test"))
        .expect("parent grant traced");
    let parent_released = trace_index(&trace, |e| is_task_event(e, "released", "app#test"))
        .expect("parent release traced");
    let build_requested = trace_index(&trace, |e| {
        is_task_event(e, "acquire_requested", "lib#build")
    })
    .expect("build request traced");
    let build_granted = trace_index(&trace, |e| is_task_event(e, "acquire_granted", "lib#build"))
        .expect("build grant traced");
    assert_eq!(trace[parent_granted]["weight"], 3);
    assert!(
        build_requested < parent_released && parent_released < build_granted,
        "the build must wait for the parent's permit: {trace:#?}"
    );
}

/// `run` requests in `runs.log`, in arrival order.
fn all_runs(fx: &Fixture) -> Vec<Value> {
    read_lines(&fx.state.path().join("runs.log"))
        .iter()
        .map(|line| serde_json::from_str::<Value>(line).expect("run request is JSON"))
        .collect()
}

/// A chain fixture whose `app#test` spawns subtasks when it is offered them.
fn switch_fixture() -> Fixture {
    Fixture::new(
        CHAIN_PACKAGES,
        CHAIN_TASKS,
        serde_json::json!({
            "app#test": {"subtasks": [["unit-1", 1], ["unit-2", 1]]},
        }),
        Wrapper::None,
    )
}

/// Asserts no `run` frame offered subtasks and the worker fell back.
fn assert_nothing_offered(fx: &Fixture) {
    let runs = all_runs(fx);
    assert_eq!(runs.len(), 2, "{runs:#?}");
    for request in &runs {
        assert!(
            request.get("subtasks").is_none(),
            "no run frame may carry subtasks: {request}"
        );
    }
    assert!(fx.has_event("app#test fallback"), "{:#?}", fx.events());
    assert!(!fx.has_event("app#test spawned"));
}

/// The off switch: a CLI flag, an environment variable, or neither.
#[derive(Clone, Copy)]
enum Switch {
    Default,
    Flag,
    Env,
}

fn apply_switch(cmd: &mut Command, switch: Switch) {
    match switch {
        Switch::Default => {}
        Switch::Flag => {
            cmd.arg("--no-worker-subtasks");
        }
        Switch::Env => {
            cmd.env("LUCHTA_NO_WORKER_SUBTASKS", "1");
        }
    }
}

fn run_with_switch(switch: Switch) -> Fixture {
    let fx = switch_fixture();
    let mut cmd = fx.luchta(&["test"]);
    apply_switch(&mut cmd, switch);
    let output = cmd.output().expect("run luchta");
    assert!(output.status.success(), "{}", describe(&output));
    fx
}

#[test]
fn no_worker_subtasks_flag_stops_the_run_offer() {
    require_nextest();
    assert_nothing_offered(&run_with_switch(Switch::Flag));
}

#[test]
fn no_worker_subtasks_env_stops_the_run_offer() {
    require_nextest();
    assert_nothing_offered(&run_with_switch(Switch::Env));
}

/// Runs `luchta watch test` until the first cycle has finished both tasks,
/// then stops it with SIGINT.
fn watch_with_switch(switch: Switch) -> Fixture {
    let fx = switch_fixture();
    let mut cmd = fx.luchta_command("watch", &["test"]);
    apply_switch(&mut cmd, switch);
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn luchta watch");
    let pid = child.id();
    let child =
        Drained::new(child).wait_until("consumer#test done", || fx.has_event("consumer#test done"));
    let status = Command::new("kill")
        .arg("-INT")
        .arg(pid.to_string())
        .status()
        .expect("send SIGINT");
    assert!(status.success(), "kill -INT failed: {status:?}");
    let output = child.wait();
    assert!(
        fx.has_event("consumer#test done 0"),
        "{}\nevents: {:#?}",
        describe(&output),
        fx.events()
    );
    fx
}

#[test]
fn watch_offers_subtasks_by_default() {
    require_nextest();
    let fx = watch_with_switch(Switch::Default);
    assert_eq!(fx.runs_for("app#test")[0]["subtasks"], 2);
    assert!(fx.has_event("app#test spawned"), "{:#?}", fx.events());
}

#[test]
fn no_worker_subtasks_flag_stops_the_watch_offer() {
    require_nextest();
    assert_nothing_offered(&watch_with_switch(Switch::Flag));
}

#[test]
fn no_worker_subtasks_env_stops_the_watch_offer() {
    require_nextest();
    assert_nothing_offered(&watch_with_switch(Switch::Env));
}

/// Packages for the bad-version tests: `app#test` spawns, `lib#build` is a
/// sibling on the same worker connection.
const VERSION_PACKAGES: &[Pkg<'static>] = &[
    Pkg {
        name: "app",
        scripts: &["test"],
        deps: &[],
    },
    Pkg {
        name: "lib",
        scripts: &["build"],
        deps: &[],
    },
];

const VERSION_TASKS: &str =
    r#"{"app#test":{"worker":"fx","weight":1},"lib#build":{"worker":"fx","weight":1}}"#;

/// `app#test` sends a `spawnSubtasks` with `spawn_version` through `wrapper`
/// while `lib#build` is in flight on the same worker. The engine treats it
/// like a spawn it never offered: `app#test` fails with a protocol error and
/// is not retried, the worker is replaced, and `lib#build` is retried once
/// and succeeds (`--continue` keeps fail-fast from cancelling
/// that retry). Returns the combined luchta output.
fn bad_spawn_version_through(wrapper: Wrapper, spawn_version: Value) -> String {
    let fx = Fixture::new(
        VERSION_PACKAGES,
        VERSION_TASKS,
        serde_json::json!({
            "app#test": {
                "wait_event": "lib#build holding",
                "subtasks": [["unit-1", 1]],
                "spawn_version": spawn_version,
            },
            "lib#build": {"hold_first_run": true},
        }),
        wrapper,
    );

    let child = fx
        .luchta(&["test", "build"])
        .arg("--continue")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn luchta");
    let output = wait_with_timeout(child);
    let all_output = describe(&output);
    assert!(
        !output.status.success(),
        "{all_output}\nevents: {:#?}",
        fx.events()
    );
    assert!(
        fx.has_event("app#test spawning"),
        "{all_output}\nevents: {:#?}",
        fx.events()
    );
    assert!(
        all_output.contains("protocol error"),
        "expected a protocol error; {all_output}"
    );
    assert_eq!(fx.runs_for("app#test").len(), 1, "offender is not retried");
    assert!(!fx.has_event("app#test grant"), "{:#?}", fx.events());
    assert_eq!(fx.runs_for("lib#build").len(), 2, "sibling is retried once");
    assert!(
        fx.has_event("lib#build done 0"),
        "{all_output}\nevents: {:#?}",
        fx.events()
    );
    all_output
}

const NO_VERSION: &str = "spawnSubtasks has no subtask protocol version";
const VERSION_THREE: &str = "spawnSubtasks uses subtask protocol version 3; offered 1..=2";

#[test]
fn spawn_without_version_through_lazy_worker_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::LazyWorker, "missing".into());
    assert!(output.contains(NO_VERSION), "{output}");
}

#[test]
fn spawn_with_null_version_through_lazy_worker_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::LazyWorker, Value::Null);
    assert!(output.contains(NO_VERSION), "{output}");
}

#[test]
fn spawn_with_version_three_through_lazy_worker_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::LazyWorker, 3.into());
    assert!(output.contains(VERSION_THREE), "{output}");
}

#[test]
fn spawn_without_version_through_watcher_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::Watcher, "missing".into());
    assert!(output.contains(NO_VERSION), "{output}");
}

#[test]
fn spawn_with_null_version_through_watcher_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::Watcher, Value::Null);
    assert!(output.contains(NO_VERSION), "{output}");
}

#[test]
fn spawn_with_version_three_through_watcher_is_a_protocol_error() {
    require_nextest();
    let output = bad_spawn_version_through(Wrapper::Watcher, 3.into());
    assert!(output.contains(VERSION_THREE), "{output}");
}

/// The engine's grants survive the lazy worker and the watcher: a full
/// subtask exchange through each succeeds.
#[test]
fn grants_round_trip_through_lazy_worker_and_watcher() {
    require_nextest();
    for wrapper in [Wrapper::LazyWorker, Wrapper::Watcher] {
        let fx = Fixture::new(
            CHAIN_PACKAGES,
            CHAIN_TASKS,
            serde_json::json!({
                "app#test": {"subtasks": [["unit-1", 1], ["unit-2", 1]]},
            }),
            wrapper,
        );
        let output = wait_with_timeout(fx.spawn(&["test"]));
        assert!(
            output.status.success(),
            "{}\nevents: {:#?}",
            describe(&output),
            fx.events()
        );
        assert!(fx.has_event("app#test settled unit-1"));
        assert!(fx.has_event("app#test settled unit-2"));
    }
}

/// A held run gives its weight 3 to the weight-2 build and gets it back only
/// after the build finishes. It can still spawn subtasks once it has resumed.
fn held_run_lends_its_weight_through(wrapper: Wrapper) {
    let fx = Fixture::new(
        OVERLAP_PACKAGES,
        OVERLAP_TASKS,
        serde_json::json!({
            "gate#prep": {"wait_event": "app#test held"},
            "app#test": {
                "held_until": "lib#build start",
                "subtasks": [["unit-1", 1]],
                "spawn_version": 2,
            },
            "lib#build": {"wait_event": "app#test ready"},
        }),
        wrapper,
    );

    let output = wait_with_timeout(fx.spawn(&["test", "build"]));
    assert!(
        output.status.success(),
        "{}\nevents: {:#?}",
        describe(&output),
        fx.events()
    );
    fx.assert_before("app#test held", "lib#build start");
    fx.assert_before("lib#build done 0", "app#test resumed");
    fx.assert_before("app#test resumed", "app#test settled unit-1");

    let trace = fx.trace();
    let held = trace_index(&trace, |e| e["ev"] == "run_held" && e["task"] == "app#test")
        .expect("hold traced");
    let build_granted = trace_index(&trace, |e| is_task_event(e, "acquire_granted", "lib#build"))
        .expect("build grant traced");
    let build_released = trace_index(&trace, |e| is_task_event(e, "released", "lib#build"))
        .expect("build release traced");
    let resumed = trace_index(&trace, |e| {
        e["ev"] == "run_resumed" && e["task"] == "app#test"
    })
    .expect("resume traced");
    assert!(
        held < build_granted && build_released < resumed,
        "{trace:#?}"
    );
}

#[test]
fn held_run_lends_its_weight_to_another_task() {
    require_nextest();
    held_run_lends_its_weight_through(Wrapper::None);
}

#[test]
fn held_run_lends_its_weight_through_lazy_worker() {
    require_nextest();
    held_run_lends_its_weight_through(Wrapper::LazyWorker);
}

#[test]
fn held_run_lends_its_weight_through_watcher() {
    require_nextest();
    held_run_lends_its_weight_through(Wrapper::Watcher);
}

/// Budget 4: the parent, `gate#prep` and `lib#build` all fit at once.
const RELOAD_TASKS: &str = r#"{"app#test":{"worker":"fx","weight":1},"prep":{"worker":"fx","weight":1},"build":{"worker":"fx","weight":2,"dependsOn":["gate#prep"]}}"#;

/// The reload stall of #1392: the parent's unit needs 3 of the 4 weight while
/// the weight-2 build waits in the watcher for the parent to finish. If the
/// build kept its weight, neither could go on.
#[test]
fn watcher_reload_finishes_while_a_run_waits_behind_a_subtask_parent() {
    require_nextest();
    let fx = Fixture::new(
        OVERLAP_PACKAGES,
        RELOAD_TASKS,
        serde_json::json!({
            "gate#prep": {"wait_event": "harness draining"},
            "app#test": {
                "wait_event": "harness build-sent",
                "subtasks": [["unit-1", 3]],
            },
        }),
        Wrapper::ReloadedWatcher,
    );

    let child = Drained::new(fx.spawn(&["test", "build"]))
        .wait_until("the parent and the gate to start", || {
            fx.has_event("app#test start") && fx.has_event("gate#prep start")
        })
        .wait_until("the drain", || fx.reload_until_draining());
    fx.log_event("harness draining");
    let child = child.wait_until("the build's run to reach the watcher", || {
        fx.logged(TO_WATCHER_LOG, &[r#""type":"run""#, r#""id":"lib#build""#])
    });
    fx.log_event("harness build-sent");
    let output = child.wait();
    assert!(
        output.status.success(),
        "{}\nevents: {:#?}\nwatcher: {:#?}",
        describe(&output),
        fx.events(),
        read_lines(&fx.state.path().join(WATCHER_LOG))
    );

    assert_eq!(fx.runs_for("app#test").len(), 1);
    assert_eq!(fx.runs_for("lib#build").len(), 1);
    fx.assert_before("app#test done 0", "lib#build start");
    assert!(fx.logged(WATCHER_LOG, &["started worker generation 1"]));

    let trace = fx.trace();
    let index = |ev: &str, kind: &str, task: &str| {
        trace_index(&trace, |e| {
            e["ev"] == ev && e["task"] == task && (kind.is_empty() || e["kind"] == kind)
        })
        .unwrap_or_else(|| panic!("no {ev} for {task}: {trace:#?}"))
    };
    let held = index("run_held", "", "lib#build");
    let unit_granted = index("acquire_granted", "subtask", "app#test");
    let resumed = index("run_resumed", "", "lib#build");
    assert!(held < unit_granted && unit_granted < resumed, "{trace:#?}");
}
