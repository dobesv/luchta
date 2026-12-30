//! `cargo xtask pack-workers`: builds `packages/workers` and packs its release
//! tarball with the workspace version stamped into `package.json`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use clap::Args;

use crate::{repo_root, resolve_out_dir, run_command};

/// The workspace version: xtask inherits it through `version.workspace`.
const VERSION: &str = env!("CARGO_PKG_VERSION");

const NPM: &str = if cfg!(windows) { "npm.cmd" } else { "npm" };

#[derive(Debug, Args)]
pub(crate) struct PackWorkersArgs {
    /// Directory for the tarball. Defaults to target/workers.
    #[arg(long)]
    out_dir: Option<PathBuf>,

    /// Fail before building unless this is the workspace version. A leading `v`
    /// is ignored, so a release tag's version can be passed as is.
    #[arg(long, value_name = "VERSION")]
    expect_version: Option<String>,
}

// qual:allow(test_quality, untested) reason: "runs npm, which Rust tests must not need; the tarball smoke script covers it"
pub(crate) fn pack_workers(args: PackWorkersArgs) -> ExitCode {
    match try_pack_workers(args) {
        Ok(tarball) => {
            println!("{}", tarball.display());
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

// qual:allow(test_quality, untested) reason: "runs npm, which Rust tests must not need; the tarball smoke script covers it"
fn try_pack_workers(args: PackWorkersArgs) -> Result<PathBuf, String> {
    check_expected_version(args.expect_version.as_deref(), VERSION)?;
    let repo_root = repo_root()?;
    let package_dir = repo_root.join("packages/workers");
    let out_dir = create_out_dir(&repo_root, args.out_dir)?;
    let staging = tempfile::tempdir()
        .map_err(|error| format!("failed to create staging directory: {error}"))?;

    build_package(&package_dir)?;
    stage_package(&repo_root, &package_dir, staging.path())?;
    pack_staged(staging.path(), &out_dir)
}

fn check_expected_version(expected: Option<&str>, actual: &str) -> Result<(), String> {
    expected
        .filter(|expected| expected.strip_prefix('v').unwrap_or(expected) != actual)
        .map_or(Ok(()), |expected| Err(version_mismatch(expected, actual)))
}

/// The second line is what GitHub Actions turns into an annotation.
fn version_mismatch(expected: &str, actual: &str) -> String {
    let message =
        format!("expected version {expected} does not match the Cargo workspace version {actual}");
    format!("{message}\n::error::{message}")
}

/// Creates the output directory as an absolute path, because `npm pack` runs
/// from the staging directory.
fn create_out_dir(repo_root: &Path, out_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    let current_dir = std::env::current_dir()
        .map_err(|error| format!("failed to determine current directory: {error}"))?;
    let default_dir = repo_root.join("target/workers");
    let out_dir = resolve_out_dir(&current_dir, &out_dir.unwrap_or(default_dir));
    std::fs::create_dir_all(&out_dir)
        .map_err(|error| format!("failed to create {}: {error}", out_dir.display()))?;
    Ok(out_dir)
}

// qual:allow(test_quality, untested) reason: "runs npm, which Rust tests must not need; the tarball smoke script covers it"
fn build_package(package_dir: &Path) -> Result<(), String> {
    remove_stale_dist(&package_dir.join("dist"))?;
    run_npm(package_dir, &["ci".as_ref()])?;
    run_npm(package_dir, &["run".as_ref(), "build".as_ref()])
}

/// `tsc` never deletes output, so a removed source would otherwise still ship.
fn remove_stale_dist(dist: &Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dist) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("failed to remove {}: {error}", dist.display()))
        }
        _ => Ok(()),
    }
}

// qual:allow(test_quality, untested) reason: "runs npm, which Rust tests must not need; the tarball smoke script covers it"
fn run_npm(dir: &Path, args: &[&OsStr]) -> Result<(), String> {
    let status = run_command(
        Command::new(NPM).args(args).current_dir(dir),
        "failed to run npm",
    )?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("npm {args:?} in {} failed: {status}", dir.display()))
}

