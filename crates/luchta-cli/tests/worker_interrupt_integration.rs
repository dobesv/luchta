// Linux-only: the tests find leftover processes through /proc.
#![cfg(target_os = "linux")]

//! Stopping a run must stop the task behind every bundled wrapper worker and
//! any chain of them (#1421).
//!
//! Each fixture tags its processes with an environment variable that all their
//! descendants inherit. That is how a test sees what outlived the run, whatever
//! group or parent a process ended up with, and how the fixture's `Drop` kills
//! it when an assertion fails.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use assert_fs::prelude::*;
use luchta_test_support::cargo_build_bin;
use luchta_worker::shell_single_quote;
use serde_json::Value;

const WORKER: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/interrupt_worker.py"
);
const TAG: &str = "LUCHTA_INTERRUPT_TEST";
/// Limit for steps whose duration doesn't matter, such as starting up.
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
/// Limit for an interrupted process to exit.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Limit for everything behind it to be gone after that. Shorter than the 3s
/// the watcher gives its jobs after stdin EOF, which would hide a lost signal.
const LEFTOVER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
enum Wrapper {
    Lazy,
    YarnFilter,
    CommandFilter,
    FileExistsFilter,
    ExtraResolve,
    Watcher,
}

use Wrapper::{Lazy, Watcher, YarnFilter};

impl Wrapper {
    /// The wrapper's command line up to and including `--`.
    fn prefix(self) -> String {
        let (name, args) = match self {
            Self::Lazy => ("luchta-lazy-worker", ""),
            Self::YarnFilter => ("luchta-yarn-filter", ""),
            Self::CommandFilter => ("luchta-command-filter", "true"),
            Self::FileExistsFilter => ("luchta-file-exists-filter", "package.json"),
            Self::ExtraResolve => ("luchta-extra-resolve-worker", RESOLVE_ONLY_WORKER),
            Self::Watcher => ("luchta-worker-watcher", "--watch never-touched.txt"),
        };
        let bin = cargo_build_bin(name);
        format!("{} {args} --", shell_single_quote(&bin.to_string_lossy()))
    }
}

/// Resolve worker for `luchta-extra-resolve-worker`: accepts every task.
const RESOLVE_ONLY_WORKER: &str = r#"python3 -c 'import json, sys
for line in sys.stdin:
    print(json.dumps({"type": "resolved", "id": json.loads(line)["id"], "result": {"decision": "accept"}}), flush=True)'"#;

struct Fixture {
    workspace: assert_fs::TempDir,
    state: assert_fs::TempDir,
    worker: String,
    child: Option<Child>,
}

impl Fixture {
    /// A workspace whose `build` and `fail` tasks use the fixture worker in
    /// `mode` behind `wrappers`, outermost first.
    fn new(wrappers: &[Wrapper], mode: &str) -> Self {
        let workspace = assert_fs::TempDir::new().expect("create workspace");
        let state = assert_fs::TempDir::new().expect("create state dir");
        let mut worker: String = wrappers
            .iter()
            .map(|wrapper| wrapper.prefix() + " ")
            .collect();
        worker += &format!(
            "python3 {} {mode} {}",
            shell_single_quote(WORKER),
            shell_single_quote(&state.path().to_string_lossy())
        );

        common::write_root_workspace(&workspace);
        workspace
            .child("packages/a/package.json")
            .write_str(r#"{"name":"a","version":"1.0.0","scripts":{"build":"x","fail":"x"}}"#)
            .expect("write package");
        let config = serde_json::json!({
            "concurrency": { "maxWeight": 4 },
            "workers": { "fx": { "command": worker } },
            "tasks": { "build": { "worker": "fx" }, "fail": { "worker": "fx" } },
        });
        workspace
            .child("config.json")
            .write_str(&config.to_string())
            .expect("write config");
        common::write_executable(
            workspace.child("luchta-config.sh").path(),
            "#!/bin/sh\ncat \"$(dirname \"$0\")/config.json\"\n",
        );
        common::init_git(&workspace);
        Self {
            workspace,
            state,
            worker,
            child: None,
        }
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.state.path().join(name)
    }

    fn spawn(&mut self, mut command: Command) -> &mut Child {
        command
            .env(TAG, self.state.path())
            .current_dir(self.workspace.path());
        self.child.insert(command.spawn().expect("spawn"))
    }

    fn start_luchta(&mut self, tasks: &[&str]) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_luchta"));
        command
            .arg("run")
            .args(tasks)
            .args(["--no-mem-pressure", "--no-cache", "--output", "summary"])
            .arg("--workspace-root")
            .arg(self.workspace.path())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.spawn(command);
    }

