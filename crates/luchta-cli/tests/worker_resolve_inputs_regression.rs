use std::{
    process::Command,
    thread,
    time::{Duration, Instant},
};

use assert_cmd::prelude::*;
use assert_fs::prelude::*;
use assert_fs::TempDir;
use predicates::prelude::*;

mod common;

fn run_luchta(temp: &TempDir, task: &str) -> assert_cmd::assert::Assert {
    let mut cmd = Command::cargo_bin("luchta").unwrap();
    cmd.arg("run")
        .arg(task)
        .arg("--workspace-root")
        .arg(temp.path())
        .assert()
}

fn wait_for_path(path: &std::path::Path, timeout: Duration, label: &str) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {label}: {}", path.display());
}

fn write_resolve_inputs_worker(temp: &TempDir, resolved_inputs_json: &str) {
    let script = temp.child("resolve-inputs-worker.sh");
    script
        .write_str(&format!(
            r#"#!/bin/sh
set -eu
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"resolveTask"'*)
      printf '{{"type":"resolved","id":"%s","result":{{"decision":"modify","inputs":{}}}}}\n' "$id"
      ;;
    *'"type":"run"'*)
      cmd=$(printf '%s\n' "$line" | sed -n 's/.*"command":"\([^"]*\)".*/\1/p' | sed 's/\\"/"/g; s/\\\\/\\/g')
      cwd=$(printf '%s\n' "$line" | sed -n 's/.*"cwd":"\([^"]*\)".*/\1/p' | sed 's/\\"/"/g; s/\\\\/\\/g')
      (
        cd "$cwd"
        sh -lc "$cmd"
      )
      code=$?
      printf '{{"type":"done","id":"%s","exitCode":%s}}\n' "$id" "$code"
      ;;
  esac
done
"#,
            resolved_inputs_json
        ))
        .unwrap();
    common::set_executable(script.path());
}

fn init_basic_worker_workspace(temp: &TempDir, worker_inputs_json: &str, task_json: &str) {
    common::write_root_workspace(temp);
    temp.child("yarn.lock").write_str("").unwrap();
    write_resolve_inputs_worker(temp, worker_inputs_json);
    common::write_task_config_with_shell_worker(
        temp,
        temp.child("resolve-inputs-worker.sh").path(),
        task_json,
    );
    temp.child("packages/app").create_dir_all().unwrap();
    temp.child("packages/app/package.json")
        .write_str(
            r#"{
  "name": "app",
  "scripts": {
    "build": "echo ignored"
  }
}"#,
        )
        .unwrap();
    common::init_git(temp);
}

#[test]
fn worker_resolve_inputs_toctou_edit_skips_cache_write_and_reruns() {
    let temp = TempDir::new().unwrap();
    let task_json = r##""app#build":{"cache":{},"worker":"shell","inputs":["declared-ignored.txt"],"outputs":["counter.txt","out.txt"],"command":"cp resolved-input.txt out.txt; printf started > started-run; while [ ! -f allow-finish ]; do sleep 0.01; done; count=$(cat counter.txt 2>/dev/null || echo 0); count=$((count+1)); echo $count > counter.txt"}"##;
    init_basic_worker_workspace(&temp, r#"["resolved-input.txt"]"#, task_json);

    let pkg = temp.child("packages/app");
    let started = pkg.child("started-run");
    let allow_finish = pkg.child("allow-finish");
    pkg.child("resolved-input.txt").write_str("H1\n").unwrap();
    pkg.child("declared-ignored.txt")
        .write_str("declared\n")
        .unwrap();

    let workspace = temp.path().to_path_buf();
    let handle = thread::spawn(move || {
        let mut cmd = Command::cargo_bin("luchta").unwrap();
        cmd.arg("run")
            .arg("build")
            .arg("--workspace-root")
            .arg(&workspace)
            .output()
            .expect("luchta run completes")
    });

    wait_for_path(
        started.path(),
        Duration::from_secs(30),
        "worker start sentinel",
    );
    pkg.child("resolved-input.txt").write_str("H2\n").unwrap();
    allow_finish.write_str("go\n").unwrap();

    let output = handle.join().expect("thread join");
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("skipping cache write"), "stderr: {stderr}");
    pkg.child("counter.txt").assert("1\n");
    pkg.child("out.txt").assert("H1\n");

    run_luchta(&temp, "build").success();
    pkg.child("counter.txt").assert("2\n");
    pkg.child("out.txt").assert("H2\n");
}