/// Copies what ships into `staging`, so the stamped version never touches the
/// working tree's `package.json`.
fn stage_package(repo_root: &Path, package_dir: &Path, staging: &Path) -> Result<(), String> {
    stage_manifest(
        &package_dir.join("package.json"),
        &staging.join("package.json"),
    )?;
    copy_tree(&package_dir.join("dist"), &staging.join("dist"))?;
    copy_file(&repo_root.join("LICENSE"), &staging.join("LICENSE"))
}

fn stage_manifest(source: &Path, destination: &Path) -> Result<(), String> {
    let manifest = std::fs::read_to_string(source)
        .map_err(|error| format!("failed to read {}: {error}", source.display()))?;
    let stamped = stamp_version(&manifest, VERSION)?;
    std::fs::write(destination, stamped)
        .map_err(|error| format!("failed to write {}: {error}", destination.display()))
}

fn copy_tree(source: &Path, destination: &Path) -> Result<(), String> {
    let read_error = |error| format!("failed to read {}: {error}", source.display());
    std::fs::create_dir_all(destination)
        .map_err(|error| format!("failed to create {}: {error}", destination.display()))?;
    std::fs::read_dir(source)
        .map_err(read_error)?
        .try_for_each(|entry| {
            let path = entry.map_err(read_error)?.path();
            copy_entry(
                &path,
                &destination.join(path.file_name().unwrap_or_default()),
            )
        })
}

fn copy_entry(source: &Path, destination: &Path) -> Result<(), String> {
    if source.is_dir() {
        copy_tree(source, destination)
    } else {
        copy_file(source, destination)
    }
}

fn copy_file(source: &Path, destination: &Path) -> Result<(), String> {
    std::fs::copy(source, destination)
        .map(drop)
        .map_err(|error| format!("failed to copy {}: {error}", source.display()))
}

// qual:allow(test_quality, untested) reason: "runs npm, which Rust tests must not need; the tarball smoke script covers it"
fn pack_staged(staging: &Path, out_dir: &Path) -> Result<PathBuf, String> {
    run_npm(
        staging,
        &[
            "pack".as_ref(),
            "--pack-destination".as_ref(),
            out_dir.as_os_str(),
        ],
    )?;
    // npm names the archive after the scope and name of the package.
    let packed = out_dir.join(format!("dobesv-luchta-workers-{VERSION}.tgz"));
    let tarball = out_dir.join(tarball_file_name(VERSION));
    std::fs::rename(&packed, &tarball)
        .map_err(|error| format!("failed to rename {}: {error}", packed.display()))?;
    Ok(tarball)
}

pub(crate) fn tarball_file_name(version: &str) -> String {
    format!("luchta-workers-v{version}.tgz")
}

/// Edits the version in place rather than re-serializing, which would sort the
/// keys and so reorder the conditions in `exports`.
pub(crate) fn stamp_version(package_json: &str, version: &str) -> Result<String, String> {
    let stamped = replace_first_version(package_json, version)
        .ok_or_else(|| "package.json has no \"version\" string".to_string())?;
    let manifest: serde_json::Value = serde_json::from_str(&stamped)
        .map_err(|error| format!("failed to parse package.json: {error}"))?;
    (manifest["version"] == version)
        .then_some(stamped)
        .ok_or_else(|| "the first \"version\" in package.json is not the top-level one".to_string())
}

