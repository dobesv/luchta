use std::{
    fs,
    path::{Path, PathBuf},
};

use luchta_types::{PackageName, ROOT_PACKAGE_NAME};
use luchta_workspace::{PackageGraph, PackageNode};
use tempfile::TempDir;

use super::{NormalizedInputs, WorkerInputNormalizer};
use crate::{expand_input_patterns, InputExpansionError};

const ROOT: &str = "repo";
const APP: &str = "@org/app";

/// A workspace in `<temp>/repo`, so files can also be placed outside it.
struct Workspace {
    temp: TempDir,
    packages: Vec<PackageNode>,
}

impl Workspace {
    /// `@org/app` and `@org/tsconfig` are siblings, and `@org/nested` lives
    /// inside `@org/tsconfig`.
    fn new() -> Self {
        let workspace = Self {
            temp: TempDir::new().expect("temp dir"),
            packages: Vec::new(),
        };
        workspace
            .with_package(APP, "packages/app")
            .with_package("@org/tsconfig", "packages/tsconfig")
            .with_package("@org/nested", "packages/tsconfig/nested")
    }

    fn with_package(mut self, name: &str, dir: &str) -> Self {
        let path = self.root().join(dir);
        fs::create_dir_all(&path).expect("create package");
        let manifest = format!(r#"{{"name":"{name}"}}"#);
        fs::write(path.join("package.json"), manifest).expect("write manifest");
        self.packages.push(PackageNode::new(name.into(), path));
        self
    }

    fn root(&self) -> PathBuf {
        self.temp.path().join(ROOT)
    }

    fn write(&self, path: &str, contents: &str) {
        let path = self.root().join(path);
        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, contents).expect("write file");
    }

    #[cfg(unix)]
    fn link(&self, target: &str, link: &str) {
        let link = self.root().join(link);
        fs::create_dir_all(link.parent().expect("parent")).expect("create parent");
        std::os::unix::fs::symlink(self.root().join(target), link).expect("symlink");
    }

    fn graph(&self) -> PackageGraph {
        PackageGraph::build_for_workspace(self.packages.clone(), &self.root()).expect("graph")
    }

    /// Normalizes `reported` for `package`, with `declared` in the task's
    /// definition.
    fn normalize(&self, package: &str, declared: &[&str], reported: &[&str]) -> Vec<String> {
        self.normalize_all(package, declared, reported).patterns
    }

    fn normalize_all(
        &self,
        package: &str,
        declared: &[&str],
        reported: &[&str],
    ) -> NormalizedInputs {
        let graph = self.graph();
        WorkerInputNormalizer::new(&graph).normalize(
            &PackageName::from(package),
            &strings(declared),
            strings(reported),
        )
    }

    /// Maps inputs reported for `@org/app`, and checks that they expand.
    fn map(&self, reported: &[&str]) -> Vec<String> {
        self.map_for(APP, reported)
    }

    fn map_for(&self, package: &str, reported: &[&str]) -> Vec<String> {
        let inputs = self.normalize(package, &[], reported);
        expand_input_patterns(
            &inputs,
            &PackageName::from(package),
            &self.graph(),
            &self.root(),
        )
        .expect("mapped inputs expand");
        inputs
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

const NOTHING: [&str; 0] = [];

#[test]
fn maps_a_sibling_package_file() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/base.json", "{}");

    assert_eq!(
        workspace.map(&["../tsconfig/base.json"]),
        ["@org/tsconfig#base.json"]
    );
}

#[test]
fn the_deepest_package_containing_a_path_wins() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/nested/base.json", "{}");
    workspace.write("packages/tsconfig/nested-not/base.json", "{}");

    assert_eq!(
        workspace.map(&[
            "../tsconfig/nested/base.json",
            "../tsconfig/nested-not/base.json"
        ]),
        [
            "@org/nested#base.json",
            "@org/tsconfig#nested-not/base.json"
        ]
    );
}

#[test]
fn a_nested_package_maps_files_of_the_package_around_it() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map_for("@org/nested", &["../base.json", "../../app/src/*.ts"]),
        ["@org/tsconfig#base.json", "@org/app#src/*.ts"]
    );
}

