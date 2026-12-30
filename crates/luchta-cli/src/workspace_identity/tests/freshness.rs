//! What happens when files change after the graph was built, and when a
//! remembered digest is used.

use std::{
    collections::BTreeSet,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use luchta_workspace::{FileSystemManifests, ManifestSource};

use super::{
    berry, digest, entry, identities, npm, workspaces, Project, Root, WorkspaceIdentities, ROOT,
};
use crate::graph_check::CheckedManifests;

const MIDDLE: [Root; 1] = [("packages/app", "middle", "workspace:*")];
const MIDDLE_MANIFEST: &str = r#"{"name":"middle","dependencies":{"alias":"npm:lib@^1"}}"#;

/// `app` uses `middle`, which uses `lib`.
fn project(lockfile: &str) -> Project {
    Project::new(
        &[
            (".", ROOT),
            (
                "packages/app",
                r#"{"name":"app","dependencies":{"middle":"workspace:*"}}"#,
            ),
            ("packages/middle", MIDDLE_MANIFEST),
            ("packages/lib", r#"{"name":"lib","version":"1.0.0"}"#),
        ],
        lockfile,
    )
}

/// Records which manifests are read.
#[derive(Debug, Default)]
struct RecordingManifests(Mutex<BTreeSet<PathBuf>>);

impl ManifestSource for RecordingManifests {
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.0.lock().unwrap().insert(path.to_owned());
        FileSystemManifests.read_to_string(path)
    }
}

#[test]
fn every_manifest_is_read_again_when_its_digest_is_remembered() {
    let project = project("");
    let graph = project.graph();
    let identities = identities();
    for round in ["computed", "remembered"] {
        let source = RecordingManifests::default();
        let manifests = CheckedManifests::new(&graph, &project.lockfile, &source).unwrap();
        identities
            .pairs(&manifests, &project.roots(&MIDDLE))
            .unwrap();
        let read = source.0.into_inner().unwrap();
        for package in ["packages/lib", "packages/middle"] {
            let manifest = project.dir.path().join(package).join("package.json");
            assert!(read.contains(&manifest), "{round}: {package}");
        }
    }
}

/// `exports` doesn't affect the graph, so the edit isn't an error, but the
/// remembered digest no longer applies.
#[test]
fn an_edited_entry_point_gets_a_new_digest() {
    let project = project("");
    let graph = project.graph();
    let identities = identities();
    let before = project.pairs_with(&identities, &graph, &MIDDLE).unwrap();
    project.write_manifest(
        "packages/lib",
        r#"{"name":"lib","version":"1.0.0","exports":"./new.js"}"#,
    );
    let after = project.pairs_with(&identities, &graph, &MIDDLE).unwrap();
    assert_ne!(
        digest(&before, "packages/lib"),
        digest(&after, "packages/lib")
    );
    assert_eq!(after, project.pairs(&MIDDLE), "same as from scratch");
}

/// The graph can't resolve dependencies it wasn't built with.
#[test]
fn a_dependency_edited_after_the_graph_was_built_is_an_error() {
    for (dir, manifest) in [
        (
            "packages/lib",
            r#"{"name":"lib","version":"1.0.0","dependencies":{"x":"^1"}}"#,
        ),
        (
            ".",
            r#"{"name":"root","workspaces":["packages/*"],"packageManager":"yarn@1.22.22"}"#,
        ),
        (
            ".",
            r#"{"name":"root","workspaces":["packages/*"],"packageManager":"yarn@4.18.1","resolutions":{"lib":"2.0.0"}}"#,
        ),
    ] {
        let project = project("");
        let graph = project.graph();
        let identities = identities();
        project.pairs_with(&identities, &graph, &MIDDLE).unwrap();
        project.write_manifest(dir, manifest);
        assert!(
            project.pairs_with(&identities, &graph, &MIDDLE).is_err(),
            "{manifest}"
        );
    }
}

#[test]
fn a_lockfile_that_binds_a_name_elsewhere_is_an_error() {
    let workspace = |extra: &[String]| {
        let lib = entry(
            "alias@npm:lib@^1, lib@workspace:packages/lib",
            "0.0.0-use.local",
            "lib@workspace:packages/lib",
            &[],
        );
        berry(&[&[lib], extra].concat())
    };
    let mut project = project(&workspace(&[]));
    let graph = project.graph();
    let identities = identities();
    let before = project.pairs_with(&identities, &graph, &MIDDLE).unwrap();

    project.write_lockfile(&workspace(&[npm("unrelated", "^1", "1.0.0")]));
    let after = project.pairs_with(&identities, &graph, &MIDDLE).unwrap();
    assert_eq!(before, after);

    project.write_lockfile(&berry(&[entry(
        "alias@npm:lib@^1",
        "1.0.0",
        "lib@npm:1.0.0",
        &[],
    )]));
    assert!(project.pairs_with(&identities, &graph, &MIDDLE).is_err());
}

/// The graph never asked the lockfile about a plain range, so nothing in it is
/// out of date. The binding is decided again for the current lockfile.
#[test]
fn a_plain_range_follows_the_current_lockfile() {
    let mut project = Project::new(
        &[
            (".", ROOT),
            (
                "packages/middle",
                r#"{"name":"middle","dependencies":{"lib":"^1"}}"#,
            ),
            ("packages/lib", r#"{"name":"lib","version":"1.0.0"}"#),
        ],
        &berry(&[npm("unrelated", "^1", "1.0.0")]),
    );
    let graph = project.graph();
    let identities = identities();
    let roots = [(".", "middle", "workspace:*")];
    let linked = project.pairs_with(&identities, &graph, &roots).unwrap();
    assert_eq!(workspaces(&linked), ["packages/lib", "packages/middle"]);

    project.write_lockfile(&berry(&[npm("lib", "^1", "1.0.0")]));
    let registry = project.pairs_with(&identities, &graph, &roots).unwrap();
    assert_eq!(workspaces(&registry), ["packages/middle"]);
    assert_ne!(
        digest(&linked, "packages/middle"),
        digest(&registry, "packages/middle")
    );
}

#[test]
fn a_lockfile_that_does_not_parse_is_an_error() {
    let mut project = project("");
    let graph = project.graph();
    project.write_lockfile("not-a-real-lockfile");
    assert!(project.pairs_with(&identities(), &graph, &MIDDLE).is_err());
}

/// Nothing but the lockfile changes here, and having none counts as a state.
#[test]
fn a_remembered_digest_belongs_to_its_lockfile() {
    let mut project = Project::new(
        &[
            (".", ROOT),
            (
                "packages/lib",
                r#"{"name":"lib","dependencies":{"x":"^1"}}"#,
            ),
        ],
        "",
    );
    let graph = project.graph();
    let identities = identities();
    let mut digests = BTreeSet::new();
    // The last one only changes something below `x`.
    let installed = |x: &str, y: &str| {
        let x = entry("x@npm:^1", x, &format!("x@npm:{x}"), &[("y", "npm:^1")]);
        berry(&[x, npm("y", "^1", y)])
    };
    for lockfile in [
        String::new(),
        installed("1.0.0", "1.0.0"),
        installed("1.1.0", "1.0.0"),
        installed("1.1.0", "1.1.0"),
    ] {
        project.write_lockfile(&lockfile);
        let pairs = project
            .pairs_with(&identities, &graph, &[(".", "lib", "workspace:*")])
            .unwrap();
        assert_eq!(pairs, project.pairs(&[(".", "lib", "workspace:*")]));
        digests.insert(digest(&pairs, "packages/lib").to_owned());
    }
    assert_eq!(digests.len(), 4);
}

/// Handles from separate lookups are the same allocation only if the second
/// one was remembered.
#[test]
fn an_unchanged_package_is_computed_once() {
    for lockfile in ["", &berry(&[npm("x", "^1", "1.0.0")])] {
        let project = project(lockfile);
        let graph = project.graph();
        let identities = identities();
        let manifests =
            CheckedManifests::new(&graph, &project.lockfile, &FileSystemManifests).unwrap();
        let lib = project.dir.path().join("packages/lib");
        let first = identities.identity(&manifests, &lib).unwrap();
        let second = identities.identity(&manifests, &lib).unwrap();
        assert!(Arc::ptr_eq(&first, &second), "{lockfile}");
    }
}

#[test]
fn parallel_tasks_can_share_one_memo() {
    let project = project("");
    let graph = project.graph();
    let expected = project.pairs(&MIDDLE);
    let shared: WorkspaceIdentities = identities();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                let pairs = project.pairs_with(&shared, &graph, &MIDDLE).unwrap();
                assert_eq!(pairs, expected);
            });
        }
    });
}
