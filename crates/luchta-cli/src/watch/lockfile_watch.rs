use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use luchta_types::{PackageName, ROOT_PACKAGE_NAME};
use luchta_workspace::{PackageGraph, PackageNode};

use crate::{
    cache_ctx::{gather_pkg_dep_pairs, load_lockfile_state, IdentifiedGraph, LockfileState},
    workspace_identity::WorkspaceIdentities,
};

type DependencyPairs = Vec<(String, String)>;

/// What a batch of changes can have done to the packages' dependencies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Recheck {
    /// Only workspace manifests changed.
    Manifests,
    /// What external dependencies resolve to may have changed too.
    Resolution,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockfileKind {
    Absent,
    Parsed,
    Failed,
}

struct Snapshot {
    lockfile: LockfileKind,
    /// `None` for a package whose pairs can't be gathered, or, in the baseline,
    /// one that has left the workspace.
    pairs: HashMap<PackageName, Option<DependencyPairs>>,
}

/// The dependency pairs each package had at the last look, to find the
/// packages whose cache keys an edit elsewhere changed.
pub(crate) struct LockfileWatchState {
    lockfile_path: PathBuf,
    root_manifest_path: PathBuf,
    /// Also keeps packages that are gone, without pairs. One that comes back,
    /// for example because its manifest was briefly missing, has lost its
    /// watched inputs and has to run to get them back.
    baseline: Snapshot,
    /// Packages added since the last [`Recheck::Resolution`]. They wait for
    /// the next one, since a new package usually needs an install first.
    added: HashSet<PackageName>,
}

impl LockfileWatchState {
    pub(crate) fn new(workspace_root: &Path) -> Self {
        let canonical_root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_path_buf());
        Self {
            lockfile_path: canonical_root.join("yarn.lock"),
            root_manifest_path: canonical_root.join("package.json"),
            baseline: Snapshot {
                lockfile: LockfileKind::Failed,
                pairs: HashMap::new(),
            },
            added: HashSet::new(),
        }
    }

    pub(crate) fn rebuild_baseline(
        &mut self,
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) {
        self.baseline = snapshot(packages, package_graph, workspace_root);
        self.added.clear();
    }

    /// Returns the packages whose dependency pairs differ from the baseline,
    /// then makes the current state the baseline. Both come from one read of
    /// `yarn.lock` and the manifests, so an edit landing between two reads
    /// can't slip into the baseline without being compared.
    pub(crate) fn advance(
        &mut self,
        recheck: Recheck,
        packages: &[PackageNode],
        package_graph: &PackageGraph,
        workspace_root: &Path,
    ) -> HashSet<PackageName> {
        let current = snapshot(packages, package_graph, workspace_root);
        let affected = self.affected(recheck, &current);
        self.move_baseline(current, &affected);
        affected
    }

    /// All packages when `yarn.lock` appeared, disappeared or doesn't parse:
    /// pairs gathered with and without it can't be compared.
    fn affected(&self, recheck: Recheck, current: &Snapshot) -> HashSet<PackageName> {
        let comparable =
            current.lockfile == self.baseline.lockfile && current.lockfile != LockfileKind::Failed;
        current
            .pairs
            .iter()
            .filter(|(name, pairs)| !comparable || self.is_affected(recheck, name, pairs))
            .map(|(name, _)| name.clone())
            .collect()
    }

    fn is_affected(
        &self,
        recheck: Recheck,
        name: &PackageName,
        pairs: &Option<DependencyPairs>,
    ) -> bool {
        match (recheck, self.baseline.pairs.get(name)) {
            (Recheck::Manifests, None) => false,
            (Recheck::Resolution, None) => true,
            (Recheck::Resolution, Some(_)) if self.added.contains(name) => true,
            (_, Some(before)) => pairs.is_none() || before != pairs,
        }
    }

    fn move_baseline(&mut self, current: Snapshot, affected: &HashSet<PackageName>) {
        let before = std::mem::replace(&mut self.baseline, current);
        let is_new = |name: &&PackageName| !before.pairs.contains_key(*name);
        self.added
            .extend(self.baseline.pairs.keys().filter(is_new).cloned());
        self.added.retain(|name| !affected.contains(name));
        for name in before.pairs.into_keys() {
            self.baseline.pairs.entry(name).or_insert(None);
        }
    }

    #[cfg(test)]
    pub(crate) fn lockfile_path(&self) -> &Path {
        &self.lockfile_path
    }

    /// Whether `changed` can move the dependency pairs of any package, and
    /// how. `members_changed` says that a workspace manifest was edited, added
    /// or removed. Root `resolutions` pick which lockfile entry a range uses
    /// without necessarily touching edges or package inputs.
    pub(crate) fn recheck_for(
        &self,
        changed: &HashSet<PathBuf>,
        members_changed: bool,
    ) -> Option<Recheck> {
        let root_manifest_changed = changed.contains(&self.root_manifest_path);
        if changed.contains(&self.lockfile_path)
            || (root_manifest_changed && self.lockfile_path.exists())
        {
            return Some(Recheck::Resolution);
        }
        (root_manifest_changed || members_changed).then_some(Recheck::Manifests)
    }
}

