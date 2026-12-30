use std::process::Command;

use luchta_test_support::stdin_open::{assert_fails_with_stdin_open, run_frame, MISSING_DELEGATE};

#[test]
fn delegate_spawn_failure_exits_while_stdin_is_open() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_luchta-lazy-worker"));
    command.args(["--", MISSING_DELEGATE]);
    assert_fails_with_stdin_open(
        &mut command,
        &run_frame(),
        &["delegate failed", MISSING_DELEGATE],
    );
}
