// Uses a symlinked `sh` as a delegate that can remove itself.
#![cfg(unix)]

use std::process::Command;

use luchta_test_support::stdin_open::{assert_fails_with_stdin_open, run_frame};
use tempfile::TempDir;

/// The watcher starts its delegate before it reads stdin, so a delegate that is
/// missing from the start fails with no read pending. To fail while stdin is
/// being read, the delegate takes one request, removes itself and exits, so the
/// restart can't spawn it.
#[test]
fn delegate_respawn_failure_exits_while_stdin_is_open() {
    let temp = TempDir::new().expect("tempdir");
    let delegate = temp.path().join("sh");
    // A symlink rather than a fresh script: nothing to make executable, and no
    // "text file busy" race.
    std::os::unix::fs::symlink("/bin/sh", &delegate).expect("link delegate");

    let mut command = Command::new(env!("CARGO_BIN_EXE_luchta-worker-watcher"));
    command
        .current_dir(temp.path())
        .args(["--watch", "*.watched", "--"])
        .arg(&delegate)
        .args(["-c", r#"read -r line; rm "$0""#])
        .arg(&delegate);

    assert_fails_with_stdin_open(&mut command, &run_frame(), &["router failed"]);
}
