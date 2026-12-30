//! Which workspaces a set of selected dependencies reaches. The submodules
//! cover how one dependency binds, what a digest depends on, and what happens
//! when files change.

mod bindings;
mod digests;
mod freshness;
mod lookups;
mod portals;

use std::{collections::BTreeSet, fs};

use luchta_workspace::{FileSystemManifests, PackageGraph, WorkspaceDiscovery, YarnWorkspace};
use miette::Result;
use tempfile::TempDir;

use super::{Pairs, WorkspaceIdentities};
use crate::{
    cache_ctx::SelectedDependencyRoot,
    graph_check::CheckedManifests,
    lockfile_state::{parse_lockfile_content, LockfileState},
};

/// Names the Yarn version, which decides how `resolutions` apply and is
/// otherwise taken from the lockfile.
const ROOT: &str = r#"{"name":"root","workspaces":["packages/*"],"packageManager":"yarn@4.18.1"}"#;

/// A selected dependency as `(declaring directory, name, range)`.
type Root<'a> = (&'a str, &'a str, &'a str);

/// A workspace on disk.
struct Project {
    dir: TempDir,
    lockfile: LockfileState,
}

impl Project {
    /// `manifests` are `(directory, package.json)`, with `.` for the root.
    /// An empty `lockfile` means that the project has none.
    fn new(manifests: &[(&str, &str)], lockfile: &str) -> Self {
        let mut project = Self {
            dir: TempDir::new().unwrap(),
            lockfile: LockfileState::Absent,
        };
        for (dir, manifest) in manifests {
            project.write_manifest(dir, manifest);
        }
        project.write_lockfile(lockfile);
        project
    }

    fn write_manifest(&self, dir: &str, manifest: &str) {
        let dir = self.dir.path().join(dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), manifest).unwrap();
    }

    fn write_lockfile(&mut self, lockfile: &str) {
        if !lockfile.is_empty() {
            fs::write(self.dir.path().join("yarn.lock"), lockfile).unwrap();
        }
        self.lockfile = parse_lockfile_content(lockfile);
    }

    fn graph(&self) -> PackageGraph {
        let packages = YarnWorkspace::new(self.dir.path()).discover().unwrap();
        PackageGraph::build_for_workspace(packages, self.dir.path()).unwrap()
    }

    fn roots(&self, roots: &[Root]) -> BTreeSet<SelectedDependencyRoot> {
        roots
            .iter()
            .map(|(origin, name, version)| SelectedDependencyRoot {
                name: (*name).to_owned(),
                version: (*version).to_owned(),
                origin_package_path: self.dir.path().join(origin),
            })
            .collect()
    }

    /// Collects with a graph and a memo that may be older than the files.
    fn pairs_with(
        &self,
        identities: &WorkspaceIdentities,
        graph: &PackageGraph,
        roots: &[Root],
    ) -> Result<Pairs> {
        let manifests = CheckedManifests::new(graph, &self.lockfile, &FileSystemManifests)?;
        identities.pairs(&manifests, &self.roots(roots))
    }

    fn pairs(&self, roots: &[Root]) -> Pairs {
        self.pairs_with(&identities(), &self.graph(), roots)
            .unwrap()
    }
}

fn identities() -> WorkspaceIdentities {
    WorkspaceIdentities::new(Vec::new())
}

/// A Berry lockfile of these entries.
fn berry(entries: &[String]) -> String {
    format!(
        "__metadata:\n  version: 8\n  cacheKey: 10\n\n{}",
        entries.join("\n")
    )
}

/// The Berry entry `key`, which resolves to `resolution` and depends on
/// `dependencies`, given as `(name, range)`.
fn entry(key: &str, version: &str, resolution: &str, dependencies: &[(&str, &str)]) -> String {
    let mut entry = format!("\"{key}\":\n  version: {version}\n  resolution: \"{resolution}\"\n");
    if !dependencies.is_empty() {
        entry.push_str("  dependencies:\n");
    }
    for (name, range) in dependencies {
        entry.push_str(&format!("    {name}: \"{range}\"\n"));
    }
    entry
}

/// The entry of a registry package without dependencies.
fn npm(name: &str, range: &str, version: &str) -> String {
    let key = format!("{name}@npm:{range}");
    entry(&key, version, &format!("{name}@npm:{version}"), &[])
}

/// The packages that have a `workspace:` pair.
fn workspaces(pairs: &Pairs) -> Vec<&str> {
    pairs
        .iter()
        .filter_map(|(name, _)| name.strip_prefix("workspace:"))
        .collect()
}

fn digest<'a>(pairs: &'a Pairs, package: &str) -> &'a str {
    let key = format!("workspace:{package}");
    let found = pairs.iter().find(|(name, _)| *name == key);
    &found.unwrap_or_else(|| panic!("no {key} in {pairs:?}")).1
}

