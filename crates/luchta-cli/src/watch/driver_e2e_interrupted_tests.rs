//! Reruns that a later change cancels before every selected package ran.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::driver_e2e_logged_workspace::*;
use super::driver_e2e_support::{E2eHarness, WatchArgs};

/// Starts rerunning `core`'s consumers and stops while `lib` runs, so `app`
/// is still to come.
async fn hold_rerun(harness: &E2eHarness) {
    hold(&harness.workspace_root, "lib");
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(harness, &["lib"], 2).await;
}

/// `README.md` is no task's input, so its batch selects nothing.
#[tokio::test]
async fn save_that_selects_nothing_does_not_drop_the_consumers() {
    let harness = start(write_workspace).await;
    hold_rerun(&harness).await;
    let before = harness.cancellation_count();
    harness.send_outside_change().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    wait_for_runs(&harness, &["app"], 2).await;
    assert_stays_at(&harness, &["app"], 2).await;
    assert_stays_at(&harness, &["core", "other"], 1).await;
    harness.shutdown().await;
}

/// `other`, `optional` and `peer` aren't requested, nor is a dependency of
/// `app`.
async fn assert_interrupted_rerun_continues(args: WatchArgs, writer: fn(&Path)) {
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    hold_rerun(&harness).await;
    let before = harness.cancellation_count();
    harness.send_outside_change().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    wait_for_runs(&harness, &["app"], 2).await;
    assert_stays_at(&harness, &["lib", "app"], 2).await;
    assert_stays_at(&harness, &["core"], 1).await;
    assert_stays_at(&harness, &["other", "optional", "peer"], 0).await;

    // Nothing is left over once that has run.
    harness.send_outside_change().await;
    assert_no_cycle_starts(&harness).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn interrupted_rerun_for_one_package_continues() {
    for task in ["build", "build*"] {
        let args = WatchArgs {
            task,
            package: Some("app"),
            ..WatchArgs::default()
        };
        assert_interrupted_rerun_continues(args, write_workspace).await;
    }
}

#[tokio::test]
async fn interrupted_rerun_below_a_root_task_continues() {
    let args = WatchArgs {
        task: "all",
        top_level: true,
        ..WatchArgs::default()
    };
    assert_interrupted_rerun_continues(args, write_workspace_with_root_task).await;
}

/// The change that interrupts the rerun removes the one package left to run.
#[tokio::test]
async fn removing_the_interrupted_package_does_not_end_watch() {
    let args = WatchArgs {
        task: "build*",
        package: Some("*p*"),
        ..WatchArgs::default()
    };
    let harness = started(E2eHarness::start_with_args(write_workspace, args).await).await;
    hold(&harness.workspace_root, "lib");
    edit_source(&harness, "lib").await;
    wait_for_runs(&harness, &["lib"], 2).await;
    let before = harness.cancellation_count();
    harness.remove_package("packages/app");
    let removed = harness.workspace_root.join("packages/app");
    harness.send_structural_change_for_path(removed).await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    harness.wait_for_completed_cycles(2).await;
    harness.send_outside_change().await;
    assert_no_cycle_starts(&harness).await;
    harness.shutdown().await;
}

async fn save_source(harness: &E2eHarness, package: &str, contents: &str) {
    let source = format!("packages/{package}/src.txt");
    let source = harness.workspace_root.join(source);
    fs::write(&source, contents).expect("edit source");
    harness.send_batch(HashSet::from([source]), false).await;
}

/// Saves the source of `edited`, and while that rerun waits for `other`, has
/// `remove` take away the last match of one request. Watch only ends when the
/// next save selects something, with `error`.
async fn assert_lost_request_ends_watch_at_the_next_save(
    (writer, args): (fn(&Path), WatchArgs),
    edited: &str,
    remove: fn(&Path) -> PathBuf,
    error: &str,
) {
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    hold(&harness.workspace_root, "other");
    save_source(&harness, edited, "2\n").await;
    wait_for_runs(&harness, &["other"], 2).await;
    let before = harness.cancellation_count();
    let removed = remove(&harness.workspace_root);
    harness.send_structural_change_for_path(removed).await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "other");
    harness.wait_for_completed_cycles(2).await;
    assert_no_cycle_starts(&harness).await;

    save_source(&harness, edited, "3\n").await;
    let ended = harness.wait_for_error().await;
    assert!(ended.contains(error), "{ended}");
}

