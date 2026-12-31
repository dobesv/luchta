//! Building another package's binary from a test.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, Output};

/// Build the binary `name` of the workspace package `name` and return its path.
///
/// Tests use this for another package's binary, which has no
/// `CARGO_BIN_EXE_<name>` variable. Callers that need the path more than once
/// should cache it, as each call runs `cargo build`.
///
/// Panics with Cargo's stderr if the build fails.
// qual:test_helper
// qual:allow(complexity, error_handling) reason: "a test helper fails its test by panicking"
#[track_caller]
pub fn cargo_build_bin(name: &str) -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    build_bin_with(&cargo, name).unwrap_or_else(|error| panic!("build {name}: {error}"))
}

fn build_bin_with(cargo: &OsStr, name: &str) -> Result<PathBuf, String> {
    // `output` drains stdout and stderr together. Reading one pipe to EOF before
    // the other deadlocks once Cargo fills the unread one.
    let output = Command::new(cargo)
        .args(["build", "--message-format=json-render-diagnostics"])
        .args(["--package", name, "--bin", name])
        .output()
        .map_err(|error| format!("run {}: {error}", cargo.to_string_lossy()))?;
    check_status(&output)?;
    bin_executable(&output.stdout, name).ok_or_else(|| {
        format!(
            "cargo reported no executable for {name}\n{}",
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn check_status(output: &Output) -> Result<(), String> {
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "cargo failed with {}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    ))
}

/// The `executable` of the `compiler-artifact` message for the binary `name`.
fn bin_executable(stdout: &[u8], name: &str) -> Option<PathBuf> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| message["reason"] == "compiler-artifact")
        .filter(|message| message["target"]["name"] == name)
        .filter(|message| message["target"]["kind"] == serde_json::json!(["bin"]))
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Run `build_bin_with` against a shell script standing in for Cargo. The
    /// time limit turns a pipe deadlock into a failure instead of a hang.
    fn build_with_fake_cargo(script: &str) -> Result<PathBuf, String> {
        let dir = tempfile::tempdir().expect("create temp dir");
        let cargo = dir.path().join("cargo");
        std::fs::write(&cargo, format!("#!/bin/sh\n{script}\n")).expect("write fake cargo");
        std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake cargo");
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || sender.send(build_bin_with(cargo.as_os_str(), "demo")));
        receiver
            .recv_timeout(Duration::from_secs(60))
            .expect("build_bin_with did not return; is a pipe left undrained?")
    }

    #[test]
    fn drains_both_pipes_and_finds_the_binary() {
        // 1 MiB is far beyond the usual 64 KiB pipe buffer, so reading either
        // pipe to EOF before the other would block the script. The first three
        // artifacts each differ from the wanted one in a single field.
        let path = build_with_fake_cargo(
            r#"head -c 1048576 /dev/zero >&2
head -c 1048576 /dev/zero
echo
cat <<'JSON'
{"reason":"other","target":{"name":"demo","kind":["bin"]},"executable":"/wrong/reason"}
{"reason":"compiler-artifact","target":{"name":"other","kind":["bin"]},"executable":"/wrong/name"}
{"reason":"compiler-artifact","target":{"name":"demo","kind":["test"]},"executable":"/wrong/kind"}
{"reason":"compiler-artifact","target":{"name":"demo","kind":["bin"]},"executable":"/built/demo"}
JSON
head -c 1048576 /dev/zero >&2"#,
        );

        assert_eq!(path, Ok(PathBuf::from("/built/demo")));
    }

    #[test]
    fn a_failing_cargo_reports_its_stderr() {
        let error = build_with_fake_cargo("echo 'error: no such package' >&2; exit 101")
            .expect_err("a failing cargo is an error");

        assert!(error.contains("cargo failed with"), "{error}");
        assert!(error.contains("error: no such package"), "{error}");
    }
}