    /// Runs the wrapper chain without luchta, with one job in flight. The
    /// outermost wrapper takes itself for an inner one, which gives a signalled
    /// chain over 4s to stop instead of under one.
    fn start_chain_with_job(&mut self) {
        let mut command = Command::new("sh");
        command
            .args(["-c", &format!("exec {}", self.worker)])
            .env(luchta_worker::WRAPPER_DEPTH_ENV, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let stdin = self.spawn(command).stdin.as_mut().expect("stdin");
        writeln!(stdin, r#"{{"type":"run","id":"a#build","command":"x"}}"#).expect("send run");
        self.wait_for_marker("started");
    }

    fn wait_for_marker(&self, name: &str) {
        let path = self.marker(name);
        wait_until(STEP_TIMEOUT, || path.exists())
            .unwrap_or_else(|()| panic!("{name} never appeared"));
    }

    fn signal(&self, signal: i32) {
        let pid = self.child.as_ref().expect("started").id() as i32;
        assert_eq!(send_signal(pid, signal), 0);
    }

    fn wait_for_exit(&mut self, limit: Duration) -> ExitStatus {
        let child = self.child.as_mut().expect("started");
        let mut status = None;
        let _ = wait_until(limit, || {
            status = child.try_wait().expect("wait");
            status.is_some()
        });
        status.expect("the process should have exited")
    }

    fn assert_nothing_left(&self) {
        if wait_until(LEFTOVER_TIMEOUT, || self.leftovers().is_empty()).is_err() {
            let commands: Vec<_> = self.leftovers().into_iter().map(command_line).collect();
            panic!("still running: {commands:#?}");
        }
    }

    fn leftovers(&self) -> Vec<i32> {
        let tag = format!("{TAG}={}", self.state.path().display());
        std::fs::read_dir("/proc")
            .expect("read /proc")
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|pid| has_env_entry(*pid, &tag))
            .collect()
    }

    /// Starts `build` under luchta, interrupts luchta alone and checks that
    /// nothing it started is left.
    fn assert_interrupt_stops_everything(&mut self) {
        self.start_luchta(&["build"]);
        self.wait_for_marker("started");
        self.signal(libc::SIGINT);
        assert!(!self.wait_for_exit(EXIT_TIMEOUT).success());
        self.assert_nothing_left();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Repeated, because a process may fork just before it's killed.
        let _ = wait_until(STEP_TIMEOUT, || {
            let leftovers = self.leftovers();
            for pid in &leftovers {
                send_signal(*pid, libc::SIGKILL);
            }
            leftovers.is_empty()
        });
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
    }
}

fn wait_until(limit: Duration, mut condition: impl FnMut() -> bool) -> Result<(), ()> {
    let deadline = Instant::now() + limit;
    while !condition() {
        if Instant::now() >= deadline {
            return Err(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn send_signal(pid: i32, signal: i32) -> i32 {
    // SAFETY: callers pass a child they haven't waited for, or a pid just read
    // from /proc with the fixture's tag.
    unsafe { libc::kill(pid, signal) }
}

/// False for a process that is gone or a zombie, whose environment is empty.
fn has_env_entry(pid: i32, entry: &str) -> bool {
    std::fs::read(Path::new("/proc").join(pid.to_string()).join("environ"))
        .is_ok_and(|environ| environ.split(|b| *b == 0).any(|e| e == entry.as_bytes()))
}

fn command_line(pid: i32) -> String {
    let raw = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    format!(
        "{pid}: {}",
        String::from_utf8_lossy(&raw).replace('\0', " ")
    )
}

macro_rules! interrupt_tests {
    ($($name:ident: [$($wrapper:expr),+], $mode:literal;)+) => {$(
        #[test]
        fn $name() {
            Fixture::new(&[$($wrapper),+], $mode).assert_interrupt_stops_everything();
        }
    )+};
}

interrupt_tests! {
    // A worker that drains on EOF stops only if the signal reaches it.
    interrupt_stops_task_behind_lazy_worker: [Lazy], "drain";
    interrupt_stops_task_behind_yarn_filter: [YarnFilter], "drain";
    interrupt_stops_task_behind_command_filter: [Wrapper::CommandFilter], "drain";
    interrupt_stops_task_behind_file_exists_filter: [Wrapper::FileExistsFilter], "drain";
    interrupt_stops_task_behind_extra_resolve_worker: [Wrapper::ExtraResolve], "drain";
    interrupt_stops_task_behind_watcher: [Watcher], "drain";
    // The chain and worker behaviour reported in #1421.
    interrupt_stops_task_behind_yarn_filter_and_lazy_worker: [YarnFilter, Lazy], "cancel";
    interrupt_stops_task_behind_lazy_worker_and_yarn_filter: [Lazy, YarnFilter], "cancel";
    interrupt_stops_task_behind_three_wrappers: [YarnFilter, Lazy, YarnFilter], "cancel";
    interrupt_stops_task_behind_watcher_and_lazy_worker: [Watcher, Lazy], "cancel";
    // The watcher stops a worker that cancels on EOF even without a signal.
    interrupt_stops_task_behind_lazy_worker_and_watcher: [Lazy, Watcher], "drain";
    // A worker that ignores SIGTERM has to be killed by the innermost wrapper,
    // before the wrappers outside it are killed or give up.
    interrupt_kills_stubborn_worker_behind_one_wrapper: [Lazy], "ignore";
    interrupt_kills_stubborn_worker_behind_watcher: [Watcher], "ignore";
    interrupt_kills_stubborn_worker_behind_two_wrappers: [YarnFilter, Lazy], "ignore";
    interrupt_kills_stubborn_worker_behind_five_wrappers:
        [YarnFilter, Lazy, Watcher, Lazy, YarnFilter], "ignore";
}

#[test]
fn failed_task_stops_running_task_behind_a_chain() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy], "cancel");
    fixture.start_luchta(&["build", "fail"]);
    assert!(!fixture.wait_for_exit(STEP_TIMEOUT).success());
    assert!(fixture.marker("started").exists());
    fixture.assert_nothing_left();
}

/// The worker blocks on a full pipe, and so never finishes cleaning up, unless
/// the signal reaches it and its output is still read. That has to work even if
/// nobody reads the chain's own output any more, as when luchta has exited.
#[test]
fn signalled_worker_behind_a_chain_can_clean_up_with_output_closed() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy, Watcher], "cleanup");
    fixture.start_chain_with_job();
    let child = fixture.child.as_mut().expect("started");
    drop((child.stdout.take(), child.stderr.take()));
    fixture.signal(libc::SIGTERM);
    assert_eq!(
        fixture.wait_for_exit(EXIT_TIMEOUT).code(),
        Some(128 + libc::SIGTERM)
    );
    fixture.assert_nothing_left();
    assert!(fixture.marker("cleaned-up").exists());
}

