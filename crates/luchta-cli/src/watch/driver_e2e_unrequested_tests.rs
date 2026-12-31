//! Manifest and outside-input edits that no requested task needs.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::driver_e2e_logged_workspace::*;
use super::driver_e2e_support::{E2eHarness, WatchArgs};

/// `other` is requested and runs `core` first, but only through its task, so an
/// edit that affects `core` or its consumers doesn't select it. `core` reads
/// `tsconfig.json` from the root.
fn write_workspace_with_other_after_core(root: &Path) {
    write_workspace(root);
    fs::write(root.join("tsconfig.json"), "{}\n").expect("write tsconfig.json");
    let tasks = r##","core#build":{"worker":"fake","cache":{},"inputs":["src.txt","#tsconfig.json"]},"other#build":{"worker":"fake","cache":{},"inputs":["src.txt"],"dependsOn":["core#build"]},"#all":{"dependsOn":["other#build"]}"##;
    write_config(root, r#""src.txt""#, tasks);
}

fn write_file(harness: &E2eHarness, path: &str, contents: &str) -> PathBuf {
    let path = harness.workspace_root.join(path);
    fs::write(&path, contents).expect("edit file");
    path
}

/// Edits `path` alone, which selects nothing, and then together with `other`.
async fn assert_only_the_requested_edit_runs(args: WatchArgs, path: &str, versions: [&str; 2]) {
    let writer = write_workspace_with_other_after_core;
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    let structural = path == CORE;
    let edited = write_file(&harness, path, versions[0]);
    harness
        .send_batch(HashSet::from([edited]), structural)
        .await;
    assert_no_cycle_starts(&harness).await;

    let edited = write_file(&harness, path, versions[1]);
    let source = write_file(&harness, "packages/other/src.txt", "2\n");
    harness
        .send_batch(HashSet::from([edited, source]), structural)
        .await;
    wait_for_runs(&harness, &["other"], 2).await;
    harness.wait_for_completed_cycles(2).await;
    assert_no_cycle_starts(&harness).await;
    assert_stays_at(&harness, &["other"], 2).await;
    assert_stays_at(&harness, &CONSUMERS, 0).await;
    harness.shutdown().await;
}

fn other_only(task: &'static str) -> WatchArgs {
    WatchArgs {
        task,
        package: Some("other"),
        ..WatchArgs::default()
    }
}

async fn assert_exports_edit_selects_nothing(args: WatchArgs) {
    let versions = ["./2.js", "./3.js"].map(core_manifest);
    let versions = [versions[0].as_str(), versions[1].as_str()];
    assert_only_the_requested_edit_runs(args, CORE, versions).await;
}

#[tokio::test]
async fn exports_edit_without_a_requested_consumer_selects_nothing() {
    for task in ["build", "build*"] {
        assert_exports_edit_selects_nothing(other_only(task)).await;
    }
}

#[tokio::test]
async fn exports_edit_without_a_consumer_below_the_root_task_selects_nothing() {
    let args = WatchArgs {
        task: "all",
        top_level: true,
        ..WatchArgs::default()
    };
    assert_exports_edit_selects_nothing(args).await;
}

#[tokio::test]
async fn outside_input_of_an_unrequested_package_selects_nothing() {
    for task in ["build", "build*"] {
        let versions = ["{\"a\":1}\n", "{\"a\":2}\n"];
        assert_only_the_requested_edit_runs(other_only(task), "tsconfig.json", versions).await;
    }
}

/// Its inputs name the link, so only the target's path tells that `core` changed.
#[tokio::test]
async fn target_of_a_symlinked_input_in_an_unrequested_package_selects_nothing() {
    fn writer(root: &Path) {
        write_workspace_with_other_after_core(root);
        let source = root.join("packages/core/src.txt");
        fs::rename(&source, root.join("packages/core/target.txt")).expect("move source");
        std::os::unix::fs::symlink("target.txt", source).expect("link source");
    }
    let harness = started(E2eHarness::start_with_args(writer, other_only("build*")).await).await;
    harness
        .wait_for_input_watch_registration("core", "target.txt")
        .await;
    let edited = write_file(&harness, "packages/core/target.txt", "2\n");
    harness.send_batch(HashSet::from([edited]), false).await;
    assert_no_cycle_starts(&harness).await;
    harness.shutdown().await;
}

/// `#lint` belongs to a root package that depends on `core` and on `left-pad`.
fn write_workspace_with_root_lint(root: &Path, name: &str) {
    write_workspace_with_lockfile(root);
    let manifest = format!(
        r#"{{{name}"private":true,"workspaces":["packages/*"],"dependencies":{{"core":"^1.0.0","left-pad":"^1.0.0"}}}}"#
    );
    fs::write(root.join("package.json"), manifest).expect("write root manifest");
    fs::write(root.join("root.in"), "1\n").expect("write root input");
    let lint = r##","#lint":{"worker":"fake","cache":{},"inputs":["root.in"]}"##;
    write_config(root, r#""src.txt""#, lint);
}

fn write_workspace_with_named_root(root: &Path) {
    write_workspace_with_root_lint(root, r#""name":"repo","#);
}

fn write_workspace_with_nameless_root(root: &Path) {
    write_workspace_with_root_lint(root, "");
}

async fn bump_left_pad(harness: &E2eHarness) {
    let lockfile = harness.workspace_root.join("yarn.lock");
    let contents = fs::read_to_string(lockfile).expect("read yarn.lock");
    write_file(harness, "yarn.lock", &contents.replace("1.3.0", "1.3.1"));
    harness.send_lockfile_change().await;
}

/// The log has an empty package name for root tasks.
async fn assert_dependency_changes_rerun_the_root_task(writer: fn(&Path)) {
    let args = WatchArgs {
        task: "lint",
        top_level: true,
        ..WatchArgs::default()
    };
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    let unrelated = manifest("other", r#","exports":"./2.js""#);
    harness
        .edit_manifest_in_place("packages/other/package.json", &unrelated)
        .await;
    assert_no_cycle_starts(&harness).await;
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &[""], 2).await;
    bump_left_pad(&harness).await;
    wait_for_runs(&harness, &[""], 3).await;
    assert_stays_at(&harness, &[""], 3).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn dependency_change_of_a_named_root_reruns_its_task() {
    assert_dependency_changes_rerun_the_root_task(write_workspace_with_named_root).await;
}

#[tokio::test]
async fn dependency_change_of_a_nameless_root_reruns_its_task() {
    assert_dependency_changes_rerun_the_root_task(write_workspace_with_nameless_root).await;
}

/// Only root tasks can run for a root without a name.
#[tokio::test]
async fn dependency_change_of_a_nameless_root_selects_nothing_without_its_task() {
    let args = other_only("build*");
    let writer = write_workspace_with_nameless_root;
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    bump_left_pad(&harness).await;
    assert_no_cycle_starts(&harness).await;
    harness.shutdown().await;
}