#[test]
fn maps_files_only_the_root_contains() {
    let workspace = Workspace::new();
    workspace.write("tsconfig.base.json", "{}");

    assert_eq!(
        workspace.map(&["../../tsconfig.base.json", "../../config/*.json"]),
        ["#tsconfig.base.json", "#config/*.json"]
    );
}

#[test]
fn maps_globs_and_keeps_the_part_after_the_first_glob_segment() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map(&[
            "../tsconfig/*.json",
            "../tsconfig/src/a*/**/{b,c/d}.ts",
            "../tsconfig/{a,b/c}/*.ts",
            "../*/tsconfig.json",
            "../tsconfig/**",
        ]),
        [
            "@org/tsconfig#*.json",
            "@org/tsconfig#src/a*/**/{b,c/d}.ts",
            "@org/tsconfig#{a,b/c}/*.ts",
            "#packages/*/tsconfig.json",
            "@org/tsconfig#**",
        ]
    );
}

#[test]
fn keeps_paths_that_do_not_exist_yet() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map(&[
            "../tsconfig/later/deep/**/*.ts",
            "../tsconfig/later.json",
            "../later/../tsconfig/other.json",
        ]),
        [
            "@org/tsconfig#later/deep/**/*.ts",
            "@org/tsconfig#later.json",
            "@org/tsconfig#other.json",
        ]
    );
}

#[cfg(unix)]
#[test]
fn follows_install_links_to_workspaces() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/base.json", "{}");
    workspace.link(
        "packages/tsconfig",
        "packages/app/node_modules/@org/tsconfig",
    );
    workspace.link("packages/tsconfig", "node_modules/@org/tsconfig");

    assert_eq!(
        workspace.map(&["node_modules/@org/tsconfig/base.json"]),
        ["@org/tsconfig#base.json"]
    );
    // Hoisted to the root, with a glob in a directory that doesn't exist yet.
    assert_eq!(
        workspace.map(&["../../node_modules/@org/tsconfig/later/*.json"]),
        ["@org/tsconfig#later/*.json"]
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_file_maps_to_its_target() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/base.json", "{}");
    workspace.link("packages/tsconfig/base.json", "config/linked.json");

    assert_eq!(
        workspace.map(&["../../config/linked.json"]),
        ["@org/tsconfig#base.json"]
    );
}

#[cfg(unix)]
#[test]
fn a_symlinked_member_keeps_its_workspace_location() {
    let workspace = Workspace::new();
    let elsewhere = workspace.temp.path().join("elsewhere");
    fs::create_dir(&elsewhere).expect("create elsewhere");
    fs::write(elsewhere.join("package.json"), r#"{"name":"@org/linked"}"#).expect("manifest");
    workspace.link("../elsewhere", "packages/linked");
    let workspace = workspace.with_package("@org/linked", "packages/linked");

    assert_eq!(
        workspace.map(&["../linked/base.json"]),
        ["@org/linked#base.json"]
    );
    // Its own `..` leads to its siblings in the workspace, not to what
    // surrounds the directory it links to.
    assert_eq!(
        workspace.map_for("@org/linked", &["../tsconfig/base.json"]),
        ["@org/tsconfig#base.json"]
    );
}

#[test]
fn drops_paths_outside_the_workspace() {
    let workspace = Workspace::new();
    fs::write(workspace.temp.path().join("outside.json"), "{}").expect("outside file");

    assert_eq!(
        workspace.map(&[
            "../../../outside.json",
            "../../../later/**/*.json",
            // A prefix of the root's name isn't the root.
            "../../../repo-other/a.json",
            "../../../../../../../../../../../../etc/hosts",
        ]),
        NOTHING
    );
}

#[test]
fn drops_installed_packages() {
    let workspace = Workspace::new();
    workspace.write("packages/app/node_modules/@tsconfig/node20/a.json", "{}");
    workspace.write("node_modules/@tsconfig/strictest/a.json", "{}");
    workspace.write(".yarn/cache/foo.zip", "not a directory");

    assert_eq!(
        workspace.map(&[
            "node_modules/@tsconfig/node20/a.json",
            "node_modules/@tsconfig/missing/a.json",
            "node_modules/@types/**",
            "src/node_modules/a.json",
            "../../node_modules/@tsconfig/strictest/a.json",
            "../tsconfig/**/node_modules/*/a.json",
            "../../.yarn/cache/foo.zip/node_modules/foo/a.json",
            "../../.yarn/unplugged/foo/a.json",
            ".yarn/a.json",
        ]),
        NOTHING
    );
}

#[test]
fn a_checkout_below_node_modules_still_maps() {
    let temp = TempDir::new().expect("temp dir");
    let root = temp.path().join("node_modules/repo");
    let packages = ["app", "lib"].map(|name| {
        let path = root.join(name);
        fs::create_dir_all(&path).expect("create package");
        let manifest = format!(r#"{{"name":"{name}"}}"#);
        fs::write(path.join("package.json"), manifest).expect("manifest");
        PackageNode::new(name.into(), path)
    });
    let graph = PackageGraph::build_for_workspace(packages.to_vec(), &root).expect("graph");

    let inputs = WorkerInputNormalizer::new(&graph).normalize(
        &PackageName::from("app"),
        &[],
        strings(&["../lib/a.json"]),
    );

    assert_eq!(inputs.patterns, ["lib#a.json"]);
}

#[test]
fn drops_escaping_exclusions_and_keeps_the_others() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map(&[
            "src/**",
            "!../tsconfig/a.json",
            "!../../../outside/**",
            "!src/generated/**",
            "!node_modules/**",
        ]),
        ["src/**", "!src/generated/**", "!node_modules/**"]
    );
}