fn snapshot(
    packages: &[PackageNode],
    package_graph: &PackageGraph,
    workspace_root: &Path,
) -> Snapshot {
    let lockfile_state = load_lockfile_state(workspace_root);
    let lockfile = match &lockfile_state {
        LockfileState::Absent => LockfileKind::Absent,
        LockfileState::Parsed(_) => LockfileKind::Parsed,
        LockfileState::Failed(_) => LockfileKind::Failed,
    };
    // Not kept between snapshots: the manifests it has read may change.
    let graph = IdentifiedGraph {
        package_graph,
        identities: &WorkspaceIdentities::new(Vec::new()),
    };
    // Discovery leaves out a root without a name, but the keys of its tasks have
    // pairs too.
    let has_root = packages
        .iter()
        .any(|package| package.path == workspace_root);
    let nameless_root = (!has_root)
        .then(|| PackageNode::new(ROOT_PACKAGE_NAME.into(), workspace_root.to_path_buf()));
    let pairs = packages
        .iter()
        .chain(&nameless_root)
        .map(|package| {
            let pairs = gather_pkg_dep_pairs(package, graph, &lockfile_state).ok();
            (package.name.clone(), pairs)
        })
        .collect();
    Snapshot { lockfile, pairs }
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

        assert_eq!(affected, package_set(["@scope/a", "b", ROOT_PACKAGE_NAME]));
    }

    #[test]
    fn absent_lockfile_marks_all_packages_affected() {
        let workspace = TestWorkspace::new();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());
        fs::remove_file(workspace.root().join("yarn.lock")).expect("remove lockfile");

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a", "b", ROOT_PACKAGE_NAME]));
    }

    #[test]
    fn absent_to_parsed_transition_marks_packages_with_dependencies_affected() {
        let workspace = TestWorkspace::new_without_lockfile();
        let (packages, package_graph) = workspace.discover();
        let mut state = LockfileWatchState::new(workspace.root());
        state.rebuild_baseline(&packages, &package_graph, workspace.root());
        workspace.write_default_lockfile();

        let affected = state.affected_packages(&packages, &package_graph, workspace.root());

        assert_eq!(affected, package_set(["@scope/a", "b", ROOT_PACKAGE_NAME]));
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
        assert_eq!(
            state.recheck_for(&changed, false),
            Some(Recheck::Resolution)
        );
        let affected = state.affected_packages(&packages, &graph(), &root);
        assert_eq!(affected, package_set(["@scope/a"]));
    }

    /// `c` depends on the workspace `b`.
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
        let mut advance = || state.advance(Recheck::Manifests, &packages, &graph, &root);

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
            state.advance(
                Recheck::Resolution,
                &packages,
                &package_graph,
                workspace.root(),
            )
        };
        assert_eq!(advance(&mut state), package_set(["@scope/a"]));
        assert!(advance(&mut state).is_empty());
        fs::remove_file(workspace.root().join("yarn.lock")).expect("remove lockfile");
        assert_eq!(
            advance(&mut state),
            package_set(["@scope/a", "b", ROOT_PACKAGE_NAME])
        );

        // Pairs gathered without a lockfile can't be compared, so restoring
        // the same one is still a change, reported once.
        workspace.write_lockfile(&workspace.lockfile_with_versions("1.1.0", "4.0.0", "3.0.0"));
        assert_eq!(
            advance(&mut state),
            package_set(["@scope/a", "b", ROOT_PACKAGE_NAME])
        );
        assert!(advance(&mut state).is_empty());
    }

    #[test]
    fn recheck_depends_on_what_changed() {
        let workspace = TestWorkspace::new_without_lockfile();
        let state = LockfileWatchState::new(workspace.root());
        let root = workspace.root().canonicalize().expect("canonical root");
        let recheck = |file: &str, members_changed| {
            state.recheck_for(&HashSet::from([root.join(file)]), members_changed)
        };
        assert_eq!(recheck("src.js", false), None);
        assert_eq!(recheck("src.js", true), Some(Recheck::Manifests));
        assert_eq!(recheck("package.json", false), Some(Recheck::Manifests));
        assert_eq!(recheck("yarn.lock", false), Some(Recheck::Resolution));

        workspace.write_default_lockfile();
        assert_eq!(recheck("src.js", true), Some(Recheck::Manifests));
        assert_eq!(recheck("package.json", true), Some(Recheck::Resolution));
    }

    #[derive(Clone, Copy, Debug)]
    enum Lockfile {
        Absent,
        Valid,
        Broken,
    }

    /// Two packages with external dependencies and `app`, which depends on
    /// the workspace `b`.
    struct ManifestWatch {
        workspace: TestWorkspace,
        state: LockfileWatchState,
    }

    impl ManifestWatch {
        fn start(lockfile: Lockfile) -> Self {
            let workspace = TestWorkspace::new_without_lockfile();
            let state = LockfileWatchState::new(workspace.root());
            let mut watch = Self { workspace, state };
            watch.set_lockfile(lockfile);
            watch.write_manifest("app", r#""dependencies":{"b":"^1.0.0"}"#);
            let (packages, graph) = watch.load();
            let root = watch.workspace.root();
            watch.state.rebuild_baseline(&packages, &graph, root);
            watch
        }

        fn load(&self) -> (Vec<PackageNode>, PackageGraph) {
            let root = self.workspace.root();
            let packages = YarnWorkspace::new(root).discover().expect("discover");
            let graph = PackageGraph::build_for_workspace(packages.clone(), root).expect("graph");
            (packages, graph)
        }

        fn write_manifest(&self, package: &str, fields: &str) {
            let dir = self.workspace.root().join("packages").join(package);
            fs::create_dir_all(&dir).expect("create package dir");
            let manifest = format!(r#"{{"name":"{package}","version":"1.0.0",{fields}}}"#);
            fs::write(dir.join("package.json"), manifest).expect("write manifest");
        }

        fn export_from_b(&self, target: &str) {
            let fields = format!(r#""exports":"{target}","dependencies":{{"lodash":"^4.17.0"}}"#);
            self.write_manifest("b", &fields);
        }

        fn set_lockfile(&self, lockfile: Lockfile) {
            let path = self.workspace.root().join("yarn.lock");
            match lockfile {
                Lockfile::Absent if path.exists() => fs::remove_file(path).expect("remove lock"),
                Lockfile::Absent => {}
                Lockfile::Valid => self.workspace.write_default_lockfile(),
                Lockfile::Broken => self.workspace.write_lockfile("not: [valid\n"),
            }
        }

        fn advance(&mut self, recheck: Recheck) -> HashSet<PackageName> {
            let (packages, graph) = self.load();
            let root = self.workspace.root();
            self.state.advance(recheck, &packages, &graph, root)
        }
    }

    #[test]
    fn lockfile_transitions_decide_which_packages_are_compared() {
        use Lockfile::{Absent, Broken, Valid};
        let all = || package_set(["root", "@scope/a", "b", "app"]);
        for (before, after, affected) in [
            (Valid, Valid, package_set(["app"])),
            (Absent, Absent, package_set(["app"])),
            (Valid, Absent, all()),
            (Absent, Valid, all()),
            (Broken, Valid, all()),
            (Broken, Absent, all()),
            (Valid, Broken, all()),
            (Absent, Broken, all()),
            (Broken, Broken, all()),
        ] {
            let mut watch = ManifestWatch::start(before);
            watch.set_lockfile(after);
            watch.export_from_b("./b.js");
            let context = format!("{before:?} -> {after:?}");
            assert_eq!(watch.advance(Recheck::Manifests), affected, "{context}");
        }
    }

    #[test]
    fn unchanged_manifests_affect_nothing_without_a_lockfile() {
        let mut watch = ManifestWatch::start(Lockfile::Absent);
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));
    }

    /// Adding a package doesn't run it, but the install that follows does. In
    /// between, it is compared like any other.
    #[test]
    fn added_package_waits_for_the_next_resolution_change() {
        let mut watch = ManifestWatch::start(Lockfile::Valid);
        watch.write_manifest("new", r#""dependencies":{"b":"^1.0.0"}"#);
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));
        assert_eq!(watch.advance(Recheck::Resolution), package_set(["new"]));
        assert_eq!(watch.advance(Recheck::Resolution), package_set([]));

        watch.write_manifest("found", r#""type":"module""#);
        assert_eq!(watch.advance(Recheck::Resolution), package_set(["found"]));

        watch.write_manifest("newer", r#""dependencies":{"b":"^1.0.0"}"#);
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));
        watch.export_from_b("./b.js");
        let consumers = package_set(["app", "new", "newer"]);
        assert_eq!(watch.advance(Recheck::Manifests), consumers);
        assert_eq!(watch.advance(Recheck::Resolution), package_set([]));
    }

    #[test]
    fn package_whose_manifest_was_missing_is_affected_when_it_returns() {
        let mut watch = ManifestWatch::start(Lockfile::Absent);
        let manifest = watch.workspace.root().join("packages/app/package.json");
        let saved = fs::read(&manifest).expect("read manifest");
        fs::remove_file(&manifest).expect("remove manifest");
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));

        fs::write(&manifest, saved).expect("restore manifest");
        assert_eq!(watch.advance(Recheck::Manifests), package_set(["app"]));
        assert_eq!(watch.advance(Recheck::Manifests), package_set([]));
    }

    impl LockfileWatchState {
        /// What [`Self::advance`] would report, without moving the baseline.
        fn affected_packages(
            &self,
            packages: &[PackageNode],
            package_graph: &PackageGraph,
            workspace_root: &Path,
        ) -> HashSet<PackageName> {
            let current = snapshot(packages, package_graph, workspace_root);
            self.affected(Recheck::Resolution, &current)
        }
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

        /// Without the root package, as if it had no name.
        fn discover(&self) -> (Vec<PackageNode>, PackageGraph) {
            let workspace_root = self.root().canonicalize().expect("canonicalize workspace");
            let discovered_paths = self.discover_package_paths(&workspace_root);
            let packages = discover_packages_for_paths(&workspace_root, &discovered_paths)
                .expect("discover packages");
            let package_graph =
                PackageGraph::build_for_workspace(packages.clone(), &workspace_root)
                    .expect("build package graph");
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
