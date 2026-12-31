//! After a failure, later cycles run what an edit selects and nothing else.

use std::path::Path;

use super::driver_e2e_logged_workspace::*;
use super::driver_e2e_support::{E2eHarness, WatchArgs};

/// `both` depends on `lib` and on `other`, which don't depend on each other.
/// The task of the package `broken` fails.
fn write_workspace_with_broken(root: &Path, broken: &str) {
    write_workspace(root);
    let fields = r#","dependencies":{"lib":"^1.0.0","other":"^1.0.0"}"#;
    write_package(root, "packages/both", fields);
    set_task(root, broken, "exit 1");
}

/// Saves a file that no task reads.
async fn assert_unrelated_saves_run_nothing(harness: &E2eHarness) {
    for _ in 0..2 {
        harness.send_outside_change().await;
        assert_no_cycle_starts(harness).await;
    }
}

/// `lib` has a worker process of its own, so that `other` can run while it's
/// held.
fn write_workspace_with_broken_lib_held(root: &Path) {
    write_workspace_with_broken(root, "lib");
    let lib = r#","lib#build":{"worker":"other-fake","cache":{},"dependsOn":["^build"],"inputs":["src.txt"]}"#;
    write_config(root, r#""src.txt""#, lib);
    hold(root, "lib");
}

/// Lets `lib` fail once `other` is done, or fail-fast could skip that.
async fn fail_lib_after_other(harness: &E2eHarness, run: usize) {
    wait_for_runs(harness, &["other", "lib"], run).await;
    harness
        .wait_for_input_watch_registration("other", "src.txt")
        .await;
    release(harness, "lib");
    harness.wait_for_completed_cycles(run as u64).await;
}

async fn assert_edit_beside_the_broken_package_is_built(continue_on_failure: bool) {
    for task in ["build", "build*"] {
        let args = WatchArgs {
            task,
            package: Some("both"),
            continue_on_failure,
            ..WatchArgs::default()
        };
        let harness = E2eHarness::start_with_args(write_workspace_with_broken_lib_held, args).await;
        fail_lib_after_other(&harness, 1).await;
        assert_unrelated_saves_run_nothing(&harness).await;

        hold(&harness.workspace_root, "lib");
        edit_source(&harness, "other").await;
        fail_lib_after_other(&harness, 2).await;
        assert_unrelated_saves_run_nothing(&harness).await;
        assert_stays_at(&harness, &["both"], 0).await;

        set_task(&harness.workspace_root, "lib", "");
        edit_source(&harness, "lib").await;
        wait_for_runs(&harness, &["both"], 1).await;
        assert_stays_at(&harness, &["other"], 2).await;
        harness.shutdown().await;
    }
}

#[tokio::test]
async fn edit_beside_a_failed_dependency_is_built_with_fail_fast() {
    assert_edit_beside_the_broken_package_is_built(false).await;
}

#[tokio::test]
async fn edit_beside_a_failed_dependency_is_built_with_continue() {
    assert_edit_beside_the_broken_package_is_built(true).await;
}

#[tokio::test]
async fn unrelated_save_after_a_failed_deep_dependency_runs_nothing() {
    let args = WatchArgs {
        package: Some("app"),
        continue_on_failure: true,
        ..WatchArgs::default()
    };
    let writer = |root: &Path| write_workspace_with_broken(root, "core");
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    assert_unrelated_saves_run_nothing(&harness).await;
    assert_stays_at(&harness, &["core"], 1).await;
    assert_stays_at(&harness, &["lib", "app"], 0).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn unrelated_save_after_a_failure_below_a_root_task_runs_nothing() {
    let args = WatchArgs {
        task: "all",
        top_level: true,
        continue_on_failure: true,
        ..WatchArgs::default()
    };
    let writer = |root: &Path| {
        write_workspace_with_root_task(root);
        set_task(root, "lib", "exit 1");
    };
    let harness = started(E2eHarness::start_with_args(writer, args).await).await;
    assert_unrelated_saves_run_nothing(&harness).await;
    assert_stays_at(&harness, &["lib"], 1).await;
    assert_stays_at(&harness, &["app"], 0).await;
    harness.shutdown().await;
}

/// The change that cancels a cycle in which a task also failed picks nothing up.
#[tokio::test]
async fn cancelled_cycle_with_a_failure_leaves_nothing_behind() {
    let harness = start(write_workspace).await;
    set_task(&harness.workspace_root, "lib", "exit 1");
    hold(&harness.workspace_root, "lib");
    edit_source(&harness, "lib").await;
    wait_for_runs(&harness, &["lib"], 2).await;
    let before = harness.cancellation_count();
    harness.send_outside_change().await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    harness.wait_for_completed_cycles(2).await;
    assert_unrelated_saves_run_nothing(&harness).await;
    assert_stays_at(&harness, &["lib"], 2).await;
    assert_stays_at(&harness, &["app"], 1).await;
    harness.shutdown().await;
}