#[test]
fn worker_resolve_inputs_narrowing_replaces_declared_inputs_end_to_end() {
    let temp = TempDir::new().unwrap();
    let task_json = r##""app#build":{"cache":{},"worker":"shell","inputs":["kept.txt","ignored.txt"],"outputs":["counter.txt"],"command":"count=$(cat counter.txt 2>/dev/null || echo 0); count=$((count+1)); echo $count > counter.txt"}"##;
    init_basic_worker_workspace(&temp, r#"["kept.txt"]"#, task_json);

    let pkg = temp.child("packages/app");
    pkg.child("kept.txt").write_str("A\n").unwrap();
    pkg.child("ignored.txt").write_str("X\n").unwrap();

    run_luchta(&temp, "build").success();
    pkg.child("counter.txt").assert("1\n");

    run_luchta(&temp, "build").success();
    pkg.child("counter.txt").assert("1\n");

    pkg.child("ignored.txt").write_str("Y\n").unwrap();
    common::git_commit_paths(
        temp.path(),
        &["packages/app/ignored.txt"],
        "edit ignored file",
    );
    run_luchta(&temp, "build").success();
    pkg.child("counter.txt").assert("1\n");

    pkg.child("kept.txt").write_str("B\n").unwrap();
    common::git_commit_paths(temp.path(), &["packages/app/kept.txt"], "edit kept file");
    run_luchta(&temp, "build").success();
    pkg.child("counter.txt").assert("2\n");
}

#[test]
fn worker_resolve_inputs_escape_path_fails_like_declared_inputs() {
    let temp = TempDir::new().unwrap();
    let task_json = r##""app#build":{"cache":{},"worker":"shell","outputs":["counter.txt"],"command":"count=$(cat counter.txt 2>/dev/null || echo 0); count=$((count+1)); echo $count > counter.txt"}"##;
    init_basic_worker_workspace(&temp, "[\"#../escape.txt\"]", task_json);

    run_luchta(&temp, "build")
        .failure()
        .stderr(predicate::str::contains("escape").or(predicate::str::contains("outside")));
}

/// Counts its runs in `counter.txt`. Declares no inputs, so every input comes
/// from the worker.
const COUNTING_TASK: &str = r##""app#build":{"cache":{},"worker":"shell","outputs":["counter.txt"],"command":"count=$(cat counter.txt 2>/dev/null || echo 0); count=$((count+1)); echo $count > counter.txt"}"##;

/// A workspace whose worker reports `worker_inputs_json` for `app#build`, next
/// to a package `@org/tsconfig` with a `base.json`.
fn init_shared_config_workspace(temp: &TempDir, worker_inputs_json: &str, task_json: &str) {
    temp.child("packages/tsconfig/package.json")
        .write_str(r#"{"name":"@org/tsconfig"}"#)
        .unwrap();
    temp.child("packages/tsconfig/base.json")
        .write_str("{}\n")
        .unwrap();
    temp.child("tsconfig.root.json").write_str("{}\n").unwrap();
    init_basic_worker_workspace(temp, worker_inputs_json, task_json);
}

/// Runs `app#build` and checks how often it has run so far.
fn assert_runs(temp: &TempDir, runs: u32) {
    run_luchta(temp, "build").success();
    temp.child("packages/app/counter.txt")
        .assert(format!("{runs}\n"));
}

/// Runs the task, expects a cache hit, and then a miss after each edit.
fn assert_edits_miss(temp: &TempDir, edited: &[&str]) {
    assert_runs(temp, 1);
    assert_runs(temp, 1);
    for (path, runs) in edited.iter().zip(2..) {
        temp.child(path)
            .write_str(&format!("{{ \"edit\": {runs} }}\n"))
            .unwrap();
        assert_runs(temp, runs);
        assert_runs(temp, runs);
    }
}

/// Runs the task and expects a cache hit after each edit of an untracked file.
fn assert_edits_hit(temp: &TempDir, edited: &[&str]) {
    assert_runs(temp, 1);
    for path in edited {
        temp.child(path).write_str("edited\n").unwrap();
        assert_runs(temp, 1);
    }
}

#[test]
fn files_a_worker_reports_outside_the_package_are_tracked() {
    let temp = TempDir::new().unwrap();
    init_shared_config_workspace(
        &temp,
        r#"["../tsconfig/base.json", "../../tsconfig.root.json"]"#,
        COUNTING_TASK,
    );

    assert_edits_miss(
        &temp,
        &["packages/tsconfig/base.json", "tsconfig.root.json"],
    );
}

#[cfg(unix)]
#[test]
fn a_workspace_file_reported_through_node_modules_is_tracked() {
    let temp = TempDir::new().unwrap();
    temp.child(".gitignore")
        .write_str("node_modules\n")
        .unwrap();
    let scope = temp.child("packages/app/node_modules/@org");
    scope.create_dir_all().unwrap();
    std::os::unix::fs::symlink("../../../tsconfig", scope.child("tsconfig").path()).unwrap();
    init_shared_config_workspace(
        &temp,
        r#"["node_modules/@org/tsconfig/base.json"]"#,
        COUNTING_TASK,
    );

    assert_edits_miss(&temp, &["packages/tsconfig/base.json"]);

    let why = || {
        Command::cargo_bin("luchta")
            .unwrap()
            .args(["why", "--show-inputs", "-p", "app", "build"])
            .arg("--workspace-root")
            .arg(temp.path())
            .assert()
            .success()
    };
    why().stdout(predicate::str::contains("up to date"));
    temp.child("packages/tsconfig/base.json")
        .write_str("edited\n")
        .unwrap();
    why()
        .stdout(predicate::str::contains("would run: input changed"))
        .stdout(predicate::str::contains("packages/tsconfig/base.json"))
        .stdout(predicate::str::contains("node_modules").not());
}

#[test]
fn a_reported_glob_whose_directory_is_missing_matches_files_created_later() {
    let temp = TempDir::new().unwrap();
    init_shared_config_workspace(&temp, r#"["../tsconfig/later/**/*.json"]"#, COUNTING_TASK);

    assert_edits_miss(&temp, &["packages/tsconfig/later/deep/new.json"]);
}

#[test]
fn reported_paths_luchta_does_not_track_are_ignored() {
    let temp = TempDir::new().unwrap();
    // Every reported path inside the workspace, including the excluded one.
    let reported_files = [
        "packages/app/node_modules/foo/a.json",
        ".yarn/cache/foo.zip/a.json",
        "packages/tsconfig/a.json",
    ];
    for path in reported_files {
        temp.child(path).write_str("{}\n").unwrap();
    }
    init_shared_config_workspace(
        &temp,
        r#"["../../../outside.json", "node_modules/foo/a.json", "../../.yarn/cache/foo.zip/a.json", "!../tsconfig/a.json"]"#,
        COUNTING_TASK,
    );

    assert_edits_hit(&temp, &reported_files);
}

#[test]
fn a_declared_path_outside_the_package_still_fails() {
    let temp = TempDir::new().unwrap();
    let task_json = COUNTING_TASK.replace(
        r#""cache":{}"#,
        r#""cache":{},"inputs":["../tsconfig/base.json"]"#,
    );
    init_shared_config_workspace(&temp, r#"["../tsconfig/base.json"]"#, &task_json);

    run_luchta(&temp, "build")
        .failure()
        .stderr(predicate::str::contains("escape").or(predicate::str::contains("outside")));
}

#[cfg(unix)]
#[test]
fn a_root_task_tracks_reported_package_files() {
    let temp = TempDir::new().unwrap();
    temp.child(".gitignore")
        .write_str("node_modules\n")
        .unwrap();
    let scope = temp.child("node_modules/@org");
    scope.create_dir_all().unwrap();
    std::os::unix::fs::symlink("../../packages/tsconfig", scope.child("tsconfig").path()).unwrap();
    let task_json = COUNTING_TASK.replace("app#build", "#build");
    init_shared_config_workspace(
        &temp,
        r#"["../outside.json", "node_modules/foo/a.json", "node_modules/@org/tsconfig/base.json"]"#,
        &task_json,
    );
    let assert_root_runs = |runs: &str| {
        common::run_luchta_top_level(&temp, "build").success();
        temp.child("counter.txt").assert(runs.to_owned());
    };

    assert_root_runs("1\n");
    assert_root_runs("1\n");
    temp.child("packages/tsconfig/base.json")
        .write_str("edited\n")
        .unwrap();
    assert_root_runs("2\n");
    assert_root_runs("2\n");
}

/// A git-ignored file in a directory whose name has glob characters.
#[cfg(unix)]
const GENERATED_FILE: &str = "packages/tsconfig/[id]/a.generated.json";

/// Adds `GENERATED_FILE` to the workspace, which a worker can report as
/// `node_modules/config/a.generated.json`. The mapped pattern needs escapes, and
/// read as a glob it would skip ignored files.
#[cfg(unix)]
fn init_generated_file_workspace(temp: &TempDir, worker_inputs_json: &str) {
    temp.child(".gitignore")
        .write_str("*.generated.json\nnode_modules\n")
        .unwrap();
    temp.child(GENERATED_FILE).write_str("{}\n").unwrap();
    let modules = temp.child("packages/app/node_modules");
    modules.create_dir_all().unwrap();
    std::os::unix::fs::symlink("../../tsconfig/[id]", modules.child("config").path()).unwrap();
    init_shared_config_workspace(temp, worker_inputs_json, COUNTING_TASK);
}

#[cfg(unix)]
#[test]
fn an_ignored_file_behind_a_link_to_a_name_with_glob_characters_is_tracked() {
    let temp = TempDir::new().unwrap();
    init_generated_file_workspace(&temp, r#"["node_modules/config/a.generated.json"]"#);

    assert_edits_miss(&temp, &[GENERATED_FILE]);

    let why = || {
        Command::cargo_bin("luchta")
            .unwrap()
            .args(["why", "--show-inputs", "-p", "app", "build"])
            .arg("--workspace-root")
            .arg(temp.path())
            .assert()
            .success()
    };
    why().stdout(predicate::str::contains("up to date"));
    temp.child(GENERATED_FILE).write_str("edited\n").unwrap();
    // `~` marks a modified file. A file `why` can't find is listed too, as
    // removed.
    why().stdout(predicate::str::contains(format!("~ {GENERATED_FILE}\n")));
}

/// `an_ignored_file_behind_a_link_to_a_name_with_glob_characters_is_tracked` is
/// the control: without the exclusion, an edit of the same file misses.
#[cfg(unix)]
#[test]
fn an_exclusion_removes_a_literal_input_with_glob_characters() {
    let temp = TempDir::new().unwrap();
    init_generated_file_workspace(
        &temp,
        r#"["node_modules/config/a.generated.json", "!**/*.generated.json"]"#,
    );

    assert_edits_hit(&temp, &[GENERATED_FILE]);
}

#[test]
fn an_installed_file_listed_in_the_config_stays_tracked() {
    let temp = TempDir::new().unwrap();
    temp.child(".gitignore")
        .write_str("node_modules\n")
        .unwrap();
    temp.child("packages/app/node_modules/foo/a.json")
        .write_str("{}\n")
        .unwrap();
    let task_json = COUNTING_TASK.replace(
        r#""cache":{}"#,
        r#""cache":{},"inputs":["node_modules/foo/a.json"]"#,
    );
    init_shared_config_workspace(&temp, r#"["node_modules/foo/a.json"]"#, &task_json);

    assert_edits_miss(&temp, &["packages/app/node_modules/foo/a.json"]);
}

/// Exclusions have no package, so they also apply to mapped inputs.
#[test]
fn a_reported_exclusion_removes_mapped_inputs_too() {
    const DIST_FILE: &str = "packages/tsconfig/dist/index.d.ts";
    let init = |worker_inputs_json: &str| {
        let temp = TempDir::new().unwrap();
        temp.child(DIST_FILE).write_str("1\n").unwrap();
        init_shared_config_workspace(&temp, worker_inputs_json, COUNTING_TASK);
        temp
    };

    // The control: without the exclusion, an edit of the file misses.
    let tracked = init(r#"["../tsconfig/dist/index.d.ts"]"#);
    assert_edits_miss(&tracked, &[DIST_FILE]);

    let excluded = init(r#"["../tsconfig/dist/index.d.ts", "!dist/**"]"#);
    assert_edits_hit(&excluded, &[DIST_FILE]);
}