/// The run ends on its own here, so the short limit for interrupted runs must not
/// apply.
#[test]
fn slow_cleanup_behind_a_chain_is_not_cut_short_after_a_successful_run() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy], "slow-cleanup");
    fixture.start_luchta(&["build"]);
    assert!(fixture.wait_for_exit(STEP_TIMEOUT).success());
    fixture.wait_for_marker("cleaned-up");
}

/// Resuming a suspended wrapper is no request to hurry when it's stopped later.
/// The worker needs longer than the short limit to clean up.
#[test]
fn earlier_sigcont_does_not_cut_cleanup_behind_a_chain_short() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy], "slow-cleanup");
    fixture.start_chain_with_job();
    fixture.signal(libc::SIGCONT);
    std::thread::sleep(Duration::from_secs(3));
    fixture.signal(libc::SIGTERM);
    fixture.wait_for_exit(EXIT_TIMEOUT);
    assert!(fixture.marker("cleaned-up").exists(), "was killed");
}

/// What an outer wrapper sends when the whole run is being stopped. The long
/// limit would be over 4s.
#[test]
fn sigcont_right_after_sigterm_makes_a_chain_hurry() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy], "ignore");
    fixture.start_chain_with_job();
    fixture.signal(libc::SIGTERM);
    fixture.signal(libc::SIGCONT);
    fixture.wait_for_exit(Duration::from_secs(3));
    fixture.assert_nothing_left();
}

#[test]
fn stdin_eof_alone_lets_a_job_behind_a_chain_finish() {
    let mut fixture = Fixture::new(&[YarnFilter, Lazy], "cancel");
    fixture.start_chain_with_job();
    let child = fixture.child.as_mut().expect("started");
    drop(child.stdin.take());
    let stdout = child.stdout.take().expect("stdout");
    std::fs::write(fixture.marker("release"), "").expect("release task");

    let done: Value = BufReader::new(stdout)
        .lines()
        .map(|line| serde_json::from_str(&line.expect("read line")).expect("valid JSON"))
        .find(|message: &Value| message["type"] == "done")
        .expect("the job should finish");
    assert_eq!(done["exitCode"], 0);
    assert!(fixture.wait_for_exit(STEP_TIMEOUT).success());
}

#[test]
fn signalled_chain_exits_with_the_signal_code_while_stdin_stays_open() {
    for signal in [libc::SIGINT, libc::SIGTERM] {
        let mut fixture = Fixture::new(&[YarnFilter, Lazy], "drain");
        fixture.start_chain_with_job();
        fixture.signal(signal);
        assert_eq!(
            fixture.wait_for_exit(EXIT_TIMEOUT).code(),
            Some(128 + signal)
        );
        fixture.assert_nothing_left();
    }
}