fn replace_first_version(package_json: &str, version: &str) -> Option<String> {
    let (head, tail) = package_json.split_once(r#""version""#)?;
    let (separator, value) = tail.split_once('"')?;
    let (_, rest) = value.split_once('"')?;
    Some(format!(r#"{head}"version"{separator}"{version}"{rest}"#))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        std::fs::write(path, contents).expect("write");
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).expect("read")
    }

    #[test]
    fn staging_copies_what_ships_and_stamps_only_the_copy() {
        let repo = tempfile::tempdir().expect("repo");
        let staging = tempfile::tempdir().expect("staging");
        let package_dir = repo.path().join("packages/workers");
        write(&repo.path().join("LICENSE"), "licence");
        write(&package_dir.join("package.json"), r#"{"version":"0.0.0"}"#);
        write(&package_dir.join("dist/index.js"), "index");
        write(&package_dir.join("dist/sarif/index.js"), "sarif");
        write(&package_dir.join("src/index.ts"), "source");

        stage_package(repo.path(), &package_dir, staging.path()).expect("stage");

        let staged = staging.path();
        assert_eq!(read(&staged.join("LICENSE")), "licence");
        assert_eq!(read(&staged.join("dist/index.js")), "index");
        assert_eq!(read(&staged.join("dist/sarif/index.js")), "sarif");
        assert!(!staged.join("src").exists());
        let stamped = format!(r#"{{"version":"{VERSION}"}}"#);
        assert_eq!(read(&staged.join("package.json")), stamped);
        let original = read(&package_dir.join("package.json"));
        assert_eq!(original, r#"{"version":"0.0.0"}"#);
    }

    #[test]
    fn removing_stale_dist_accepts_a_missing_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let dist = dir.path().join("dist");
        write(&dist.join("old.js"), "old");

        remove_stale_dist(&dist).expect("remove");
        assert!(!dist.exists());
        remove_stale_dist(&dist).expect("remove again");
    }

    #[test]
    fn out_dir_is_created_and_defaults_under_target() {
        let repo = tempfile::tempdir().expect("repo");

        let default_dir = create_out_dir(repo.path(), None).expect("default");
        let chosen = create_out_dir(repo.path(), Some(repo.path().join("out"))).expect("chosen");

        assert_eq!(default_dir, repo.path().join("target/workers"));
        assert_eq!(chosen, repo.path().join("out"));
        assert!(default_dir.is_dir() && chosen.is_dir());
    }

    #[test]
    fn expected_version_matches_with_or_without_the_v_prefix() {
        assert_eq!(check_expected_version(None, "0.3.15"), Ok(()));
        assert_eq!(check_expected_version(Some("0.3.15"), "0.3.15"), Ok(()));
        assert_eq!(check_expected_version(Some("v0.3.15"), "0.3.15"), Ok(()));
    }

    #[test]
    fn expected_version_includes_the_prerelease() {
        let actual = "0.4.0-rc.1";

        assert_eq!(check_expected_version(Some("v0.4.0-rc.1"), actual), Ok(()));
        assert!(check_expected_version(Some("v0.4.0"), actual).is_err());
        assert!(check_expected_version(Some("v0.4.0-rc.1"), "0.4.0").is_err());
    }

    #[test]
    fn expected_version_mismatch_names_both_versions_and_annotates() {
        let error = check_expected_version(Some("v0.3.16"), "0.3.15").expect_err("mismatch");

        let message = "expected version v0.3.16 does not match the Cargo workspace version 0.3.15";
        assert_eq!(error, format!("{message}\n::error::{message}"));
    }

    #[test]
    fn tarball_is_named_after_the_version() {
        assert_eq!(tarball_file_name("0.3.15"), "luchta-workers-v0.3.15.tgz");
    }

    #[test]
    fn stamping_replaces_only_the_version() {
        let original = r#"{"name":"@dobesv/luchta-workers","version":"0.0.0","type":"module"}"#;

        let stamped = stamp_version(original, "0.3.15").expect("stamp");

        let stamped: serde_json::Value = serde_json::from_str(&stamped).expect("json");
        assert_eq!(stamped["version"], "0.3.15");
        assert_eq!(stamped["name"], "@dobesv/luchta-workers");
        assert_eq!(stamped["type"], "module");
    }

    /// Condition order in `exports` is significant, so nothing may move.
    #[test]
    fn stamping_keeps_key_order() {
        let original = r#"{"version": "0.0.0", "exports": {"types": "a", "default": "b"}}"#;

        let stamped = stamp_version(original, "0.3.15").expect("stamp");

        assert_eq!(stamped, original.replace("0.0.0", "0.3.15"));
    }

    #[test]
    fn stamping_requires_a_top_level_version() {
        assert!(stamp_version(r#"{"name":"a"}"#, "0.3.15").is_err());
        assert!(stamp_version(r#"{"a":{"version":"1"},"version":"0"}"#, "0.3.15").is_err());
    }

    #[test]
    fn stamping_rejects_invalid_json() {
        assert!(stamp_version("not json", "0.3.15").is_err());
    }
}