#[test]
fn leaves_declared_entries_and_input_patterns_alone() {
    let workspace = Workspace::new();
    let declared = ["node_modules/foo/a.json", "!../tsconfig/a.json", "src/**"];
    let prefixed = [
        "#tsconfig.base.json",
        "#node_modules/foo/a.json",
        "@org/tsconfig#node_modules/foo/a.json",
        "^src/**",
        "^^src/**",
        "src/a#b.ts",
        "a..b/c.ts",
        "package.json",
    ];
    let reported = [&declared[..], &prefixed[..]].concat();

    assert_eq!(
        workspace.normalize(APP, &declared, &reported),
        strings(&reported)
    );
}

#[test]
fn a_declared_escape_still_fails() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/base.json", "{}");
    let declared = ["../tsconfig/base.json"];

    let inputs = workspace.normalize(APP, &declared, &["../tsconfig/base.json", "src/**"]);

    assert_eq!(inputs, ["../tsconfig/base.json", "src/**"]);
    let error = expand_input_patterns(
        &inputs,
        &PackageName::from(APP),
        &workspace.graph(),
        &workspace.root(),
    )
    .expect_err("declared escape is rejected");
    assert!(matches!(error, InputExpansionError::PathEscape { .. }));
}

#[test]
fn keeps_order_and_adds_each_mapped_input_once() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map(&[
            "z.ts",
            "../tsconfig/base.json",
            "a.ts",
            "../tsconfig/./base.json",
            "../../root.json",
            "#root.json",
        ]),
        ["z.ts", "@org/tsconfig#base.json", "a.ts", "#root.json"]
    );
}

#[test]
fn a_path_back_into_the_own_package_has_no_prefix() {
    let workspace = Workspace::new();

    assert_eq!(
        workspace.map(&[
            "../app/src/*.ts",
            "../app",
            "../app/src/a#b.ts",
            "../app/!a.ts",
        ]),
        ["src/*.ts", ".", "@org/app#src/a#b.ts", "@org/app#!a.ts"]
    );
}

#[test]
fn resolves_inputs_of_root_tasks() {
    let workspace = Workspace::new();
    let reported = [
        "tsconfig.json",
        "../outside.json",
        "node_modules/foo/a.json",
        "../repo/packages/tsconfig/base.json",
        "../repo/a.json",
    ];
    let expected = ["tsconfig.json", "@org/tsconfig#base.json", "a.json"];

    assert_eq!(workspace.map_for(ROOT_PACKAGE_NAME, &reported), expected);

    // A root manifest with a name makes the root a package of the graph too.
    let named = workspace.with_package("monorepo", "");
    assert_eq!(named.map_for(ROOT_PACKAGE_NAME, &reported), expected);
    assert_eq!(named.map_for("monorepo", &reported), expected);
    assert_eq!(named.map(&["../../a.json"]), ["#a.json"]);
}

