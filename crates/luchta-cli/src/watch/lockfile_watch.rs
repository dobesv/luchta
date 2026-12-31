use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use luchta_types::PackageName;
use luchta_workspace::{PackageGraph, PackageNode};

use crate::{
    cache_ctx::{gather_pkg_dep_pairs, load_lockfile_state, IdentifiedGraph, LockfileState},
    workspace_identity::WorkspaceIdentities,
};

pub(crate) struct LockfileWatchState {
    lockfile_path: PathBuf,
    root_manifest_path: PathBuf,
    baseline: HashMap<PackageName, Vec<(String, String)>>,
}

impl LockfileWatchState {
    pub(crate) fn new(workspace_root: &Path) -> Self {
        let canonical_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        Self {
            lockfile_path: canonical_root.join("yarn.lock"),
            root_manifest_path: canonical_root.join("package.json"),
            baseline: HashMap::new(),
        }
    }

    pub(crate) fn rebuild_baseline(
        &mut self,
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) {
        self.baseline = Self::snapshot(packages, package_graph, workspace_root).unwrap_or_default();
    }

    /// Returns the packages whose resolved dependencies differ from the
    /// baseline, then makes the current state the baseline. Both come from
    /// one read of `yarn.lock`, so an edit landing between two reads can't
    /// slip into the baseline without being compared.
    pub(crate) fn advance(
        &mut self,
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) -> HashSet<PackageName> {
        let current = Self::snapshot(packages, package_graph, workspace_root);
        let affected = self.diff(packages, current.as_ref());
        self.baseline = current.unwrap_or_default();
        affected
    }

    #[cfg(test)]
    pub(crate) fn affected_packages(
        &self,
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) -> HashSet<PackageName> {
        self.diff(
            packages,
            Self::snapshot(packages, package_graph, workspace_root).as_ref(),
        )
    }

    /// Each package's resolved dependency pairs, leaving out packages whose
    /// pairs can't be gathered. `None` when `yarn.lock` is missing or
    /// doesn't parse.
    fn snapshot(
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) -> Option<HashMap<PackageName, Vec<(String, String)>>> {
        let lockfile_state = load_lockfile_state(workspace_root);
        let LockfileState::Parsed(_) = &lockfile_state else {
            return None;
        };
        // Not kept in `self`, which outlives `package_graph`.
        let graph = IdentifiedGraph {
            package_graph,
            identities: &WorkspaceIdentities::new(Vec::new()),
        };
        Some(
            packages
                .iter()
                .filter_map(|package| {
                    gather_pkg_dep_pairs(package, graph, &lockfile_state)
                        .ok()
                        .map(|pairs| (package.name.clone(), pairs))
                })
                .collect(),
        )
    }

    /// Packages whose pairs in `current` differ from the baseline; all of
    /// them when there is no usable lockfile or a package's pairs are
    /// missing.
    fn diff(
        &self,
        packages: &[PackageNode],
        current: Option<&HashMap<PackageName, Vec<(String, String)>>>,
    ) -> HashSet<PackageName> {
        packages
            .iter()
            .filter(|package| {
                current
                    .and_then(|current| current.get(&package.name))
                    .is_none_or(|pairs| self.baseline.get(&package.name) != Some(pairs))
            })
            .map(|package| package.name.clone())
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn lockfile_path(&self) -> &Path {
        &self.lockfile_path
    }

    /// Whether `changed` can move the resolved dependencies of any package:
    /// a `yarn.lock` edit, or a root manifest edit while a lockfile exists,
    /// since root `resolutions` pick which lockfile entry a range uses
    /// without necessarily touching edges or package inputs.
    pub(crate) fn needs_recheck(&self, changed: &HashSet<PathBuf>) -> bool {
        changed.contains(&self.lockfile_path)
            || (changed.contains(&self.root_manifest_path) && self.lockfile_path.exists())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::session::discover_packages_for_paths;
    use luchta_workspace::{WorkspaceDiscovery, YarnWorkspace};
    use std::collections::{BTreeSet, HashSet};
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn parsed_lockfile_bump_affects_only_changed_package() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());

        workspace.write_lockfile(&workspace.lockfile_with_versions("1.1.0", "4.0.0", "3.0.0"));

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a"]));
    }

    #[test]
    fn new_canonicalizes_non_canonical_workspace_root_for_lockfile_path() {
        let workspace = TestWorkspace::new();
        let non_canonical_root = workspace.root().join("packages").join("..");
        let state = LockfileWatchState::new(&non_canonical_root);

        assert_eq!(
            state.lockfile_path(),
            workspace.root().canonicalize().unwrap().join("yarn.lock")
        );
    }

