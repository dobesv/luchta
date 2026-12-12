//! Package graph edges for dependencies whose manifest key differs from the
//! workspace they install: npm aliases, `workspace:<path>` aliases and root
//! `resolutions` redirects (#1199).

use std::{fs, path::Path};

use luchta_lockfiles::parse_lockfile;
use luchta_types::PackageName;
use tempfile::{tempdir, TempDir};

use super::{PackageGraph, PackageNode, ResolutionOverride};

/// Workspace with `@example/app` (declaring `app_dependencies`) and
/// `@example/fork` under `packages/`, plus a root manifest.
fn alias_workspace(app_dependencies: &str, root_extra: &str) -> TempDir {
    let dir = tempdir().expect("create temp dir");
    write(
        dir.path().join("package.json"),
        &format!(r#"{{ "name": "alias-repro", "workspaces": ["packages/*"]{root_extra} }}"#),
    );
    write(
        dir.path().join("packages/app/package.json"),
        &format!(r#"{{ "name": "@example/app", "dependencies": {app_dependencies} }}"#),
    );
    write(
        dir.path().join("packages/fork/package.json"),
        r#"{ "name": "@example/fork", "version": "1.0.0" }"#,
    );
    dir
}

fn nodes(root: &Path) -> Vec<PackageNode> {
    vec![
        PackageNode::new("@example/app".into(), root.join("packages/app")),
        PackageNode::new("@example/fork".into(), root.join("packages/fork")),
    ]
}

fn app_dependencies(graph: &PackageGraph) -> Vec<String> {
    let mut names: Vec<_> = graph
        .dependencies_of(&PackageName::from("@example/app"))
        .expect("app deps")
        .into_iter()
        .map(|package| package.name.to_string())
        .collect();
    names.sort();
    names
}

fn workspace_graph(dir: &TempDir) -> PackageGraph {
    PackageGraph::build_for_workspace(nodes(dir.path()), dir.path()).expect("build graph")
}

fn write(path: impl AsRef<Path>, contents: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dir");
    fs::write(path, contents).expect("write file");
}

#[test]
fn npm_alias_to_workspace_adds_edge() {
    for spec in [
        "npm:@example/fork@1.0.0",
        "npm:@example/fork@^1.0.0",
        "npm:@example/fork",
    ] {
        let dir = alias_workspace(&format!(r#"{{ "upstream": "{spec}" }}"#), "");
        let graph = PackageGraph::build(nodes(dir.path())).expect("build graph");

        assert_eq!(app_dependencies(&graph), vec!["@example/fork"], "{spec}");
        let order: Vec<_> = graph
            .topological_order()
            .expect("order")
            .into_iter()
            .map(|package| package.name.to_string())
            .collect();
        assert_eq!(order, vec!["@example/fork", "@example/app"], "{spec}");
    }
}

#[test]
fn unscoped_npm_alias_to_workspace_adds_edge() {
    for spec in ["npm:fork@1.0.0", "npm:fork"] {
        let dir = tempdir().expect("create temp dir");
        write(
            dir.path().join("packages/app/package.json"),
            &format!(r#"{{ "name": "app", "devDependencies": {{ "upstream": "{spec}" }} }}"#),
        );
        write(
            dir.path().join("packages/fork/package.json"),
            r#"{ "name": "fork", "version": "1.0.0" }"#,
        );

        let graph = PackageGraph::build(vec![
            PackageNode::new("app".into(), dir.path().join("packages/app")),
            PackageNode::new("fork".into(), dir.path().join("packages/fork")),
        ])
        .expect("build graph");

        let deps: Vec<_> = graph
            .dependencies_of(&PackageName::from("app"))
            .expect("deps")
            .into_iter()
            .map(|package| package.name.to_string())
            .collect();
        assert_eq!(deps, vec!["fork"], "{spec}");
    }
}

#[test]
fn npm_alias_to_external_package_is_ignored() {
    let dir = alias_workspace(
        r#"{ "upstream": "npm:@example/elsewhere@1.0.0", "plain": "npm:^1.0.0" }"#,
        "",
    );

    let graph = workspace_graph(&dir);

    assert!(app_dependencies(&graph).is_empty());
    assert_eq!(graph.as_graph().edge_count(), 0);
}

#[test]
fn workspace_path_alias_adds_edge() {
    let dir = alias_workspace(r#"{ "forked": "workspace:packages/fork" }"#, "");
    assert_eq!(
        app_dependencies(&workspace_graph(&dir)),
        vec!["@example/fork"]
    );

    // Relative to the declaring package, resolvable without a workspace root.
    let dir = alias_workspace(r#"{ "forked": "workspace:../fork" }"#, "");
    let graph = PackageGraph::build(nodes(dir.path())).expect("build graph");
    assert_eq!(app_dependencies(&graph), vec!["@example/fork"]);
}

#[test]
fn workspace_name_alias_adds_edge() {
    let dir = alias_workspace(r#"{ "forked": "workspace:@example/fork@*" }"#, "");

    assert_eq!(
        app_dependencies(&workspace_graph(&dir)),
        vec!["@example/fork"]
    );
}

#[test]
fn root_resolution_of_direct_dependency_adds_edge() {
    // `**/name` is Yarn 1 only, `name@range` Berry only.
    for (yarn, resolution) in [
        ("1.22.22", r#""redirected": "npm:@example/fork@1.0.0""#),
        // Yarn 1 has no `workspace:` protocol and drops such entries.
        ("1.22.22", r#""**/redirected": "npm:@example/fork@^1.0.0""#),
        (
            "1.22.22",
            r#""**/@example/app/redirected": "npm:@example/fork""#,
        ),
        (
            "4.14.1",
            r#""redirected@^1.0.0": "npm:@example/fork@1.0.0""#,
        ),
    ] {
        let dir = alias_workspace(
            r#"{ "redirected": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@{yarn}", "resolutions": {{ {resolution} }}"#),
        );

        assert_eq!(
            app_dependencies(&workspace_graph(&dir)),
            vec!["@example/fork"],
            "{resolution}"
        );
    }
}

#[test]
fn root_resolution_not_matching_dependency_adds_no_edge() {
    for resolution in [
        r#""redirected@^2.0.0": "npm:@example/fork@1.0.0""#,
        r#""other-parent/redirected": "npm:@example/fork@1.0.0""#,
        r#""redirected": "npm:@example/elsewhere@1.0.0""#,
    ] {
        // Berry, so `redirected@^2.0.0` fails on its range rather than
        // being dropped as a Yarn 1 literal name.
        let dir = alias_workspace(
            r#"{ "redirected": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@4.14.1", "resolutions": {{ {resolution} }}"#),
        );

        assert!(
            app_dependencies(&workspace_graph(&dir)).is_empty(),
            "{resolution}"
        );
    }
}

/// Yarn 4 lockfile for `@example/app -> ext -> other-pkg`, with root
/// `resolutions` sending `other-pkg` to `@example/fork`. Yarn keeps the
/// consumer's `npm:^1.0.0` descriptor and records only the rewritten one.
const TRANSITIVE_LOCKFILE: &str = r#"__metadata:
  version: 10
  cacheKey: 10c0

"@example/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@example/app@workspace:packages/app"
  dependencies:
    ext: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"@example/fork@workspace:packages/fork, other-pkg@workspace:packages/fork":
  version: 0.0.0-use.local
  resolution: "@example/fork@workspace:packages/fork"
  dependencies:
    ext: "npm:^1.0.0"
  languageName: unknown
  linkType: soft

"alias-repro@workspace:.":
  version: 0.0.0-use.local
  resolution: "alias-repro@workspace:."
  languageName: unknown
  linkType: soft

"ext@npm:^1.0.0":
  version: 1.0.0
  resolution: "ext@npm:1.0.0"
  dependencies:
    middle: "npm:^1.0.0"
  checksum: 10c0/ext
  languageName: node
  linkType: hard

"middle@npm:^1.0.0":
  version: 1.0.0
  resolution: "middle@npm:1.0.0"
  dependencies:
    other-pkg: "npm:^1.0.0"
  checksum: 10c0/middle
  languageName: node
  linkType: hard
"#;

fn transitive_workspace() -> TempDir {
    let dir = alias_workspace(
        r#"{ "ext": "^1.0.0" }"#,
        r#", "resolutions": { "other-pkg": "workspace:packages/fork" }"#,
    );
    // The fork reaches its own redirect through `ext` too; that must not
    // become a self-edge.
    write(
        dir.path().join("packages/fork/package.json"),
        r#"{ "name": "@example/fork", "version": "1.0.0", "dependencies": { "ext": "^1.0.0" } }"#,
    );
    dir
}

#[test]
fn root_resolution_through_external_package_adds_edge_from_lockfile() {
    let dir = transitive_workspace();
    write(dir.path().join("yarn.lock"), TRANSITIVE_LOCKFILE);

    let graph = workspace_graph(&dir);

    assert_eq!(app_dependencies(&graph), vec!["@example/fork"]);
    assert!(graph
        .dependencies_of(&PackageName::from("@example/fork"))
        .expect("fork deps")
        .is_empty());
    graph.topological_order().expect("no cycle");
}

#[test]
fn root_resolution_through_external_package_uses_supplied_lockfile() {
    let dir = transitive_workspace();
    let lockfile = parse_lockfile(TRANSITIVE_LOCKFILE).expect("parse lockfile");

    let graph =
        PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
            .expect("build graph");

    assert_eq!(app_dependencies(&graph), vec!["@example/fork"]);
}

#[test]
fn missing_or_unparsable_lockfile_keeps_manifest_edges() {
    let dir = transitive_workspace();
    assert!(app_dependencies(&workspace_graph(&dir)).is_empty());

    write(
        dir.path().join("yarn.lock"),
        "__metadata: [not, a, lockfile",
    );
    assert!(app_dependencies(&workspace_graph(&dir)).is_empty());
}

#[test]
fn walk_stops_at_workspace_dependencies() {
    // `@example/app -> ext -> @example/fork (workspace) -> other-pkg`:
    // the redirect belongs to the fork's own dependency, not the app's.
    let dir = alias_workspace(
        r#"{ "ext": "^1.0.0" }"#,
        r#", "resolutions": { "other-pkg": "workspace:packages/fork" }"#,
    );
    let lockfile = TRANSITIVE_LOCKFILE.replace(
        "    middle: \"npm:^1.0.0\"",
        "    \"@example/fork\": \"npm:^1.0.0\"",
    ) + r#"
"@example/fork@npm:^1.0.0":
  version: 0.0.0-use.local
  resolution: "@example/fork@workspace:packages/fork"
  dependencies:
    middle: "npm:^1.0.0"
  languageName: unknown
  linkType: soft
"#;
    let lockfile = parse_lockfile(&lockfile).expect("parse lockfile");

    let graph =
        PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
            .expect("build graph");

    assert!(app_dependencies(&graph).is_empty());
}

/// Adds `@example/a` at `packages/a` to [`alias_workspace`], so a dependency
/// key can name one workspace while its specifier names another.
fn three_workspace_graph(app_dependencies_json: &str) -> PackageGraph {
    let dir = alias_workspace(app_dependencies_json, "");
    write(
        dir.path().join("packages/a/package.json"),
        r#"{ "name": "@example/a", "version": "1.0.0" }"#,
    );
    let mut packages = nodes(dir.path());
    packages.push(PackageNode::new(
        "@example/a".into(),
        dir.path().join("packages/a"),
    ));
    PackageGraph::build_for_workspace(packages, dir.path()).expect("build graph")
}

#[test]
fn alias_target_wins_over_workspace_named_key() {
    for spec in [
        "npm:@example/fork@1.0.0",
        "npm:@example/fork",
        "workspace:packages/fork",
    ] {
        let graph = three_workspace_graph(&format!(r#"{{ "@example/a": "{spec}" }}"#));
        assert_eq!(app_dependencies(&graph), vec!["@example/fork"], "{spec}");
    }
}

#[test]
fn external_alias_under_workspace_named_key_adds_no_edge() {
    for spec in ["npm:lodash@4", "npm:@other/pkg@1"] {
        let graph = three_workspace_graph(&format!(r#"{{ "@example/a": "{spec}" }}"#));
        assert!(app_dependencies(&graph).is_empty(), "{spec}");
    }
    // A plain range or `workspace:*` still means the workspace the key names.
    for spec in ["^1.0.0", "workspace:*", "npm:^1.0.0"] {
        let graph = three_workspace_graph(&format!(r#"{{ "@example/a": "{spec}" }}"#));
        assert_eq!(app_dependencies(&graph), vec!["@example/a"], "{spec}");
    }
}

#[test]
fn first_matching_resolution_in_manifest_order_wins() {
    let external_first =
        r#""redirected@^1.0.0": "npm:lodash@4", "redirected": "workspace:packages/fork""#;
    let workspace_first =
        r#""redirected": "workspace:packages/fork", "redirected@^1.0.0": "npm:lodash@4""#;
    for (resolutions, expected) in [
        (external_first, Vec::<&str>::new()),
        (workspace_first, vec!["@example/fork"]),
    ] {
        // Repeat to catch order that depends on hashing.
        for _ in 0..8 {
            // Range selectors are Berry's; Yarn 1 reads them as literal names.
            let dir = alias_workspace(
                r#"{ "redirected": "^1.0.0" }"#,
                &format!(
                    r#", "packageManager": "yarn@4.14.1", "resolutions": {{ {resolutions} }}"#
                ),
            );
            assert_eq!(
                app_dependencies(&workspace_graph(&dir)),
                expected,
                "{resolutions}"
            );
        }
    }
}

#[test]
fn resolution_back_to_declaring_package_adds_no_edge() {
    // The fork declares `@example/app`, but root `resolutions` swap that for
    // the fork itself: no edge, and no fallback to the declared app edge.
    let dir = alias_workspace(
        "{}",
        r#", "packageManager": "yarn@4.14.1", "resolutions": { "@example/app": "workspace:packages/fork" }"#,
    );
    write(
        dir.path().join("packages/fork/package.json"),
        r#"{ "name": "@example/fork", "version": "1.0.0", "dependencies": { "@example/app": "^1.0.0" } }"#,
    );

    let graph = workspace_graph(&dir);

    assert_eq!(graph.as_graph().edge_count(), 0);
    graph.topological_order().expect("no cycle");
}

/// Builds the app/fork graph from [`TRANSITIVE_LOCKFILE`]-style `lockfile`
/// with the app depending on `ext` and the given root `resolutions`.
fn lockfile_walk_dependencies(resolutions: &str, lockfile: &str) -> Vec<String> {
    lockfile_walk_dependencies_declaring(r#"{ "ext": "^1.0.0" }"#, resolutions, lockfile)
}

/// Like [`lockfile_walk_dependencies`] with the app declaring `dependencies`.
fn lockfile_walk_dependencies_declaring(
    dependencies: &str,
    resolutions: &str,
    lockfile: &str,
) -> Vec<String> {
    let dir = alias_workspace(
        dependencies,
        &format!(r#", "packageManager": "yarn@4.14.1", "resolutions": {{ {resolutions} }}"#),
    );
    let lockfile = parse_lockfile(lockfile).expect("parse lockfile");
    let graph =
        PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
            .expect("build graph");
    app_dependencies(&graph)
}

#[test]
fn lockfile_walk_matches_ranged_and_parent_scoped_resolutions() {
    // The lockfile records `other-pkg: "npm:^1.0.0"` under `middle`; patterns
    // write the bare range, so the `npm:` prefix must not stop a match.
    for resolution in [
        r#""other-pkg@^1.0.0": "workspace:packages/fork""#,
        r#""other-pkg@npm:^1.0.0": "workspace:packages/fork""#,
        r#""middle/other-pkg": "workspace:packages/fork""#,
        r#""middle@1.0.0/other-pkg@^1.0.0": "npm:@example/fork@1.0.0""#,
        r#""middle@npm:1.0.0/other-pkg": "workspace:packages/fork""#,
    ] {
        assert_eq!(
            lockfile_walk_dependencies(resolution, TRANSITIVE_LOCKFILE),
            vec!["@example/fork"],
            "{resolution}"
        );
    }
    for resolution in [
        r#""other-pkg@^2.0.0": "workspace:packages/fork""#,
        r#""ext/other-pkg": "workspace:packages/fork""#,
        // Yarn matches a parent reference against the installed version
        // exactly, so another version or a range never matches.
        r#""middle@2.0.0/other-pkg": "workspace:packages/fork""#,
        r#""middle@^1.0.0/other-pkg": "workspace:packages/fork""#,
        // An earlier outside replacement shadows the broader workspace rule.
        r#""middle/other-pkg": "npm:lodash@4", "other-pkg": "workspace:packages/fork""#,
    ] {
        assert!(
            lockfile_walk_dependencies(resolution, TRANSITIVE_LOCKFILE).is_empty(),
            "{resolution}"
        );
    }
}

#[test]
fn lockfile_walk_terminates_on_cyclic_external_dependencies() {
    // `ext -> middle -> ext` loops; the walk must still finish and find the
    // redirect that `middle` reaches.
    let cyclic = TRANSITIVE_LOCKFILE.replace(
        "    other-pkg: \"npm:^1.0.0\"",
        "    ext: \"npm:^1.0.0\"\n    other-pkg: \"npm:^1.0.0\"",
    );
    assert_ne!(cyclic, TRANSITIVE_LOCKFILE);

    assert_eq!(
        lockfile_walk_dependencies(r#""other-pkg": "workspace:packages/fork""#, &cyclic),
        vec!["@example/fork"]
    );
    assert!(
        lockfile_walk_dependencies(r#""never-installed": "workspace:packages/fork""#, &cyclic)
            .is_empty()
    );
}

#[test]
fn external_resolution_of_declared_workspace_dependency_adds_no_edge() {
    // The app declares the fork by name, but root `resolutions` swap it for a
    // registry package, so Yarn never links the workspace.
    for resolution in [
        r#""@example/fork": "npm:lodash@4""#,
        r#""@example/fork": "1.0.0""#,
        r#""@example/app/@example/fork": "npm:@other/fork@1""#,
    ] {
        // Berry: Yarn 1 ignores the unglobbed parent selector for a
        // workspace (`classic_parent_resolution_without_glob_keeps_workspace_edge`).
        let dir = alias_workspace(
            r#"{ "@example/fork": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@4.14.1", "resolutions": {{ {resolution} }}"#),
        );
        assert!(
            app_dependencies(&workspace_graph(&dir)).is_empty(),
            "{resolution}"
        );
    }
    // `workspace:*` keeps it on the workspace.
    let dir = alias_workspace(
        r#"{ "@example/fork": "^1.0.0" }"#,
        r#", "resolutions": { "@example/fork": "workspace:*" }"#,
    );
    assert_eq!(
        app_dependencies(&workspace_graph(&dir)),
        vec!["@example/fork"]
    );
}

#[test]
fn lockfile_walk_scopes_parent_patterns_to_the_installed_package() {
    // `ext` installs `middle` through the alias `mid-alias`. Yarn checks a
    // parent pattern against the installed locator (`middle@npm:1.0.0`),
    // not the alias that declared it.
    let aliased = TRANSITIVE_LOCKFILE
        .replace(
            "    middle: \"npm:^1.0.0\"",
            "    mid-alias: \"npm:middle@^1.0.0\"",
        )
        .replace("\"middle@npm:^1.0.0\":", "\"mid-alias@npm:middle@^1.0.0\":");
    assert_ne!(aliased, TRANSITIVE_LOCKFILE);

    for resolution in [
        r#""middle/other-pkg": "workspace:packages/fork""#,
        r#""middle@1.0.0/other-pkg": "workspace:packages/fork""#,
    ] {
        assert_eq!(
            lockfile_walk_dependencies(resolution, &aliased),
            vec!["@example/fork"],
            "{resolution}"
        );
    }
    assert!(lockfile_walk_dependencies(
        r#""mid-alias/other-pkg": "workspace:packages/fork""#,
        &aliased
    )
    .is_empty());
}

#[test]
fn lockfile_walk_follows_outside_replacements() {
    // `"ext": "2.0.0"` replaces the app's `ext@^1.0.0`. The app's entry still
    // lists `npm:^1.0.0`, but Yarn records only the replacement's entry.
    let replaced = TRANSITIVE_LOCKFILE.replace(
        "\"ext@npm:^1.0.0\":\n  version: 1.0.0\n  resolution: \"ext@npm:1.0.0\"",
        "\"ext@npm:2.0.0\":\n  version: 2.0.0\n  resolution: \"ext@npm:2.0.0\"",
    );
    assert_ne!(replaced, TRANSITIVE_LOCKFILE);
    let resolutions = r#""ext": "2.0.0", "other-pkg": "workspace:packages/fork""#;
    assert_eq!(
        lockfile_walk_dependencies(resolutions, &replaced),
        vec!["@example/fork"]
    );

    // When another package keeps the original `ext@npm:^1.0.0` entry, the
    // walk must still follow the replacement, which reaches no redirect.
    let both = TRANSITIVE_LOCKFILE.to_string()
        + r#"
"ext@npm:2.0.0":
  version: 2.0.0
  resolution: "ext@npm:2.0.0"
  checksum: 10c0/ext2
  languageName: node
  linkType: hard
"#;
    assert!(lockfile_walk_dependencies(resolutions, &both).is_empty());

    // A replacement missing from the lockfile ends the branch.
    assert!(lockfile_walk_dependencies(
        r#""ext": "3.0.0", "other-pkg": "workspace:packages/fork""#,
        TRANSITIVE_LOCKFILE
    )
    .is_empty());
}

/// A key listed in `optionalDependencies` too is optional to Yarn
/// (`dependenciesMeta.ext.optional`), so neither the manifest pass nor the
/// walk's first hop may use it.
#[test]
fn dependency_repeated_in_optional_dependencies_adds_no_edge() {
    let resolutions = r#", "resolutions": { "other-pkg": "workspace:packages/fork" }"#;
    for field in ["dependencies", "devDependencies"] {
        // Through the lockfile walk.
        let dir = alias_workspace("{}", resolutions);
        write(
            dir.path().join("packages/app/package.json"),
            &format!(
                r#"{{ "name": "@example/app", "{field}": {{ "ext": "^1.0.0" }}, "optionalDependencies": {{ "ext": "^1.0.0" }} }}"#
            ),
        );
        let lockfile = parse_lockfile(TRANSITIVE_LOCKFILE).expect("parse lockfile");
        let graph =
            PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
                .expect("build graph");
        assert!(app_dependencies(&graph).is_empty(), "walk via {field}");

        // Through the manifest pass.
        let dir = alias_workspace("{}", "");
        write(
            dir.path().join("packages/app/package.json"),
            &format!(
                r#"{{ "name": "@example/app", "{field}": {{ "@example/fork": "*" }}, "optionalDependencies": {{ "@example/fork": "*" }} }}"#
            ),
        );
        assert!(
            app_dependencies(&workspace_graph(&dir)).is_empty(),
            "manifest via {field}"
        );
    }
}

#[test]
fn lockfile_walk_skips_optional_only_dependencies() {
    // Yarn lists optional dependencies in the workspace's lockfile entry
    // like regular ones; graph edges come from `dependencies` and
    // `devDependencies` only.
    let resolutions = r#", "resolutions": { "other-pkg": "workspace:packages/fork" }"#;
    for (field, expected) in [
        ("optionalDependencies", vec![]),
        ("devDependencies", vec!["@example/fork"]),
    ] {
        let dir = alias_workspace("{}", resolutions);
        write(
            dir.path().join("packages/app/package.json"),
            &format!(r#"{{ "name": "@example/app", "{field}": {{ "ext": "^1.0.0" }} }}"#),
        );
        let lockfile = parse_lockfile(TRANSITIVE_LOCKFILE).expect("parse lockfile");
        let graph =
            PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
                .expect("build graph");
        assert_eq!(app_dependencies(&graph), expected, "{field}");
    }
}

#[test]
fn resolution_override_reports_workspace_and_replacement_targets() {
    let dir = alias_workspace(
        r#"{ "leaf": "^1.0.0", "ext": "^1.0.0", "plain": "^1.0.0" }"#,
        r#", "packageManager": "yarn@4.14.1", "resolutions": { "leaf": "workspace:packages/fork", "@example/app/ext": "2.0.0" }"#,
    );
    let graph = workspace_graph(&dir);
    let app = PackageName::from("@example/app");

    assert_eq!(
        graph.resolution_override(&app, "leaf", "^1.0.0"),
        Some(ResolutionOverride::Workspace("@example/fork".into()))
    );
    assert_eq!(
        graph.resolution_override(&app, "ext", "^1.0.0"),
        Some(ResolutionOverride::Replacement("2.0.0".into()))
    );
    assert_eq!(graph.resolution_override(&app, "plain", "^1.0.0"), None);
    assert_eq!(
        graph.resolution_override(&PackageName::from("@example/fork"), "ext", "^1.0.0"),
        None
    );
}

/// Berry lockfile for `hf: npm:@example/fork@^4` and
/// `hf1: npm:@example/fork@^1` beside the local `@example/fork@1.0.0`, shaped
/// like the one Yarn 4.14.1 writes: `^1` links the workspace, `^4` installs
/// the registry package.
const ALIAS_RANGE_LOCKFILE: &str = r#"__metadata:
  version: 9
  cacheKey: 10c0

"@example/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@example/app@workspace:packages/app"
  dependencies:
    hf: "npm:@example/fork@^4"
    hf1: "npm:@example/fork@^1"

"@example/fork@workspace:packages/fork, hf1@npm:@example/fork@^1":
  version: 0.0.0-use.local
  resolution: "@example/fork@workspace:packages/fork"

"hf@npm:@example/fork@^4":
  version: 4.0.0
  resolution: "@example/fork@npm:4.0.0"
"#;

#[test]
fn npm_alias_the_lockfile_installs_from_the_registry_adds_no_edge() {
    let dir = alias_workspace(r#"{ "hf": "npm:@example/fork@^4" }"#, "");
    // Without a lockfile the name match is all there is to go on.
    assert_eq!(app_dependencies(&workspace_graph(&dir)), ["@example/fork"]);

    write(dir.path().join("yarn.lock"), ALIAS_RANGE_LOCKFILE);
    assert!(app_dependencies(&workspace_graph(&dir)).is_empty());

    let dir = alias_workspace(r#"{ "hf1": "npm:@example/fork@^1" }"#, "");
    write(dir.path().join("yarn.lock"), ALIAS_RANGE_LOCKFILE);
    assert_eq!(app_dependencies(&workspace_graph(&dir)), ["@example/fork"]);
}

#[test]
fn lockfile_walk_without_locator_matches_parent_by_reached_name() {
    // An entry with no `resolution:` gives no locator, so the walk falls back
    // to the name it reached the package by. A name-only parent still
    // matches; a parent reference can't be checked, so it doesn't.
    let no_locator = TRANSITIVE_LOCKFILE.replace("  resolution: \"middle@npm:1.0.0\"\n", "");
    assert_ne!(no_locator, TRANSITIVE_LOCKFILE);

    assert_eq!(
        lockfile_walk_dependencies(
            r#""middle/other-pkg": "workspace:packages/fork""#,
            &no_locator
        ),
        vec!["@example/fork"]
    );
    assert!(lockfile_walk_dependencies(
        r#""middle@1.0.0/other-pkg": "workspace:packages/fork""#,
        &no_locator
    )
    .is_empty());
}

/// Root `resolutions` that alias a dependency to `npm:<workspace>@<range>`
/// link the workspace only when the lockfile says so; Yarn 4.14.1 installs
/// `hf@npm:@example/fork@^4` from the registry next to a local 1.0.0.
#[test]
fn root_resolution_npm_alias_follows_the_lockfile() {
    let app = PackageName::from("@example/app");
    let dir = alias_workspace(
        r#"{ "hf": "^1", "hf1": "^1" }"#,
        r#", "resolutions": { "hf": "npm:@example/fork@^4" }"#,
    );
    assert_eq!(app_dependencies(&workspace_graph(&dir)), ["@example/fork"]);
    write(dir.path().join("yarn.lock"), ALIAS_RANGE_LOCKFILE);
    let graph = workspace_graph(&dir);
    assert!(app_dependencies(&graph).is_empty());
    assert_eq!(
        graph.resolution_override(&app, "hf", "^1"),
        Some(ResolutionOverride::Replacement(
            "npm:@example/fork@^4".into()
        ))
    );

    let dir = alias_workspace(
        r#"{ "hf1": "^1" }"#,
        r#", "resolutions": { "hf1": "npm:@example/fork@^1" }"#,
    );
    write(dir.path().join("yarn.lock"), ALIAS_RANGE_LOCKFILE);
    let graph = workspace_graph(&dir);
    assert_eq!(app_dependencies(&graph), ["@example/fork"]);
    assert_eq!(
        graph.resolution_override(&app, "hf1", "^1"),
        Some(ResolutionOverride::Workspace("@example/fork".into()))
    );
}

/// Yarn Berry ignores a `**/` entry (YN0057), so the later plain entry
/// decides; Yarn 1 applies the first match, `**/` included.
#[test]
fn glob_resolution_shadows_later_entries_only_for_yarn_1() {
    let resolutions = r#""resolutions": { "**/leaf": "9.9.9", "leaf": "workspace:packages/fork" }"#;
    let berry = alias_workspace(
        r#"{ "leaf": "^1.0.0" }"#,
        &format!(r#", "packageManager": "yarn@4.14.1", {resolutions}"#),
    );
    assert_eq!(
        app_dependencies(&workspace_graph(&berry)),
        ["@example/fork"]
    );

    let classic = alias_workspace(
        r#"{ "leaf": "^1.0.0" }"#,
        &format!(r#", "packageManager": "yarn@1.22.22", {resolutions}"#),
    );
    assert!(app_dependencies(&workspace_graph(&classic)).is_empty());
}

#[test]
fn resolution_override_at_covers_members_and_an_unnamed_root() {
    let dir = alias_workspace(
        r#"{ "left-pad": "^1.0.0" }"#,
        r#", "packageManager": "yarn@4.14.1", "resolutions": { "left-pad": "1.3.0", "other-pkg": "workspace:packages/fork" }"#,
    );
    let root = dir.path();
    let graph = workspace_graph(&dir);
    let replacement = Some(ResolutionOverride::Replacement("1.3.0".into()));
    assert_eq!(
        graph.resolution_override_at(&root.join("packages/app"), "left-pad", "^1.0.0"),
        replacement
    );
    // The root (`alias-repro`) isn't a graph node; it is matched by path,
    // spelled any way that normalizes to the root.
    assert_eq!(
        graph.resolution_override_at(root, "left-pad", "^1.0.0"),
        replacement
    );
    assert_eq!(
        graph.resolution_override_at(&root.join("packages/.."), "left-pad", "^1.0.0"),
        replacement
    );
    assert_eq!(
        graph.resolution_override_at(root, "other-pkg", "^1.0.0"),
        Some(ResolutionOverride::Workspace("@example/fork".into()))
    );
    assert_eq!(graph.resolution_override_at(root, "chalk", "^4"), None);
    assert_eq!(
        graph.resolution_override_at(&root.join("elsewhere"), "left-pad", "^1.0.0"),
        None
    );
    // Without a workspace root no `resolutions` are read.
    let rootless = PackageGraph::build(nodes(root)).expect("graph");
    assert_eq!(
        rootless.resolution_override_at(root, "left-pad", "^1.0.0"),
        None
    );
}

/// A package that aliases itself, directly or by path, would otherwise get
/// an edge to itself and a cycle in the task graph.
#[test]
fn direct_alias_to_declaring_package_adds_no_edge() {
    for (key, spec) in [
        ("self-alias", "workspace:packages/app"),
        ("self-alias", "npm:@example/app@*"),
        ("@example/app", "workspace:*"),
    ] {
        let dir = alias_workspace("{}", "");
        write(
            dir.path().join("packages/app/package.json"),
            &format!(
                r#"{{ "name": "@example/app", "version": "1.0.0", "dependencies": {{ "{key}": "{spec}" }} }}"#
            ),
        );
        let graph = workspace_graph(&dir);
        assert_eq!(graph.as_graph().edge_count(), 0, "{key}: {spec}");
        graph.topological_order().expect("no cycle");
    }
}

/// Berry spreads `devDependencies` over `dependencies`, so a key in both
/// installs the `devDependencies` range only.
#[test]
fn dev_dependency_range_wins_over_dependency_range() {
    for (dependency, dev_dependency, expected) in [
        (
            "npm:@example/fork@1.0.0",
            "npm:lodash@4",
            Vec::<&str>::new(),
        ),
        (
            "npm:lodash@4",
            "npm:@example/fork@1.0.0",
            vec!["@example/fork"],
        ),
    ] {
        let dir = alias_workspace("{}", "");
        write(
            dir.path().join("packages/app/package.json"),
            &format!(
                r#"{{ "name": "@example/app", "dependencies": {{ "x": "{dependency}" }}, "devDependencies": {{ "x": "{dev_dependency}" }} }}"#
            ),
        );
        assert_eq!(
            app_dependencies(&workspace_graph(&dir)),
            expected,
            "{dependency} / {dev_dependency}"
        );
    }
}

/// After the manifest range changes, the workspace's lockfile entry still
/// lists the old one until the next install; what it led to is stale.
#[test]
fn lockfile_walk_skips_first_hop_the_manifest_no_longer_declares() {
    let resolution = r#""other-pkg": "workspace:packages/fork""#;
    for declared in [r#"{ "ext": "^1.0.0" }"#, r#"{ "ext": "npm:^1.0.0" }"#] {
        assert_eq!(
            lockfile_walk_dependencies_declaring(declared, resolution, TRANSITIVE_LOCKFILE),
            vec!["@example/fork"],
            "{declared}"
        );
    }
    assert!(lockfile_walk_dependencies_declaring(
        r#"{ "ext": "^2.0.0" }"#,
        resolution,
        TRANSITIVE_LOCKFILE
    )
    .is_empty());
}

/// Parent-scoped entries name the root by its ident: its `name`, or
/// `root-workspace-0b6124` from Berry when it has none.
#[test]
fn parent_scoped_resolution_targets_the_root_by_its_ident() {
    let replacement = Some(ResolutionOverride::Replacement("1.3.0".into()));
    for (name, pattern, expected) in [
        ("", "root-workspace-0b6124/left-pad", replacement.clone()),
        ("", "left-pad", replacement.clone()),
        ("", "other/left-pad", None),
        (
            r#""name": "named-root", "#,
            "named-root/left-pad",
            replacement.clone(),
        ),
        (
            r#""name": "named-root", "#,
            "root-workspace-0b6124/left-pad",
            None,
        ),
    ] {
        let dir = alias_workspace("{}", "");
        write(
            dir.path().join("package.json"),
            &format!(
                r#"{{ {name}"workspaces": ["packages/*"], "packageManager": "yarn@4.14.1", "resolutions": {{ "{pattern}": "1.3.0" }} }}"#
            ),
        );
        let graph = workspace_graph(&dir);
        assert_eq!(
            graph.resolution_override_at(dir.path(), "left-pad", "^1.0.0"),
            expected,
            "{name}{pattern}"
        );
    }
}

/// Yarn 1 matches `parent/name` against the full request path, which for a
/// workspace's dependency is `workspace-aggregator-<uuid>/<parent>/<name>`.
/// With 1.22.22, `"@example/app/@example/fork": "4.0.0"` leaves the local
/// workspace linked, so the edge stays; `**/` makes it match and replace.
#[test]
fn classic_parent_resolution_without_glob_keeps_workspace_edge() {
    for (resolution, expected) in [
        (
            r#""@example/app/@example/fork": "4.0.0""#,
            vec!["@example/fork"],
        ),
        (r#""**/@example/app/@example/fork": "4.0.0""#, vec![]),
    ] {
        let dir = alias_workspace(
            r#"{ "@example/fork": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@1.22.22", "resolutions": {{ {resolution} }}"#),
        );
        assert_eq!(
            app_dependencies(&workspace_graph(&dir)),
            expected,
            "{resolution}"
        );
    }
}

/// Yarn 1 minimatches the parent segment, so `**/@example/a*/...` applies
/// under `@example/app` and replaces the local workspace (1.22.22 installs
/// the registry package for `**/app*/has-flag`). A literal parent without
/// `**/` still misses the aggregator-prefixed path.
#[test]
fn classic_parent_glob_matches_like_minimatch() {
    for (resolution, expected) in [
        (r#""**/@example/a*/@example/fork": "4.0.0""#, vec![]),
        (r#""**/@example/{app,x}/@example/fork": "4.0.0""#, vec![]),
        (r#""**/app/@example/fork": "4.0.0""#, vec![]),
        (
            r#""**/@example/lib*/@example/fork": "4.0.0""#,
            vec!["@example/fork"],
        ),
        (
            r#""@example/a*/@example/fork": "4.0.0""#,
            vec!["@example/fork"],
        ),
    ] {
        let dir = alias_workspace(
            r#"{ "@example/fork": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@1.22.22", "resolutions": {{ {resolution} }}"#),
        );
        assert_eq!(
            app_dependencies(&workspace_graph(&dir)),
            expected,
            "{resolution}"
        );
    }
}

/// Yarn 1.22.22 drops a resolution whose value is neither a semver range nor
/// a specifier it can fetch (`invalidResolutionVersion`) and keeps the local
/// workspace; checked for `latest`, `workspace:` and `portal:`. Berry
/// accepts the tag and installs from the registry.
#[test]
fn classic_ignores_resolution_values_it_rejects() {
    for value in ["latest", "workspace:packages/other", "portal:./vendor/fork"] {
        let classic = alias_workspace(
            r#"{ "@example/fork": "^1.0.0" }"#,
            &format!(
                r#", "packageManager": "yarn@1.22.22", "resolutions": {{ "@example/fork": "{value}" }}"#
            ),
        );
        assert_eq!(
            app_dependencies(&workspace_graph(&classic)),
            ["@example/fork"],
            "{value}"
        );
    }
    let classic = alias_workspace(
        r#"{ "@example/fork": "^1.0.0" }"#,
        r#", "packageManager": "yarn@1.22.22", "resolutions": { "@example/fork": "4.0.0" }"#,
    );
    assert!(app_dependencies(&workspace_graph(&classic)).is_empty());
    let berry = alias_workspace(
        r#"{ "@example/fork": "^1.0.0" }"#,
        r#", "packageManager": "yarn@4.14.1", "resolutions": { "@example/fork": "latest" }"#,
    );
    assert!(app_dependencies(&workspace_graph(&berry)).is_empty());
}

/// `JSON.parse` keeps a repeated key's last value at its first position, so
/// the earlier plain `leaf` entry still comes before the parent-scoped one.
#[test]
fn repeated_resolution_key_keeps_last_value_at_first_position() {
    for (resolutions, expected) in [
        (
            r#"{ "leaf": "workspace:packages/fork", "leaf": "1.3.0" }"#,
            vec![],
        ),
        (
            r#"{ "leaf": "1.3.0", "leaf": "workspace:packages/fork" }"#,
            vec!["@example/fork"],
        ),
        (
            r#"{ "leaf": "1.3.0", "@example/app/leaf": "workspace:packages/fork", "leaf": "1.3.1" }"#,
            vec![],
        ),
    ] {
        let dir = alias_workspace(
            r#"{ "leaf": "^1.0.0" }"#,
            &format!(r#", "packageManager": "yarn@4.14.1", "resolutions": {resolutions}"#),
        );
        assert_eq!(
            app_dependencies(&workspace_graph(&dir)),
            expected,
            "{resolutions}"
        );
    }
}

/// A Berry lockfile passed to `build_with` selects Berry rules when neither
/// `packageManager` nor an on-disk `yarn.lock` says which Yarn installed,
/// so the ranged `leaf@^1.0.0` entry, which Yarn 1 ignores, applies.
#[test]
fn supplied_berry_lockfile_selects_berry_resolution_rules() {
    let dir = alias_workspace(
        r#"{ "leaf": "^1.0.0" }"#,
        r#", "resolutions": { "leaf@^1.0.0": "workspace:packages/fork" }"#,
    );
    assert!(app_dependencies(&workspace_graph(&dir)).is_empty());

    let lockfile =
        parse_lockfile("__metadata:\n  version: 8\n  cacheKey: 10\n").expect("parse lockfile");
    let graph =
        PackageGraph::build_with(nodes(dir.path()), Some(dir.path()), Some(lockfile.as_ref()))
            .expect("build graph");
    assert_eq!(app_dependencies(&graph), ["@example/fork"]);
}

/// Below an installed package, Berry matches a parent-scoped entry against
/// the parent's locator, and unscoped entries apply under any parent.
#[test]
fn dependency_override_matches_installed_parents_berry() {
    let dir = alias_workspace(
        "{}",
        r#", "packageManager": "yarn@4.14.1", "resolutions": { "ext/leaf": "3.0.0", "twig": "workspace:packages/fork" }"#,
    );
    let graph = workspace_graph(&dir);

    assert_eq!(
        graph.dependency_override("ext@npm:2.0.0", "leaf", "^1.0.0"),
        Some(ResolutionOverride::Replacement("3.0.0".into()))
    );
    assert_eq!(
        graph.dependency_override("other@npm:2.0.0", "leaf", "^1.0.0"),
        None
    );
    assert_eq!(
        graph.dependency_override("other@npm:2.0.0", "twig", "^1.0.0"),
        Some(ResolutionOverride::Workspace("@example/fork".into()))
    );
    assert_eq!(
        graph.dependency_override("ext@npm:2.0.0", "plain", "^1.0.0"),
        None
    );
}

/// Yarn 1 identifies an installed parent as `name@version` and only applies
/// parent-scoped entries written with a `**/` glob.
#[test]
fn dependency_override_matches_installed_parents_classic() {
    let dir = alias_workspace(
        "{}",
        r#", "packageManager": "yarn@1.22.22", "resolutions": { "**/e*t/leaf": "3.0.0", "ext/twig": "4.0.0" }"#,
    );
    let graph = workspace_graph(&dir);

    assert_eq!(
        graph.dependency_override("ext@2.0.0", "leaf", "^1.0.0"),
        Some(ResolutionOverride::Replacement("3.0.0".into()))
    );
    assert_eq!(
        graph.dependency_override("other@2.0.0", "leaf", "^1.0.0"),
        None
    );
    assert_eq!(
        graph.dependency_override("ext@2.0.0", "twig", "^1.0.0"),
        None
    );
}

fn app_bindings(graph: &PackageGraph) -> Vec<(String, String)> {
    graph
        .workspace_dependency_bindings(&PackageName::from("@example/app"))
        .map(|(key, target)| (key.to_owned(), target.to_string()))
        .collect()
}

#[test]
fn workspace_dependency_bindings_is_empty_for_unknown_package() {
    let dir = alias_workspace(r#"{ "forked": "workspace:packages/fork" }"#, "");
    let graph = workspace_graph(&dir);

    assert_eq!(
        graph
            .workspace_dependency_bindings(&PackageName::from("@example/missing"))
            .count(),
        0
    );
    // A package without workspace dependencies has no bindings either.
    assert_eq!(
        graph
            .workspace_dependency_bindings(&PackageName::from("@example/fork"))
            .count(),
        0
    );
}

#[test]
fn workspace_dependency_bindings_exclude_lockfile_redirect_edges() {
    let dir = transitive_workspace();
    write(dir.path().join("yarn.lock"), TRANSITIVE_LOCKFILE);

    let graph = workspace_graph(&dir);

    // The redirect below `ext` is a graph edge but has no declared name.
    assert_eq!(app_dependencies(&graph), vec!["@example/fork"]);
    assert!(app_bindings(&graph).is_empty());
}

#[test]
fn workspace_dependency_bindings_keep_the_declared_alias_key() {
    let dir = alias_workspace(r#"{ "forked": "workspace:packages/fork" }"#, "");

    assert_eq!(
        app_bindings(&workspace_graph(&dir)),
        vec![("forked".to_owned(), "@example/fork".to_owned())]
    );
}

#[test]
fn workspace_dependency_bindings_keep_many_to_one_targets_in_key_order() {
    // Declared out of order; three keys bind the same workspace.
    let dir = alias_workspace(
        r#"{
            "zeta": "workspace:packages/fork",
            "@example/fork": "^1.0.0",
            "alpha": "npm:@example/fork@1.0.0"
        }"#,
        "",
    );

    let fork = "@example/fork".to_owned();
    assert_eq!(
        app_bindings(&workspace_graph(&dir)),
        vec![
            ("@example/fork".to_owned(), fork.clone()),
            ("alpha".to_owned(), fork.clone()),
            ("zeta".to_owned(), fork),
        ]
    );
}

/// Portal aliases use the target manifest name, not the declared install key.
#[test]
fn portal_workspace_dependencies_preserve_declared_bindings() {
    for (dependencies, root_extra) in [
        (r#"{"@types/demo":"portal:../fork"}"#, ""),
        (
            r#"{"@types/demo":"workspace:packages/fork"}"#,
            r#", "packageManager":"yarn@4.18.1", "resolutions":{"@types/demo":"portal:./packages/fork"}"#,
        ),
        (
            r#"{"@types/demo":"^1.0.0"}"#,
            r#", "packageManager":"yarn@4.18.1", "resolutions":{"@example/app/@types/demo":"portal:./packages/fork"}"#,
        ),
    ] {
        let dir = alias_workspace(dependencies, root_extra);
        let graph = workspace_graph(&dir);
        assert_eq!(app_dependencies(&graph), ["@example/fork"]);
        assert_eq!(
            app_bindings(&graph),
            [("@types/demo".to_owned(), "@example/fork".to_owned())]
        );
    }
}

#[test]
fn portal_to_ordinary_directory_does_not_use_workspace_named_key() {
    for (dependencies, root_extra) in [
        (r#"{"@example/fork":"portal:../../vendor/fork"}"#, ""),
        (
            r#"{"@example/fork":"workspace:*"}"#,
            r#", "packageManager":"yarn@4.18.1", "resolutions":{"@example/fork":"portal:./vendor/fork"}"#,
        ),
    ] {
        let dir = alias_workspace(dependencies, root_extra);
        write(
            dir.path().join("vendor/fork/package.json"),
            r#"{"name":"@example/fork"}"#,
        );
        assert!(app_dependencies(&workspace_graph(&dir)).is_empty());
    }
}

#[test]
fn portal_workspace_redirect_keeps_alias_context_workspace_children() {
    let dir = alias_workspace(
        r#"{"left-pad":"^1"}"#,
        r#", "packageManager":"yarn@4.18.1", "resolutions":{"left-pad":"portal:./packages/fork","left-pad/other-pkg":"workspace:packages/leaf-fork"}"#,
    );
    write(
        dir.path().join("packages/fork/package.json"),
        r#"{"name":"@example/fork","dependencies":{"other-pkg":"^1"}}"#,
    );
    write(
        dir.path().join("packages/leaf-fork/package.json"),
        r#"{"name":"@example/leaf-fork"}"#,
    );
    write(
        dir.path().join("yarn.lock"),
        r#"__metadata:
  version: 8
  cacheKey: 10

"@example/app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "@example/app@workspace:packages/app"
  dependencies:
    left-pad: "npm:^1"

"left-pad@portal:./packages/fork::locator=alias-repro%40workspace%3A.":
  version: 0.0.0-use.local
  resolution: "left-pad@portal:./packages/fork::locator=alias-repro%40workspace%3A."
  dependencies:
    other-pkg: "npm:^1"
"#,
    );
    let mut packages = nodes(dir.path());
    packages.push(PackageNode::new(
        "@example/leaf-fork".into(),
        dir.path().join("packages/leaf-fork"),
    ));
    let graph = PackageGraph::build_for_workspace(packages, dir.path()).unwrap();
    assert_eq!(
        app_dependencies(&graph),
        ["@example/fork", "@example/leaf-fork"]
    );
}

#[test]
fn encoded_portal_paths_add_manifest_named_edges() {
    for (dependencies, root_extra) in [
        (r#"{"@example/fork":"portal:../fork%20dir"}"#, ""),
        (
            r#"{"alias":"^1"}"#,
            r#", "packageManager":"yarn@4.18.1", "resolutions":{"alias":"portal:./packages/fork%20dir"}"#,
        ),
    ] {
        let dir = alias_workspace(dependencies, root_extra);
        let renamed = dir.path().join("packages/fork dir");
        fs::rename(dir.path().join("packages/fork"), &renamed).unwrap();
        let mut packages = nodes(dir.path());
        packages[1].path = renamed;
        let graph = PackageGraph::build_for_workspace(packages, dir.path()).unwrap();
        assert_eq!(app_dependencies(&graph), ["@example/fork"]);
    }
}

#[test]
fn portal_source_selector_preserves_same_name_and_resolution_edges() {
    for (dependencies, root_extra) in [
        (r#"{"@example/fork":"portal:ignored#../fork"}"#, ""),
        (
            r#"{"alias":"^1"}"#,
            r#", "packageManager":"yarn@4.18.1", "resolutions":{"alias":"portal:ignored#./packages/fork"}"#,
        ),
        (
            r#"{"@example/fork":"portal:ignored#./packages/fork::locator=alias-repro%40workspace%3A."}"#,
            "",
        ),
    ] {
        let dir = alias_workspace(dependencies, root_extra);
        let graph = workspace_graph(&dir);
        assert_eq!(app_dependencies(&graph), ["@example/fork"]);
        if !root_extra.is_empty() {
            assert_eq!(
                graph.resolution_override(&PackageName::from("@example/app"), "alias", "^1"),
                Some(ResolutionOverride::WorkspacePortal {
                    target: PackageName::from("@example/fork"),
                    replacement: "portal:ignored#./packages/fork".to_owned(),
                })
            );
        }
    }
}
