use std::process::Command;

use luchta_test_support::stdin_open::{
    assert_fails_with_stdin_open, resolve_frame, MISSING_DELEGATE,
};

#[test]
fn delegate_spawn_failure_exits_while_stdin_is_open() {
    let mut command = Command::new(env!("CARGO_BIN_EXE_luchta-command-filter"));
    command.args(["true", "--", MISSING_DELEGATE]);
    assert_fails_with_stdin_open(
        &mut command,
        &resolve_frame(),
        &["delegate failed before resolve decision", MISSING_DELEGATE],
    );
}