    #[test]
    fn unchanged_lockfile_produces_empty_affected_set() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert!(
            affected.is_empty(),
            "expected no affected packages, got {affected:?}"
        );
    }

    #[test]
    fn failed_lockfile_parse_marks_all_packages_affected() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());

        workspace.write_lockfile(
            "not: [valid
yarn: lockfile",
        );

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a", "b"]));
    }

    #[test]
    fn absent_lockfile_marks_all_packages_affected() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());
        fs::remove_file(workspace.root().join("yarn.lock")).expect("remove lockfile");

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a", "b"]));
    }

    #[test]
    fn absent_to_parsed_transition_marks_packages_with_dependencies_affected() {
        let workspace = TestWorkspace::new_without_lockfile();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());
        workspace.write_default_lockfile();

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a", "b"]));
    }

    /// A DEEP transitive resolved-version change IS detected because
    /// `gather_pkg_dep_pairs` now tracks the FULL transitive closure.
    /// When `repeat-string`'s resolved version changes (3.0.0 -> 3.0.1),
    /// package `@scope/a` (which declares `left-pad` as a dependency) is marked
    /// affected. This conservative invalidation ensures cache consistency — any
    /// transitive resolved-version change invalidates the dependent package.
    #[test]
    fn deep_transitive_resolved_version_change_busts_cache() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());

        workspace.write_lockfile(&workspace.lockfile_with_versions("1.0.0", "4.0.0", "3.0.1"));

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        // @scope/a declares left-pad; left-pad depends on repeat-string transitively.
        // When repeat-string's resolved version changes, @scope/a must be marked affected.
        assert_eq!(affected, package_set(["@scope/a"]));
    }

    /// Editing root `resolutions` swaps the lockfile entry a range resolves
    /// to; with `yarn.lock` untouched, only the root manifest changed.
    #[test]
    fn root_resolutions_edit_affects_package_using_the_dependency() {
        let workspace = TestWorkspace::new();
        let mut lockfile = workspace.lockfile_with_versions("1.0.0", "4.0.0", "3.0.0");
        lockfile.push_str(
            "\nleft-pad@1.3.0:\n  version \"1.3.0\"\n  resolved \"https://registry.yarnpkg.com/left-pad/-/left-pad-1.3.0.tgz#leftpad13\"\n  integrity sha512-leftpad13\n",
        );
        workspace.write_lockfile(&lockfile);
        let root = workspace.root().canonicalize().expect("canonical root");
        let (packages, _) = workspace.discover();
        let graph = || PackageGraph::build_for_workspace(packages.clone(), &root).expect("graph");
        let mut state = LockfileWatchState::new(&root);
        state.rebuild_baseline(&packages, &graph(), &root);

        fs::write(
            root.join("package.json"),
            r#"{"name":"root","private":true,"workspaces":["packages/*"],"resolutions":{"left-pad":"1.3.0"}}"#,
        )
        .expect("write root package json");

        let changed = HashSet::from([root.join("package.json")]);
        assert!(state.needs_recheck(&changed));
        let affected = state.affected_packages(&packages, &graph(), &root);
        assert_eq!(affected, package_set(["@scope/a"]));
    }

    /// `c` depends on the workspace `b`. An edit to `b` alone doesn't cause a
    /// recheck yet, but the next one has to notice it.
    #[test]
    fn a_change_to_a_workspace_dependency_affects_its_dependents() {
        let workspace = TestWorkspace::new();
        let root = workspace.root().canonicalize().expect("canonical root");
        let write_manifest = |package: &str, manifest: &str| {
            let dir = root.join("packages").join(package);
            fs::create_dir_all(&dir).expect("create package dir");
            fs::write(dir.join("package.json"), manifest).expect("write package json");
        };
        write_manifest("c", r#"{"name":"c","dependencies":{"b":"^1.0.0"}}"#);
        let packages = YarnWorkspace::new(&root).discover().expect("discover");
        let graph =
            PackageGraph::build_for_workspace(packages.clone(), &root).expect("build graph");
        let mut state = LockfileWatchState::new(&root);
        state.rebuild_baseline(&packages, &graph, &root);
        let mut advance = || state.advance(&packages, &graph, &root);

        write_manifest(
            "b",
            r#"{"name":"b","version":"1.0.1","dependencies":{"lodash":"^4.17.0"}}"#,
        );
        assert_eq!(advance(), package_set([]), "version");
        write_manifest(
            "b",
            r#"{"name":"b","version":"1.0.1","exports":"./b.js","dependencies":{"lodash":"^4.17.0"}}"#,
        );
        assert_eq!(advance(), package_set(["c"]), "exports");
        assert_eq!(advance(), package_set([]), "reported once");
        workspace.write_lockfile(&workspace.lockfile_with_versions("1.0.0", "4.0.1", "3.0.0"));
        assert_eq!(advance(), package_set(["b", "c"]), "lodash");
    }

    #[test]
    fn advance_reports_a_change_once() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());
        workspace.write_lockfile(&workspace.lockfile_with_versions("1.1.0", "4.0.0", "3.0.0"));

        let advance = |state: &mut LockfileWatchState| {
            state.advance(&packages, &package_graph, workspace.root())
        };
        assert_eq!(advance(&mut state), package_set(["@scope/a"]));
        assert!(advance(&mut state).is_empty());
        fs::remove_file(workspace.root().join("yarn.lock")).expect("remove lockfile");
        assert_eq!(advance(&mut state), package_set(["@scope/a", "b"]));
        assert!(state.baseline.is_empty(), "no lockfile resets the baseline");

        // Restoring the same lockfile is still a change against the reset
        // baseline, reported once.
        workspace.write_lockfile(&workspace.lockfile_with_versions("1.1.0", "4.0.0", "3.0.0"));
        assert_eq!(advance(&mut state), package_set(["@scope/a", "b"]));
        assert_eq!(state.baseline.len(), 2);
        assert!(advance(&mut state).is_empty());
    }

    #[test]
    fn root_manifest_edit_without_lockfile_needs_no_recheck() {
        let workspace = TestWorkspace::new_without_lockfile();
        let state = LockfileWatchState::new(workspace.root());
        let root = workspace.root().canonicalize().expect("canonical root");
        assert!(!state.needs_recheck(&HashSet::from([root.join("package.json")])));
        assert!(state.needs_recheck(&HashSet::from([root.join("yarn.lock")])));
    }

    struct TestWorkspace {
        temp_dir: TempDir,
    }

    impl TestWorkspace {
        fn new() -> Self {
            let workspace = Self::new_without_lockfile();
            workspace.write_default_lockfile();
            workspace
        }

        fn new_without_lockfile() -> Self {
            let temp_dir = tempfile::tempdir().expect("create temp dir");
            let root = temp_dir.path();
            fs::create_dir_all(root.join("packages/a")).expect("create package a dir");
            fs::create_dir_all(root.join("packages/b")).expect("create package b dir");
            fs::write(
                root.join("package.json"),
                r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
            )
            .expect("write root package json");
            fs::write(
                root.join("packages/a/package.json"),
                r#"{"name":"@scope/a","version":"1.0.0","dependencies":{"left-pad":"^1.0.0"}}"#,
            )
            .expect("write package a json");
            fs::write(
                root.join("packages/b/package.json"),
                r#"{"name":"b","version":"1.0.0","dependencies":{"lodash":"^4.17.0"}}"#,
            )
            .expect("write package b json");
            Self { temp_dir }
        }

        fn root(&self) -> &Path {
            self.temp_dir.path()
        }

        fn discover(&self) -> (Vec<PackageNode>, PackageGraph) {
            let workspace_root = self.root().canonicalize().expect("canonicalize workspace");
            let discovered_paths = self.discover_package_paths(&workspace_root);
            let packages = discover_packages_for_paths(&workspace_root, &discovered_paths)
                .expect("discover packages");
            let package_graph = PackageGraph::build(packages.clone()).expect("build package graph");
            (packages, package_graph)
        }

        fn discover_package_paths(&self, workspace_root: &Path) -> BTreeSet<PathBuf> {
            YarnWorkspace::new(workspace_root)
                .discover()
                .expect("discover workspace")
                .into_iter()
                .filter(|package| package.path != workspace_root)
                .map(|package| package.path.canonicalize().expect("canonical package path"))
                .collect()
        }

        fn write_default_lockfile(&self) {
            self.write_lockfile(&self.lockfile_with_versions("1.0.0", "4.0.0", "3.0.0"));
        }

        fn write_lockfile(&self, contents: &str) {
            fs::write(self.root().join("yarn.lock"), contents).expect("write yarn.lock");
        }

        fn lockfile_with_versions(
            &self,
            left_pad_version: &str,
            lodash_version: &str,
            repeat_version: &str,
        ) -> String {
            [
                "# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.".to_string(),
                "# yarn lockfile v1".to_string(),
                String::new(),
                "left-pad@^1.0.0:".to_string(),
                format!("  version \"{left_pad_version}\""),
                format!(
                    "  resolved \"https://registry.yarnpkg.com/left-pad/-/left-pad-{left_pad_version}.tgz#leftpad\""
                ),
                "  integrity sha512-leftpad".to_string(),
                "  dependencies:".to_string(),
                "    repeat-string \"^3.0.0\"".to_string(),
                "    transitive-helper \"^1.0.0\"".to_string(),
                String::new(),
                "repeat-string@^3.0.0:".to_string(),
                format!("  version \"{repeat_version}\""),
                format!(
                    "  resolved \"https://registry.yarnpkg.com/repeat-string/-/repeat-string-{repeat_version}.tgz#repeat\""
                ),
                "  integrity sha512-repeat".to_string(),
                String::new(),
                "transitive-helper@^1.0.0:".to_string(),
                "  version \"1.0.0\"".to_string(),
                "  resolved \"https://registry.yarnpkg.com/transitive-helper/-/transitive-helper-1.0.0.tgz#helper\"".to_string(),
                "  integrity sha512-helper".to_string(),
                "  dependencies:".to_string(),
                "    repeat-string \"^3.0.0\"".to_string(),
                String::new(),
                "lodash@^4.0.0, lodash@^4.17.0:".to_string(),
                format!("  version \"{lodash_version}\""),
                format!(
                    "  resolved \"https://registry.yarnpkg.com/lodash/-/lodash-{lodash_version}.tgz#lodash\""
                ),
                "  integrity sha512-lodash".to_string(),
                String::new(),
            ]
            .join("\n")
        }
    }

    fn package_set<const N: usize>(names: [&str; N]) -> HashSet<PackageName> {
        names.into_iter().map(PackageName::from).collect()
    }
}
