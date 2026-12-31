use std::path::Path;

use luchta_lockfiles::{parse_lockfile, Lockfile};

use super::{PackageGraph, PackageNode};
use crate::{manifest_source::MemoryManifests, CurrentLockfile, WorkspaceError, YarnWorkspace};

const ROOT: &str = r#"{"name":"root","workspaces":["packages/*"]}"#;

/// Builds the graph of `/ws` from in-memory files. `packages` are
/// `(name, directory, manifest)`; the root is a node only if listed.
fn graph_with(
    root_manifest: &str,
    packages: &[(&str, &str, &str)],
    lockfile: Option<&str>,
) -> (PackageGraph, MemoryManifests) {
    let mut source = MemoryManifests::new([("/ws/package.json", root_manifest)]);
    for (_, dir, manifest) in packages {
        source
            .0
            .insert(Path::new(dir).join("package.json"), manifest.to_string());
    }
    if let Some(lockfile) = lockfile {
        source.0.insert("/ws/yarn.lock".into(), lockfile.into());
    }
    let nodes = packages
        .iter()
        .map(|(name, dir, _)| PackageNode::new((*name).into(), *dir))
        .collect();
    let graph = PackageGraph::build_with_source(nodes, Some(Path::new("/ws")), None, &source)
        .expect("build graph");
    (graph, source)
}

