//! Edits to a workspace dependency's manifest that change its consumers' cache
//! keys.

use std::fs;
use std::path::Path;

use super::driver_e2e_logged_workspace::*;
use super::driver_e2e_support::E2eHarness;

async fn exports_edit_reruns_only_consumers(writer: fn(&Path)) {
    let harness = start(writer).await;
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    assert_stays_at(&harness, &["core", "other"], 1).await;
    assert_stays_at(&harness, &CONSUMERS, 2).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_reruns_direct_transitive_optional_and_peer_consumers() {
    exports_edit_reruns_only_consumers(write_workspace_with_lockfile).await;
}

#[tokio::test]
async fn exports_edit_reruns_consumers_without_a_lockfile() {
    exports_edit_reruns_only_consumers(write_workspace).await;
}

#[tokio::test]
async fn version_edit_reruns_nothing() {
    let harness = start(write_workspace).await;
    let generation = harness.rebuild_generation();
    let contents = core_manifest("./1.js").replace("1.0.0", "1.0.1");
    harness.edit_manifest_in_place(CORE, &contents).await;
    harness.wait_for_rebuild_after(generation).await;
    assert_stays_at(&harness, &["core", "other"], 1).await;
    assert_stays_at(&harness, &CONSUMERS, 1).await;

    // The edit was compared, and doesn't hide the next one.
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn version_edit_reruns_tasks_that_have_the_manifest_as_an_input() {
    let harness = start(write_workspace_with_manifest_inputs).await;
    let contents = core_manifest("./1.js").replace("1.0.0", "1.0.1");
    harness.edit_manifest_in_place(CORE, &contents).await;
    wait_for_runs(&harness, &["core", "other"], 2).await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    harness.shutdown().await;
}

/// The baseline is taken before the first cycle, so the edit still differs
/// from it.
#[tokio::test]
async fn exports_edit_during_the_first_cycle_reruns_consumers() {
    let harness = E2eHarness::start_with_workspace(write_workspace_held_in_first_cycle).await;
    wait_for_runs(&harness, &["core"], 1).await;
    let before = harness.cancellation_count();
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "core");
    wait_for_runs(&harness, &CONSUMERS, 1).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_during_a_rerun_reruns_consumers_again() {
    let harness = start(write_workspace).await;
    hold(&harness.workspace_root, "lib");
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &["lib"], 2).await;
    let before = harness.cancellation_count();
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./3.js"))
        .await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    wait_for_runs(&harness, &["lib"], 3).await;
    wait_for_runs(&harness, &["app"], 2).await;
    harness.shutdown().await;
}

/// The second edit doesn't concern `app`, but it cancels the cycle that was
/// going to run it, and the first edit isn't found again.
#[tokio::test]
async fn edit_that_cancels_a_rerun_does_not_drop_the_consumers() {
    let harness = start(write_workspace).await;
    hold(&harness.workspace_root, "lib");
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &["lib"], 2).await;
    let before = harness.cancellation_count();
    edit_source(&harness, "other").await;
    harness.wait_for_cancellation_after(before).await;
    release(&harness, "lib");
    wait_for_runs(&harness, &["other", "app"], 2).await;
    harness.shutdown().await;
}