/// `#all` is left to run, but `-p app` matches nothing any more.
#[tokio::test]
async fn removing_the_last_requested_package_does_not_end_watch_at_once() {
    fn writer(root: &Path) {
        write_workspace(root);
        let tasks = r##","app#all":{"worker":"fake","inputs":["src.txt"]},"#all":{"worker":"fake","inputs":["src.txt"],"dependsOn":["other#build"]}"##;
        write_config(root, r#""src.txt""#, tasks);
    }
    fn remove(root: &Path) -> PathBuf {
        let package = root.join("packages/app");
        fs::remove_dir_all(&package).expect("remove package");
        package
    }
    let args = WatchArgs {
        task: "all",
        package: Some("app"),
        top_level: true,
        ..WatchArgs::default()
    };
    let error = "No packages matched: [app]";
    assert_lost_request_ends_watch_at_the_next_save((writer, args), "other", remove, error).await;
}

fn write_config_with_app_after_other(root: &Path, more_tasks: &str) {
    let app = r#","app#build":{"worker":"fake","dependsOn":["other#build"],"inputs":["src.txt"]}"#;
    let tasks = uncached("other") + app + more_tasks;
    write_config(root, r#""src.txt""#, &tasks);
}

/// `app#build` is left to run, but `lint` matches nothing any more.
#[tokio::test]
async fn removing_the_last_requested_task_does_not_end_watch_at_once() {
    fn writer(root: &Path) {
        write_workspace(root);
        write_config_with_app_after_other(
            root,
            r#","app#lint":{"worker":"fake","inputs":["src.txt"]}"#,
        );
    }
    fn remove(root: &Path) -> PathBuf {
        write_config_with_app_after_other(root, "");
        root.join("luchta-config.sh")
    }
    let args = WatchArgs {
        task: "build lint",
        ..WatchArgs::default()
    };
    let error = "task 'lint' not found";
    assert_lost_request_ends_watch_at_the_next_save((writer, args), "app", remove, error).await;
}

fn uncached(package: &str) -> String {
    format!(r#","{package}#build":{{"worker":"fake","dependsOn":["^build"],"inputs":["src.txt"]}}"#)
}

fn write_workspace_with_uncached_lib(root: &Path) {
    write_workspace(root);
    write_config(root, r#""src.txt""#, &uncached("lib"));
}

/// `lib` writes a file it doesn't declare, which cancels its own cycle.
#[tokio::test]
async fn task_that_cancels_its_own_cycle_does_not_run_forever() {
    let harness = start_live(write_workspace_with_uncached_lib).await;
    let root = &harness.workspace_root;
    set_task(
        root,
        "lib",
        "sleep 0.05; echo x >> packages/lib/undeclared.txt; sleep 0.5",
    );
    fs::write(root.join(CORE), core_manifest("./2.js")).expect("edit manifest");
    wait_for_runs(&harness, &["app"], 2).await;
    assert_settles(&harness).await;
    assert!(harness.cancellation_count() > 0, "nothing was cancelled");

    // A later edit reruns only what it concerns.
    let lib_runs = runs(&harness, "lib");
    fs::write(root.join("packages/other/src.txt"), "2\n").expect("edit source");
    wait_for_runs(&harness, &["other"], 2).await;
    assert_stays_at(&harness, &["lib"], lib_runs).await;
    harness.shutdown().await;
}

fn write_workspace_with_uncached_core(root: &Path) {
    write_workspace(root);
    write_config(root, r#""src.txt""#, &uncached("core"));
}

/// Edits the source of `core`, whose task writes new bytes to `written` well
/// before it finishes, and waits until `reader` has seen them.
async fn assert_rewritten_input_settles(
    args: WatchArgs,
    writer: fn(&Path),
    written: &str,
    reader: &str,
) {
    let harness = started(E2eHarness::start_live(writer, args).await).await;
    let root = &harness.workspace_root;
    let script = format!("sleep 0.05; echo x >> {written}; sleep 0.5");
    set_task(root, "core", &script);
    fs::write(root.join("packages/core/src.txt"), "2\n").expect("edit source");
    wait_for_runs(&harness, &[reader], 2).await;
    assert_settles(&harness).await;
    assert!(harness.cancellation_count() > 0, "nothing was cancelled");
    harness.shutdown().await;
}

/// Every run of `core` selects `other`, and cancels the cycle that was going to
/// run the consumers.
#[tokio::test]
async fn task_that_rewrites_another_packages_input_does_not_run_forever() {
    let writer = write_workspace_with_uncached_core;
    let args = WatchArgs::default();
    assert_rewritten_input_settles(args, writer, "packages/other/src.txt", "other").await;
}

fn write_workspace_with_generated_input(root: &Path) {
    write_workspace(root);
    fs::write(root.join("packages/core/generated.txt"), "1\n").expect("write generated file");
    let lib = r#","lib#build":{"worker":"fake","cache":{},"dependsOn":["^build"],"inputs":["src.txt","^generated.txt"]}"#;
    write_config(root, r#""src.txt""#, &(uncached("core") + lib));
}

/// Every run of `core` selects `lib`, which depends on it, and cancels the
/// cycle that was going to run `lib` and with it `app`, all that's requested.
#[tokio::test]
async fn task_that_generates_its_dependents_input_does_not_run_forever() {
    let writer = write_workspace_with_generated_input;
    let args = WatchArgs {
        package: Some("app"),
        ..WatchArgs::default()
    };
    assert_rewritten_input_settles(args, writer, "packages/core/generated.txt", "lib").await;
}

/// The first cycle runs everything, so it leaves more than consumers behind.
#[tokio::test]
async fn save_during_the_first_cycle_does_not_drop_the_consumers() {
    let harness = E2eHarness::start_with_workspace(write_workspace_held_in_first_cycle).await;
    wait_for_runs(&harness, &["core"], 1).await;
    let before = harness.cancellation_count();
    harness.send_outside_change().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "core");
    wait_for_runs(&harness, &CONSUMERS, 1).await;
    harness.shutdown().await;
}

/// `top` depends on `app`, and so runs last.
fn write_workspace_with_top(root: &Path) {
    write_workspace(root);
    write_package(root, "packages/top", r#","dependencies":{"app":"^1.0.0"}"#);
}

/// `roof` depends on `top` in turn.
fn write_workspace_with_roof(root: &Path) {
    write_workspace_with_top(root);
    write_package(root, "packages/roof", r#","dependencies":{"top":"^1.0.0"}"#);
}

/// The rescan takes over the packages of the rerun it cancels, then is itself
/// cancelled before it gets to `top`.
#[tokio::test]
async fn save_during_a_rescan_does_not_drop_the_consumers() {
    let harness = start(write_workspace_with_top).await;
    hold(&harness.workspace_root, "app");
    hold_rerun(&harness).await;
    let before = harness.cancellation_count();
    harness.send_rescan().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    wait_for_runs(&harness, &["app"], 2).await;
    let before = harness.cancellation_count();
    harness.send_outside_change().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "app");
    wait_for_runs(&harness, &["top"], 2).await;
    harness.shutdown().await;
}

fn write_workspace_with_other_held(root: &Path) {
    write_workspace(root);
    hold(root, "other");
}

/// `other` finishes, but with the source it started from. Its first run doesn't
/// say which inputs to watch if they changed meanwhile.
#[tokio::test]
async fn source_edit_during_a_packages_first_run_reruns_it() {
    let harness = E2eHarness::start_with_workspace(write_workspace_with_other_held).await;
    wait_for_runs(&harness, &["other"], 1).await;
    let before = harness.cancellation_count();
    edit_source(&harness, "other").await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "other");
    wait_for_runs(&harness, &["other"], 2).await;
    harness.shutdown().await;
}

/// The watcher waits a moment before it reports the edit, and by then the cycle
/// may be over. Only `app` is requested, and it did finish.
#[tokio::test]
async fn source_edit_reported_after_the_first_cycle_reruns_a_dependency() {
    let args = WatchArgs {
        package: Some("app"),
        ..WatchArgs::default()
    };
    let harness = E2eHarness::start_with_args(write_workspace_held_in_first_cycle, args).await;
    wait_for_runs(&harness, &["core"], 1).await;
    let source = harness.workspace_root.join("packages/core/src.txt");
    fs::write(&source, "2\n").expect("edit source");
    release(&harness, "core");
    harness.wait_for_completed_cycles(1).await;
    harness.send_batch(HashSet::from([source]), false).await;
    wait_for_runs(&harness, &["core"], 2).await;
    harness.shutdown().await;
}

/// Interrupts the rerun of `core`'s consumers before `app` and before `top`, and
/// stops while `top` runs.
async fn interrupt_twice(harness: &E2eHarness) {
    hold(&harness.workspace_root, "app");
    hold(&harness.workspace_root, "top");
    hold_rerun(harness).await;
    for (package, next) in [("lib", "app"), ("app", "top")] {
        let before = harness.cancellation_count();
        harness.send_outside_change().await;
        harness.wait_for_cancellation_after(before).await;
        release(harness, package);
        wait_for_runs(harness, &[next], 2).await;
    }
}

/// After two interruptions a third change has to wait, but isn't lost.
#[tokio::test]
async fn change_waits_for_a_rerun_that_was_interrupted_twice() {
    let harness = start(write_workspace_with_top).await;
    interrupt_twice(&harness).await;
    let before = harness.cancellation_count();
    edit_source(&harness, "other").await;
    assert_stays_at(&harness, &["other"], 1).await;
    assert_eq!(harness.cancellation_count(), before);
    release(&harness, "top");
    wait_for_runs(&harness, &["other"], 2).await;
    assert_stays_at(&harness, &["app", "top"], 2).await;
    harness.shutdown().await;
}

/// Changes wait for this run, but a broken watcher is reported without starting
/// the tasks that are left.
#[tokio::test]
async fn watcher_failure_stops_a_run_that_changes_have_to_wait_for() {
    let harness = start(write_workspace_with_roof).await;
    interrupt_twice(&harness).await;
    let before = harness.cancellation_count();
    harness.send_watcher_failure().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "top");
    assert_stays_at(&harness, &["roof"], 1).await;
    let ended = harness.wait_for_error().await;
    assert!(ended.contains("filesystem watcher stopped"), "{ended}");
}

#[tokio::test]
async fn shutdown_stops_a_run_that_changes_have_to_wait_for() {
    let mut harness = start(write_workspace_with_roof).await;
    interrupt_twice(&harness).await;
    harness.request_shutdown();
    tokio::time::sleep(QUIET).await;
    release(&harness, "top");
    assert_stays_at(&harness, &["roof"], 1).await;
    harness.shutdown().await;
}