/// Everything but the digests.
fn without_digests(pairs: &Pairs) -> Vec<(&str, &str)> {
    pairs
        .iter()
        .filter(|(name, _)| !name.starts_with("workspace:"))
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

#[test]
fn follows_every_kind_of_dependency() {
    let project = Project::new(
        &[
            (".", ROOT),
            ("packages/app", r#"{"name":"app"}"#),
            (
                "packages/lib",
                r#"{"name":"lib","dependencies":{"prod":"workspace:*"},"devDependencies":{"dev":"workspace:*"},"optionalDependencies":{"optional":"workspace:*"},"peerDependencies":{"peer":"^1"}}"#,
            ),
            ("packages/prod", r#"{"name":"prod"}"#),
            (
                "packages/dev",
                r#"{"name":"dev","dependencies":{"deep":"workspace:*"}}"#,
            ),
            ("packages/optional", r#"{"name":"optional"}"#),
            ("packages/peer", r#"{"name":"peer","version":"1.0.0"}"#),
            ("packages/deep", r#"{"name":"deep"}"#),
            ("packages/unrelated", r#"{"name":"unrelated"}"#),
        ],
        "",
    );

    let pairs = project.pairs(&[("packages/app", "lib", "workspace:*")]);

    assert_eq!(
        without_digests(&pairs),
        [("workspace-root:packages/app:lib", "packages/lib")]
    );
    assert_eq!(
        workspaces(&pairs),
        ["deep", "dev", "lib", "optional", "peer", "prod"].map(|name| format!("packages/{name}"))
    );
    let digest = digest(&pairs, "packages/lib");
    assert_eq!(digest.len(), 64);
    assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
}

/// `a` and `b` depend on each other, and `a` also on itself.
fn cycle() -> Project {
    Project::new(
        &[
            (".", ROOT),
            (
                "packages/a",
                r#"{"name":"a","dependencies":{"a":"workspace:*","b":"workspace:*"}}"#,
            ),
            (
                "packages/b",
                r#"{"name":"b","dependencies":{"a":"workspace:*"}}"#,
            ),
            (
                "packages/c",
                r#"{"name":"c","dependencies":{"b":"workspace:*","a":"workspace:*"}}"#,
            ),
        ],
        "",
    )
}

#[test]
fn a_cycle_includes_the_package_it_starts_from() {
    let pairs = cycle().pairs(&[("packages/a", "b", "workspace:*")]);
    assert_eq!(workspaces(&pairs), ["packages/a", "packages/b"]);
    assert_eq!(
        without_digests(&pairs),
        [("workspace-root:packages/a:b", "packages/b")]
    );
}

#[test]
fn a_package_that_only_depends_on_itself_adds_nothing() {
    let pairs = cycle().pairs(&[("packages/a", "a", "workspace:*")]);
    assert_eq!(pairs, Pairs::new());
}

/// Remembered digests would otherwise depend on which task came first.
#[test]
fn a_digest_does_not_depend_on_how_its_package_was_reached() {
    let project = cycle();
    let from_a = project.pairs(&[("packages/a", "b", "workspace:*")]);
    let from_b = project.pairs(&[("packages/b", "a", "workspace:*")]);
    let from_c = project.pairs(&[
        ("packages/c", "a", "workspace:*"),
        ("packages/c", "b", "workspace:*"),
    ]);
    for package in ["packages/a", "packages/b"] {
        assert_eq!(digest(&from_a, package), digest(&from_b, package));
        assert_eq!(digest(&from_a, package), digest(&from_c, package));
    }

    let graph = project.graph();
    let shared = identities();
    for (roots, expected) in [
        (["packages/b", "a", "workspace:*"], &from_b),
        (["packages/a", "b", "workspace:*"], &from_a),
    ] {
        let roots = [(roots[0], roots[1], roots[2])];
        let pairs = project.pairs_with(&shared, &graph, &roots).unwrap();
        assert_eq!(&pairs, expected);
    }
}

/// Another checkout of the same files has to give the same key.
#[test]
fn pairs_do_not_contain_the_checkout_directory() {
    let roots = [("packages/a", "b", "workspace:*")];
    assert_eq!(cycle().pairs(&roots), cycle().pairs(&roots));
}

/// A chain long enough to overflow a recursive walk's stack.
#[test]
fn a_long_chain_of_packages_is_followed_to_its_end() {
    const LENGTH: usize = 300;
    let project = Project::new(&[(".", ROOT)], "");
    for index in 0..LENGTH {
        let dependencies = if index + 1 < LENGTH {
            format!(r#""p{}":"workspace:*""#, index + 1)
        } else {
            String::new()
        };
        project.write_manifest(
            &format!("packages/p{index}"),
            &format!(r#"{{"name":"p{index}","dependencies":{{{dependencies}}}}}"#),
        );
    }
    let pairs = project.pairs(&[("packages/p0", "p1", "workspace:*")]);
    assert_eq!(workspaces(&pairs).len(), LENGTH - 1);
}