/// The watcher may only report the directory, so nothing names the new
/// manifest.
#[tokio::test]
async fn exports_edit_in_a_package_found_through_its_directory_reruns_consumers() {
    let harness = start(write_workspace_with_lockfile).await;
    let root = &harness.workspace_root;
    let generation = harness.rebuild_generation();
    write_package(
        root,
        "packages/found",
        r#","dependencies":{"core":"^1.0.0"}"#,
    );
    let directory = root.join("packages/found");
    harness.send_structural_change_for_path(directory).await;
    harness.wait_for_rebuild_after(generation).await;
    // Once this has run, the new package has been recorded.
    edit_source(&harness, "other").await;
    wait_for_runs(&harness, &["other"], 2).await;
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    wait_for_runs(&harness, &["found"], 1).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_reruns_consumers_after_a_requeue() {
    let harness = start(write_workspace).await;
    let parked = harness.park_next_cycle().await;
    harness
        .edit_manifest_in_place(CORE, &core_manifest("./2.js"))
        .await;
    harness.requeue_parked_cycle(parked).await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn valid_edit_after_a_malformed_manifest_reruns_consumers() {
    let harness = start_live(write_workspace).await;
    let path = harness.workspace_root.join(CORE);
    fs::write(&path, "{\"name\":").expect("break manifest");
    assert_stays_at(&harness, &CONSUMERS, 1).await;
    fs::write(&path, core_manifest("./2.js")).expect("fix manifest");
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    assert_stays_at(&harness, &["other"], 1).await;
    harness.shutdown().await;
}

/// While its manifest is gone, `core` isn't in the workspace at all.
#[tokio::test]
async fn valid_edit_after_a_missing_manifest_reruns_consumers() {
    let harness = start_live(write_workspace).await;
    let path = harness.workspace_root.join(CORE);
    fs::remove_file(&path).expect("remove manifest");
    let has_core = || {
        harness
            .session_package_names()
            .contains(&"core".to_string())
    };
    let message = || "core should have left the workspace".to_string();
    harness.wait_until(WAIT, message, || !has_core()).await;
    wait_for_runs(&harness, &CONSUMERS, 2).await;

    fs::write(&path, core_manifest("./2.js")).expect("restore manifest");
    let message = || "core should have come back".to_string();
    harness.wait_until(WAIT, message, has_core).await;
    wait_for_runs(&harness, &CONSUMERS, 3).await;
    assert_stays_at(&harness, &["other"], 1).await;

    // `core` lost its watched inputs with the manifest.
    let core_runs = runs(&harness, "core");
    fs::write(harness.workspace_root.join("packages/core/src.txt"), "2\n").expect("edit source");
    wait_for_runs(&harness, &["core"], core_runs + 1).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_saved_by_rename_reruns_consumers() {
    let harness = start_live(write_workspace).await;
    let path = harness.workspace_root.join(CORE);
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, core_manifest("./2.js")).expect("write new manifest");
    fs::rename(&temporary, &path).expect("replace manifest");
    wait_for_runs(&harness, &CONSUMERS, 2).await;
    assert_stays_at(&harness, &["core", "other"], 1).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_in_a_symlinked_manifest_reruns_consumers() {
    let harness = start_live(write_workspace_with_symlinked_manifest).await;
    assert_eq!(runs(&harness, "linked"), 1);
    assert_eq!(runs(&harness, "uses-linked"), 1);
    let path = harness.workspace_root.join("elsewhere/linked/package.json");
    let contents = manifest("linked", r#","exports":"./2.js""#);
    fs::write(path, contents).expect("edit manifest");
    wait_for_runs(&harness, &["uses-linked"], 2).await;
    assert_stays_at(&harness, &["linked", "other", "lib"], 1).await;
    harness.shutdown().await;
}

fn write_workspace_with_symlinked_input(root: &Path) {
    write_workspace_with_symlinked_manifest(root);
    let reader = r#","other#build":{"worker":"fake","cache":{},"inputs":["linked#package.json"]}"#;
    write_config(root, r#""src.txt""#, reader);
}

/// The link's path is what the task reads, and the target's is what changes.
#[tokio::test]
async fn edit_of_a_symlinked_manifest_reruns_a_task_that_reads_it() {
    let harness = start_live(write_workspace_with_symlinked_input).await;
    let path = harness.workspace_root.join("elsewhere/linked/package.json");
    let contents = manifest("linked", "").replace("1.0.0", "1.0.1");
    fs::write(path, contents).expect("edit manifest");
    wait_for_runs(&harness, &["other"], 2).await;
    assert_stays_at(&harness, &["linked", "uses-linked"], 1).await;
    harness.shutdown().await;
}

#[tokio::test]
async fn exports_edit_in_a_package_found_by_a_rescan_reruns_consumers() {
    let harness = start(write_workspace).await;
    let root = &harness.workspace_root;
    write_package(root, "packages/found", r#","exports":"./1.js""#);
    write_package(
        root,
        "packages/uses-found",
        r#","dependencies":{"found":"^1.0.0"}"#,
    );
    harness.send_rescan().await;
    wait_for_runs(&harness, &["uses-found"], 1).await;
    harness.wait_for_completed_cycles(2).await;
    harness
        .edit_manifest_in_place(
            "packages/found/package.json",
            &manifest("found", r#","exports":"./2.js""#),
        )
        .await;
    wait_for_runs(&harness, &["uses-found"], 2).await;
    harness.shutdown().await;
}

fn write_workspace_with_root_input(root: &Path) {
    write_workspace(root);
    fs::write(root.join("tsconfig.json"), "{}\n").expect("write tsconfig.json");
    write_config(root, r##""src.txt","#tsconfig.json""##, "");
}

#[tokio::test]
async fn restoring_a_deleted_root_input_reruns_its_tasks() {
    let harness = start_live(write_workspace_with_root_input).await;
    let path = harness.workspace_root.join("tsconfig.json");
    fs::remove_file(&path).expect("delete tsconfig.json");
    wait_for_runs(&harness, &["other"], 2).await;
    harness.wait_for_completed_cycles(2).await;
    fs::write(&path, "{\"strict\":true}\n").expect("restore tsconfig.json");
    wait_for_runs(&harness, &["other"], 3).await;
    harness.shutdown().await;
}