fn app_and_lib(root_manifest: &str, lockfile: Option<&str>) -> (PackageGraph, MemoryManifests) {
    graph_with(
        root_manifest,
        &[
            ("app", "/ws/packages/app", r#"{"name":"app"}"#),
            ("@org/lib", "/ws/packages/lib", r#"{"name":"@org/lib"}"#),
        ],
        lockfile,
    )
}

fn parsed(lockfile: &str) -> Box<dyn Lockfile> {
    parse_lockfile(lockfile).expect("parse lockfile")
}

fn check_lockfile(graph: &PackageGraph, text: &str) -> Result<(), WorkspaceError> {
    let parsed = parsed(text);
    graph.check_lockfile(Some(CurrentLockfile {
        text,
        parsed: parsed.as_ref(),
    }))
}

/// Checks the package at `path`, whose manifest is still `manifest`, against
/// another lockfile.
fn check_aliases(
    graph: &PackageGraph,
    path: &str,
    manifest: &str,
    text: &str,
) -> Result<(), WorkspaceError> {
    let parsed = parsed(text);
    let lockfile = CurrentLockfile {
        text,
        parsed: parsed.as_ref(),
    };
    graph.check_manifest(Path::new(path), manifest, Some(lockfile))
}

fn assert_changed(result: Result<(), WorkspaceError>, expected: &str) {
    let error = result.expect_err("a mismatch");
    assert!(
        matches!(error, WorkspaceError::ChangedSinceGraph(_)),
        "{error}"
    );
    assert!(error.to_string().contains(expected), "{error}");
}

#[test]
fn declared_workspace_follows_names_and_aliases() {
    let (graph, _) = app_and_lib(ROOT, None);
    let lib = Some(Path::new("/ws/packages/lib"));
    for (name, range, expected) in [
        ("@org/lib", "workspace:*", lib),
        ("@org/lib", "^1.0.0", lib),
        ("alias", "npm:@org/lib@^1", lib),
        ("alias", "workspace:packages/lib", lib),
        ("alias", "workspace:../lib", lib),
        ("alias", "workspace:@org/lib@^1", lib),
        ("alias", "portal:../lib", lib),
        // One declared name, another range, another target.
        ("@org/lib", "npm:lodash@^4", None),
        ("@org/lib", "portal:../elsewhere", None),
        ("lodash", "^4", None),
        // The name decides for these, whatever the path leads to.
        ("@org/lib", "file:../elsewhere", lib),
        ("@org/lib", "link:../elsewhere", lib),
        ("alias", "file:../lib", None),
        ("alias", "link:../lib", None),
        // A package that declares itself.
        ("app", "workspace:*", Some(Path::new("/ws/packages/app"))),
    ] {
        assert_eq!(
            graph.declared_workspace(Path::new("/ws/packages/app"), name, range),
            expected,
            "{name}@{range}"
        );
    }
}

#[test]
fn declared_workspace_handles_an_unnamed_root() {
    let (graph, _) = app_and_lib(r#"{"workspaces":["packages/*"]}"#, None);
    let root = Path::new("/ws");
    let app = Path::new("/ws/packages/app");
    assert_eq!(
        graph.declared_workspace(root, "app", "workspace:*"),
        Some(app)
    );
    assert_eq!(
        graph.declared_workspace(root, "x", "portal:packages/app"),
        Some(app)
    );
    for range in ["workspace:.", "portal:../.."] {
        assert_eq!(
            graph.declared_workspace(app, "x", range),
            Some(root),
            "{range}"
        );
    }
}

#[test]
fn declared_workspace_returns_a_named_root() {
    let (graph, _) = graph_with(
        ROOT,
        &[
            ("root", "/ws", ROOT),
            ("app", "/ws/packages/app", r#"{"name":"app"}"#),
        ],
        None,
    );
    let app = Path::new("/ws/packages/app");
    for (name, range) in [("root", "workspace:*"), ("x", "workspace:.")] {
        assert_eq!(
            graph.declared_workspace(app, name, range),
            Some(Path::new("/ws")),
            "{name}@{range}"
        );
    }
}

/// A path to an unnamed root resolves in the lookup, but there is no node an
/// edge could point at, and optional and peer dependencies never add one.
#[test]
fn lookup_adds_no_edges() {
    let app = r#"{
        "name": "app",
        "dependencies": {"root": "workspace:."},
        "optionalDependencies": {"lib": "workspace:*"},
        "peerDependencies": {"lib": "*"}
    }"#;
    let (graph, _) = graph_with(
        r#"{"workspaces":["packages/*"]}"#,
        &[
            ("app", "/ws/packages/app", app),
            ("lib", "/ws/packages/lib", r#"{"name":"lib"}"#),
        ],
        None,
    );
    assert_eq!(graph.as_graph().edge_count(), 0);
    assert_eq!(
        graph
            .workspace_dependency_bindings(&"app".into())
            .collect::<Vec<_>>(),
        []
    );
    assert_eq!(
        graph.declared_workspace(Path::new("/ws/packages/app"), "lib", "*"),
        Some(Path::new("/ws/packages/lib"))
    );
}

#[test]
fn check_manifest_reports_resolution_changes_only() {
    let (graph, _) = app_and_lib(ROOT, None);
    let app = Path::new("/ws/packages/app");
    graph
        .check_manifest(
            app,
            r#"{"version":"2.0.0","exports":"./x.js","name":"app"}"#,
            None,
        )
        .expect("nothing that resolves dependencies changed");
    graph
        .check_manifest(
            Path::new("/ws/packages/lib/../app"),
            r#"{"name":"app"}"#,
            None,
        )
        .expect("paths are normalized");
    assert_changed(
        graph.check_manifest(app, r#"{"name":"app","peerDependencies":{"a":"*"}}"#, None),
        "`peerDependencies`",
    );
    assert_changed(graph.check_manifest(app, "{", None), "packages/app");
    assert_changed(
        graph.check_manifest(Path::new("/ws/packages/new"), "{}", None),
        "packages/new",
    );
}

/// Graph construction doesn't check optional and peer values, and recording
/// them must not start rejecting any.
#[test]
fn unusual_optional_and_peer_values_still_build() {
    for value in ["1", r#"{"a":1}"#, r#"{"a":1e999}"#] {
        let manifest = format!(r#"{{"name":"app","peerDependencies":{value}}}"#);
        let (graph, _) = graph_with(ROOT, &[("app", "/ws/packages/app", &manifest)], None);
        assert_eq!(graph.node_count(), 1, "{value}");
    }
    let manifest = r#"{"name":"app","optionalDependencies":{"a":1}}"#;
    graph_with(ROOT, &[("app", "/ws/packages/app", manifest)], None);
}

#[test]
fn check_root_manifest_reads_the_given_source() {
    let (graph, mut source) = app_and_lib(
        r#"{"name":"root","resolutions":{"a":"1","b/a":"2"},"version":"1.0.0"}"#,
        None,
    );
    graph.check_root_manifest(&source).expect("unchanged");
    for (manifest, field) in [
        (
            r#"{"name":"root","resolutions":{"b/a":"2","a":"1"}}"#,
            "`resolutions`",
        ),
        (
            r#"{"name":"root","resolutions":{"a":"1","b/a":"2"},"packageManager":"yarn@4.0.0"}"#,
            "`packageManager`",
        ),
    ] {
        source
            .0
            .insert("/ws/package.json".into(), manifest.to_string());
        assert_changed(graph.check_root_manifest(&source), field);
        assert_changed(
            graph.check_manifest(Path::new("/ws"), manifest, None),
            field,
        );
    }
    source.0.insert(
        "/ws/package.json".into(),
        r#"{"name":"root","resolutions":{"a":"1","b/a":"2"},"version":"2.0.0"}"#.into(),
    );
    graph
        .check_root_manifest(&source)
        .expect("only `version` changed");
    source.0.remove(Path::new("/ws/package.json"));
    assert_changed(graph.check_root_manifest(&source), "gone");
}

/// Builds the graph of an `app` with the alias `hf` without a workspace root.
fn rootless_graph(app: &str, lockfile: Option<&dyn Lockfile>) -> PackageGraph {
    let source = MemoryManifests::new([
        ("/ws/app/package.json", app),
        ("/ws/lib/package.json", r#"{"name":"@org/lib"}"#),
    ]);
    let nodes = vec![
        PackageNode::new("app".into(), "/ws/app"),
        PackageNode::new("@org/lib".into(), "/ws/lib"),
    ];
    PackageGraph::build_with_source(nodes, None, lockfile, &source).expect("build graph")
}

#[test]
fn graph_without_a_root_or_lockfile_has_nothing_to_check() {
    let app = r#"{"name":"app","dependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let graph = rootless_graph(app, None);
    graph
        .check_root_manifest(&MemoryManifests::default())
        .expect("no root");
    check_lockfile(&graph, BERRY).expect("no root");
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);
    check_aliases(&graph, "/ws/app", app, &registry)
        .expect("the graph was built without looking for a lockfile");
}

#[test]
fn supplied_lockfile_decides_aliases_without_a_root() {
    let app = r#"{"name":"app","dependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);
    let workspace = alias_lockfile("@org/lib@workspace:packages/lib", true);
    for (before, flipped, edges) in [(&registry, &workspace, 0), (&workspace, &registry, 1)] {
        let graph = rootless_graph(app, Some(parsed(before).as_ref()));
        assert_eq!(graph.as_graph().edge_count(), edges);
        check_aliases(&graph, "/ws/app", app, before).expect("the same lockfile");
        assert_changed(
            check_aliases(&graph, "/ws/app", app, flipped),
            "`hf@npm:@org/lib@^4`",
        );
    }
}

const YARN1: &str = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#abc123"
  integrity sha512-leftpad1
"#;

const BERRY: &str = "__metadata:\n  version: 8\n  cacheKey: 10\n";

/// A Berry lockfile with `hf`, an alias for `npm:@org/lib@^4`, resolved to
/// `resolution`.
fn alias_lockfile(resolution: &str, linked: bool) -> String {
    let link_type = if linked { "soft" } else { "hard" };
    format!(
        r#"{BERRY}
"hf@npm:@org/lib@^4":
  version: 4.0.0
  resolution: "{resolution}"
  languageName: node
  linkType: {link_type}
"#
    )
}

#[test]
fn check_lockfile_sees_an_alias_move_between_registry_and_workspace() {
    let root = r#"{"name":"root","resolutions":{"hf":"npm:@org/lib@^4"}}"#;
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);
    let workspace = alias_lockfile("@org/lib@workspace:packages/lib", true);
    let bumped = alias_lockfile("@org/lib@npm:4.0.1", false);

    let (graph, _) = app_and_lib(root, Some(&registry));
    for same in [&registry, &bumped] {
        check_lockfile(&graph, same).expect("still from the registry");
    }
    assert_changed(check_lockfile(&graph, &workspace), "resolutions");

    let (graph, _) = app_and_lib(root, Some(&workspace));
    check_lockfile(&graph, &workspace).expect("still the workspace");
    assert_changed(check_lockfile(&graph, &registry), "resolutions");
}

#[test]
fn check_lockfile_sees_a_dialect_change() {
    let (graph, _) = app_and_lib(ROOT, Some(BERRY));
    check_lockfile(&graph, BERRY).expect("same dialect");
    assert_changed(check_lockfile(&graph, YARN1), "Yarn version");
    assert_changed(graph.check_lockfile(None), "Yarn version");

    // Without a lockfile the graph assumes Yarn 1.
    let (graph, _) = app_and_lib(ROOT, None);
    graph.check_lockfile(None).expect("still absent");
    check_lockfile(&graph, YARN1).expect("same dialect");

    // `packageManager` settles the dialect whatever the lockfile says.
    let (graph, _) = app_and_lib(r#"{"name":"root","packageManager":"yarn@4.1.0"}"#, None);
    check_lockfile(&graph, YARN1).expect("packageManager decides");
}

#[test]
fn check_manifest_sees_only_its_own_aliases_move() {
    let app = r#"{"name":"app","dependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let lib = r#"{"name":"@org/lib"}"#;
    let packages = [
        ("app", "/ws/packages/app", app),
        ("@org/lib", "/ws/packages/lib", lib),
    ];
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);
    let bumped = alias_lockfile("@org/lib@npm:4.0.1", false);
    let workspace = alias_lockfile("@org/lib@workspace:packages/lib", true);

    for (before, same, flipped) in [
        (&registry, &bumped, &workspace),
        (&workspace, &workspace, &registry),
    ] {
        let (graph, _) = graph_with(ROOT, &packages, Some(before));
        check_aliases(&graph, "/ws/packages/app", app, same)
            .expect("the alias installs the same kind of package");
        assert_changed(
            check_aliases(&graph, "/ws/packages/app", app, flipped),
            "`hf@npm:@org/lib@^4`",
        );
        check_aliases(&graph, "/ws/packages/lib", lib, flipped).expect("another package's alias");
    }
}

/// An alias from the registry counts as a workspace again once there is no
/// lockfile to say otherwise. `packageManager` keeps the dialect the same.
#[test]
fn removing_the_lockfile_moves_registry_aliases() {
    let app = r#"{"name":"app","dependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let path = Path::new("/ws/packages/app");
    let packages = [
        ("app", "/ws/packages/app", app),
        ("@org/lib", "/ws/packages/lib", r#"{"name":"@org/lib"}"#),
    ];
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);

    let (graph, _) = graph_with(
        r#"{"name":"root","packageManager":"yarn@4.1.0"}"#,
        &packages,
        Some(&registry),
    );
    graph.check_lockfile(None).expect("no `resolutions`");
    assert_changed(graph.check_manifest(path, app, None), "`hf@npm:");

    let (graph, _) = graph_with(
        r#"{"name":"root","packageManager":"yarn@4.1.0","resolutions":{"hf":"npm:@org/lib@^4"}}"#,
        &packages,
        Some(&registry),
    );
    assert_changed(graph.check_lockfile(None), "resolutions");
    graph
        .check_manifest(path, app, None)
        .expect("`resolutions` replace the declaration");
}

/// These aliases can't become a workspace, or don't decide anything because
/// `resolutions` replace them, so their lockfile entries are ordinary ones.
#[test]
fn check_manifest_ignores_aliases_the_lockfile_did_not_decide() {
    let external = r#"{"name":"app","dependencies":{"hf":"npm:lodash@^4"}}"#;
    let replaced = r#"{"name":"app","dependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let without_entry = format!("{BERRY}\n");
    for (root, app, before, after) in [
        (
            ROOT,
            external,
            alias_lockfile("lodash@npm:4.0.0", false).replace("@org/lib@^4", "lodash@^4"),
            without_entry.clone(),
        ),
        (
            r#"{"name":"root","resolutions":{"hf":"1.0.0"}}"#,
            replaced,
            alias_lockfile("@org/lib@npm:4.0.0", false),
            alias_lockfile("@org/lib@workspace:packages/lib", true),
        ),
    ] {
        let packages = [
            ("app", "/ws/packages/app", app),
            ("@org/lib", "/ws/packages/lib", r#"{"name":"@org/lib"}"#),
        ];
        for (built_with, checked_with) in [(&before, &after), (&after, &before)] {
            let (graph, _) = graph_with(root, &packages, Some(built_with));
            check_aliases(&graph, "/ws/packages/app", app, checked_with).expect(app);
        }
    }
}

/// Discovers `/ws`, replaces the file at `path` with `edited` (or deletes it),
/// then builds the graph, as when a manifest is saved while luchta starts.
fn graph_after_edit(
    root_manifest: &str,
    (path, edited): (&str, Option<&str>),
) -> (PackageGraph, MemoryManifests) {
    let app = Path::new("/ws/packages/app");
    let mut source = MemoryManifests::new([
        ("/ws/package.json", root_manifest),
        ("/ws/packages/app/package.json", r#"{"name":"app"}"#),
    ]);
    let nodes = YarnWorkspace::new("/ws")
        .discover_from(&source, [app.to_path_buf()], [])
        .expect("discover");
    source.0.remove(Path::new(path));
    source
        .0
        .extend(edited.map(|edited| (path.into(), edited.into())));
    let graph = PackageGraph::build_with_source(nodes, Some(Path::new("/ws")), None, &source)
        .expect("the edit doesn't stop the graph from building");
    (graph, source)
}

#[test]
fn edits_between_discovery_and_graph_construction_are_mismatches() {
    let root = "/ws/package.json";
    let unnamed = r#"{"workspaces":["packages/*"]}"#;
    for (before, after, field) in [
        (
            ROOT,
            r#"{"name":"new","workspaces":["packages/*"]}"#,
            "`name`",
        ),
        (ROOT, unnamed, "`name`"),
        (unnamed, ROOT, "`name`"),
        (
            ROOT,
            r#"{"name":"root","workspaces":["packages/*","tools/*"]}"#,
            "`workspaces`",
        ),
    ] {
        let (graph, mut source) = graph_after_edit(before, (root, Some(after)));
        assert_changed(graph.check_root_manifest(&source), field);
        // Undoing the edit doesn't help: the graph used both versions.
        source.0.insert(root.into(), before.into());
        assert_changed(graph.check_root_manifest(&source), field);
    }

    let app = Path::new("/ws/packages/app");
    for edited in [r#"{"name":"new"}"#, "{}"] {
        let (graph, source) =
            graph_after_edit(ROOT, ("/ws/packages/app/package.json", Some(edited)));
        for current in [edited, r#"{"name":"app"}"#] {
            assert_changed(graph.check_manifest(app, current, None), "`name`");
        }
        graph
            .check_root_manifest(&source)
            .expect("the root is the same");
    }
}

/// Only a root without a `name` can go missing: a named one is a package too,
/// and the graph can't be built without a package's manifest.
#[test]
fn root_deleted_before_graph_construction_is_a_mismatch() {
    let unnamed = r#"{"workspaces":["packages/*"]}"#;
    let (graph, mut source) = graph_after_edit(unnamed, ("/ws/package.json", None));
    assert_changed(graph.check_root_manifest(&source), "gone");
    source.0.insert("/ws/package.json".into(), unnamed.into());
    assert_changed(graph.check_root_manifest(&source), "gone");
}

/// Discovery doesn't look at these, so the graph is right about them.
#[test]
fn other_edits_before_graph_construction_are_fine() {
    let root =
        r#"{"name":"root","version":"2.0.0","workspaces":["packages/*"],"resolutions":{"a":"1"}}"#;
    let (graph, source) = graph_after_edit(ROOT, ("/ws/package.json", Some(root)));
    graph.check_root_manifest(&source).expect("root");
    graph
        .check_manifest(Path::new("/ws"), root, None)
        .expect("root as a package");

    let app = r#"{"name":"app","dependencies":{"a":"1"}}"#;
    let (graph, _) = graph_after_edit(ROOT, ("/ws/packages/app/package.json", Some(app)));
    graph
        .check_manifest(Path::new("/ws/packages/app"), app, None)
        .expect("app");
}

/// Whatever the project looks like and however the lockfile reached the
/// graph, nothing counts as changed while the files are the same.
#[test]
fn unchanged_files_never_mismatch() {
    let registry = alias_lockfile("@org/lib@npm:4.0.0", false);
    let workspace = alias_lockfile("@org/lib@workspace:packages/lib", true);
    // `__metadata:` past the part of the file that is sniffed.
    let late_marker = format!("#{}\n{registry}", " ".repeat(5000));
    let app = Path::new("/ws/packages/app");
    let alias = r#"{"name":"app","devDependencies":{"hf":"npm:@org/lib@^4"}}"#;
    let packages = [
        ("app", "/ws/packages/app", alias),
        ("@org/lib", "/ws/packages/lib", r#"{"name":"@org/lib"}"#),
    ];
    for root in [
        ROOT,
        r#"{"workspaces":["packages/*"]}"#,
        r#"{"name":"root","packageManager":"yarn@4.1.0"}"#,
        r#"{"name":"root","packageManager":"yarn@1.22.22"}"#,
        r#"{"name":"root","packageManager":"pnpm@9.0.0"}"#,
        r#"{"name":"root","resolutions":{"hf":"npm:@org/lib@^4","**/x":"npm:@org/lib@^4"}}"#,
    ] {
        for text in [
            None,
            Some(YARN1),
            Some(BERRY),
            Some(registry.as_str()),
            Some(workspace.as_str()),
            Some(late_marker.as_str()),
        ] {
            let (sniffed, source) = graph_with(root, &packages, text);
            let lockfile = text.map(parsed);
            let lockfile = lockfile.as_deref();
            let nodes = sniffed.as_graph().node_weights().cloned().collect();
            let supplied =
                PackageGraph::build_with_source(nodes, Some(Path::new("/ws")), lockfile, &source)
                    .expect("build graph");
            for graph in [sniffed, supplied] {
                let current = text
                    .zip(lockfile)
                    .map(|(text, parsed)| CurrentLockfile { text, parsed });
                let checks = [
                    graph.check_root_manifest(&source),
                    graph.check_manifest(app, alias, current),
                    graph.check_lockfile(current),
                ];
                for check in checks {
                    check.unwrap_or_else(|error| panic!("{root} with {text:?}: {error}"));
                }
            }
        }
    }
}

#[test]
fn path_in_workspace_is_relative_to_the_root() {
    let (graph, _) = app_and_lib(ROOT, None);
    assert_eq!(graph.workspace_root(), Some(Path::new("/ws")));
    for (path, expected) in [
        ("/ws", Some(".")),
        ("/ws/", Some(".")),
        ("/ws/packages/app", Some("packages/app")),
        ("/ws/packages/lib/../app", Some("packages/app")),
        ("/ws2/packages/app", None),
        ("/ws/../app", None),
    ] {
        let relative = graph.path_in_workspace(Path::new(path));
        assert_eq!(relative.as_deref(), expected, "{path}");
    }

    let without_root = PackageGraph::build_with_source(
        Vec::new(),
        None,
        None,
        &MemoryManifests::new([("/ws/package.json", ROOT)]),
    )
    .expect("build graph");
    assert_eq!(without_root.workspace_root(), None);
    assert_eq!(without_root.path_in_workspace(Path::new("/ws")), None);
}

/// The expected ranges are the ones Yarn 4.18.1 writes.
#[test]
fn locator_bound_range_names_the_declaring_package() {
    let (graph, _) = app_and_lib(ROOT, None);
    let bound = |path: &str, range| graph.locator_bound_range(Path::new(path), range);
    let lib = "locator=%40org%2Flib%40workspace%3Apackages%2Flib";
    for range in [
        "file:./v",
        "portal:../app",
        "link:./v",
        "patch:x@npm%3A1#./p",
        "patch:x@npm:1#./p",
        "patch:x@1#optional!./p",
        "patch:x@npm%3A1#~/p&./p",
        "patch:x@npm%3A1#~%2Fp%26.%2Fp",
    ] {
        assert_eq!(
            bound("/ws/packages/lib", range),
            Some(format!("{range}::{lib}"))
        );
    }
    for range in [
        "^1",
        "workspace:*",
        "npm:x@1",
        "portal:../app::locator=x",
        "patch:x@npm%3A1#~/p",
        "patch:x@npm%3A1#optional!~/p",
        "patch:x@npm%3A1#/p",
        "patch:x@npm%3A1#optional!builtin<compat/x>",
        "patch:x@npm%3A1#optional%21~%2Fp",
        "patch:x@npm%3A1#",
        "patch:x@npm%3A1",
        "v.tgz",
    ] {
        assert_eq!(bound("/ws/packages/lib", range), None, "{range}");
    }
    // Yarn 4.18.1 records a plain path as `file:`.
    for range in ["./v", "../v.tgz", "/v.tgz"] {
        assert_eq!(
            bound("/ws/packages/lib", range),
            Some(format!("file:{range}::{lib}"))
        );
    }
    assert_eq!(bound("/ws/packages/other", "file:./v"), None);
}

#[test]
fn package_at_normalizes_the_path() {
    let (graph, _) = app_and_lib(r#"{"workspaces":["packages/*"]}"#, None);
    let name = |path| graph.package_at(Path::new(path)).map(|p| p.name.as_str());
    assert_eq!(name("/ws/packages/app"), Some("app"));
    assert_eq!(name("/ws/packages/app/../lib"), Some("@org/lib"));
    assert_eq!(name("/ws"), None, "a root without a name is no node");
    assert_eq!(name("/ws/packages/other"), None);
}

#[test]
fn locator_bound_range_covers_an_unnamed_root() {
    let (graph, _) = app_and_lib(r#"{"workspaces":["packages/*"]}"#, None);
    assert_eq!(
        graph.locator_bound_range(Path::new("/ws"), "file:./v"),
        Some("file:./v::locator=root-workspace-0b6124%40workspace%3A.".to_owned())
    );
}
