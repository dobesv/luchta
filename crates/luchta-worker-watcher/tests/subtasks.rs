use tempfile::TempDir;

#[test]
fn run_subtask_grants_pass_through_to_delegate() {
    let tempdir = TempDir::new().expect("tempdir");
    let glob = tempdir.path().join("*.watched").display().to_string();

    luchta_test_support::subtasks::assert_middleware_forwards_subtasks(
        env!("CARGO_BIN_EXE_luchta-worker-watcher"),
        &["--watch", &glob],
    );
}