#[cfg(unix)]
#[test]
fn a_root_task_follows_an_install_link() {
    let workspace = Workspace::new();
    workspace.link("packages/tsconfig", "node_modules/@org/tsconfig");

    assert_eq!(
        workspace.map_for(ROOT_PACKAGE_NAME, &["node_modules/@org/tsconfig/base.json"]),
        ["@org/tsconfig#base.json"]
    );
}

#[cfg(unix)]
#[test]
fn escapes_glob_characters_in_resolved_directories() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/[id]/a.json", "{}");
    workspace.link("packages/tsconfig/[id]", "config");

    assert_eq!(
        workspace.map(&["../../config/a.json", "../../config/*.json"]),
        [
            r"@org/tsconfig#\[id\]/a.json",
            r"@org/tsconfig#\[id\]/*.json"
        ]
    );
}

#[test]
fn a_graph_without_a_root_changes_nothing() {
    let workspace = Workspace::new();
    let graph = PackageGraph::build(workspace.packages.clone()).expect("graph");
    let reported = strings(&["../tsconfig/base.json"]);

    let inputs = WorkerInputNormalizer::new(&graph).normalize(
        &PackageName::from(APP),
        &[],
        reported.clone(),
    );

    assert_eq!(inputs.patterns, reported);
    assert_eq!(graph.workspace_root(), None::<&Path>);
}

#[cfg(unix)]
#[test]
fn resolves_a_link_whose_name_has_escaped_glob_characters() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/base.json", "{}");
    for name in ["[a]", "b*", "c?", "{d}"] {
        workspace.link(
            "packages/tsconfig",
            &format!("packages/app/node_modules/{name}"),
        );
        let escaped = super::escape_glob(name);

        assert_eq!(
            workspace.map(&[
                &format!("node_modules/{escaped}/base.json"),
                &format!("../app/node_modules/{escaped}/*.json"),
            ]),
            ["@org/tsconfig#base.json", "@org/tsconfig#*.json"],
            "{name}"
        );
    }
}

#[test]
fn a_glob_character_after_an_escaped_backslash_is_a_glob() {
    let workspace = Workspace::new();

    let inputs = workspace.normalize_all(APP, &[], &[r"../tsconfig/a\\*.json"]);

    assert_eq!(inputs.patterns, [r"@org/tsconfig#a\\*.json"]);
    assert_eq!(inputs.literals, NOTHING);
}

#[cfg(unix)]
#[test]
fn lists_literal_paths_that_read_as_globs_once_escaped() {
    let workspace = Workspace::new();
    workspace.write("packages/tsconfig/[id]/a.json", "{}");
    workspace.link("packages/tsconfig/[id]", "config");
    let linked = r"@org/tsconfig#\[id\]/a.json";

    let inputs = workspace.normalize_all(
        APP,
        &[],
        &[
            "../../config/a.json",
            r"../tsconfig/\[id\]/missing.json",
            "../../config/*.json",
            "../tsconfig/base.json",
        ],
    );
    assert_eq!(
        inputs.literals,
        [linked, r"@org/tsconfig#\[id\]/missing.json"]
    );

    // A pattern the user wrote the same way doesn't hide the literal path.
    let inputs = workspace.normalize_all(APP, &[linked], &[linked, "../../config/a.json"]);
    assert_eq!(inputs.patterns, [linked]);
    assert_eq!(inputs.literals, [linked]);
}

#[cfg(unix)]
#[test]
fn two_packages_in_one_directory_map_to_the_first_by_path() {
    let workspace = Workspace::new().with_package("@org/z", "packages/z");
    workspace.link("packages/z", "packages/b");
    let workspace = workspace.with_package("@org/b", "packages/b");

    assert_eq!(
        workspace.map(&["../z/a.json", "../b/a.json"]),
        ["@org/b#a.json"]
    );
}

#[test]
fn drops_files_of_a_member_below_an_install_directory() {
    let workspace = Workspace::new().with_package("@org/vendored", "vendor/node_modules/vendored");

    assert_eq!(
        workspace.map(&["../../vendor/node_modules/vendored/a.json"]),
        NOTHING
    );
}
