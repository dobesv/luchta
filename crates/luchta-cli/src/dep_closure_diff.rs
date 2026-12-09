use std::collections::HashSet;

use luchta_types::PackageName;
use luchta_workspace::{ManifestSource, PackageGraph, PackageNode};

use crate::cache_ctx::{gather_pkg_dep_pairs_from_source, LockfileState};

/// One side of a dependency-closure comparison: a ref's lockfile, plus the
/// package graph and manifests of the workspace at that ref.
pub(crate) struct ClosureSide<'a> {
    pub(crate) lockfile: &'a LockfileState,
    pub(crate) package_graph: &'a PackageGraph,
    pub(crate) manifests: &'a dyn ManifestSource,
}

/// What a package depends on at one ref: sorted, deduplicated external
/// dependency pairs, the names of the workspaces it depends on directly, and
/// which declared dependency name resolves to which of those workspaces.
#[derive(Debug, Default, PartialEq, Eq)]
struct Closure {
    external: Vec<(String, String)>,
    workspaces: Vec<String>,
    bindings: Vec<(String, String)>,
}

impl ClosureSide<'_> {
    /// The closure of the package named `name` on this side, or `None` when
    /// this side's graph doesn't have it.
    ///
    /// Direct workspace edges are part of it because root `resolutions` can
    /// send a dependency from one workspace to another without touching the
    /// lockfile or the dependent's own files. The edges are kept with the
    /// dependency name that declares them, so swapping two dependencies'
    /// targets (`foo→b, bar→c` to `foo→c, bar→b`) counts even though the
    /// set of target workspaces is the same. Deeper workspace edges aren't
    /// needed: a workspace whose own closure changed is selected, and its
    /// dependents follow from the transitive expansion.
    fn closure(&self, name: &PackageName) -> miette::Result<Option<Closure>> {
        let Ok(package) = self.package_graph.node(name) else {
            return Ok(None);
        };
        let mut external = gather_pkg_dep_pairs_from_source(
            package,
            self.package_graph,
            self.lockfile,
            self.manifests,
        )?;
        external.sort();
        external.dedup();
        let mut workspaces: Vec<_> = self
            .package_graph
            .dependencies_of(name)
            .map_err(|error| miette::miette!("{error}"))?
            .into_iter()
            .map(|dependency| dependency.name.as_str().to_owned())
            .collect();
        workspaces.sort();
        workspaces.dedup();
        let bindings = self
            .package_graph
            .workspace_dependency_bindings(name)
            .map(|(key, target)| (key.to_owned(), target.as_str().to_owned()))
            .collect();
        Ok(Some(Closure {
            external,
            workspaces,
            bindings,
        }))
    }
}

/// Returns supplied packages whose dependency closures changed: their
/// external dependency pairs, the workspaces they depend on directly, or
/// which dependency name resolves to which workspace.
///
/// Each side's closure comes from its own graph and manifests, so a change in
/// how a dependency resolves (root `resolutions`, an npm alias, a workspace
/// added or renamed) counts even when the lockfile entries agree. Packages
/// are matched by name. A supplied package the base graph doesn't have is
/// new to the workspace and always counts: it may have joined through a
/// root `workspaces` change alone, with none of its own files changed.
///
/// A failed lockfile state on either side, or a per-package resolution error,
/// counts every supplied package (or just that package) as changed, because
/// the closures cannot be diffed. An Absent lockfile contributes no external
/// pairs, so it is compared like any other side: workspace edges and
/// dependency-name bindings still count. An Absent base therefore means "no
/// external dependencies at that ref", not "everything changed".
pub(crate) fn packages_with_changed_dep_closures<'a>(
    packages: impl IntoIterator<Item = &'a PackageNode>,
    base: &ClosureSide<'_>,
    head: &ClosureSide<'_>,
) -> HashSet<PackageName> {
    match (base.lockfile, head.lockfile) {
        (LockfileState::Failed(_), _) | (_, LockfileState::Failed(_)) => {
            return packages
                .into_iter()
                .map(|package| package.name.clone())
                .collect();
        }
        _ => {}
    }

    packages
        .into_iter()
        .filter(
            |package| match (base.closure(&package.name), head.closure(&package.name)) {
                (Ok(Some(base_closure)), Ok(head_closure)) => {
                    head_closure.unwrap_or_default() != base_closure
                }
                _ => true,
            },
        )
        .map(|package| package.name.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use luchta_workspace::{FileSystemManifests, WorkspaceDiscovery, YarnWorkspace};
    use tempfile::TempDir;

    use super::*;
    use crate::cache_ctx::parse_lockfile_content;

    const LOCKFILE_FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
  checksum: 10/leftpad

"foo@npm:^2.0.0":
  version: 2.0.1
  resolution: "foo@npm:2.0.1"
  checksum: 10/foo
  dependencies:
    bar: "npm:^3.0.0"

"bar@npm:^3.0.0":
  version: 3.0.1
  resolution: "bar@npm:3.0.1"
  checksum: 10/bar
"#;

    #[test]
    fn identical_states_select_nothing() {
        let workspace = TestWorkspace::new();
        let base = parsed(LOCKFILE_FIXTURE);
        let head = parsed(LOCKFILE_FIXTURE);

        assert!(workspace.changed_packages(&base, &head).is_empty());
    }

    fn assert_lockfile_change_selects(from: &str, to: &str, expected: &[&str]) {
        let workspace = TestWorkspace::new();
        let base = parsed(LOCKFILE_FIXTURE);
        let head = parsed(&LOCKFILE_FIXTURE.replace(from, to));

        assert_eq!(
            workspace.changed_packages(&base, &head),
            package_set(expected)
        );
    }

    #[test]
    fn transitive_only_version_change_selects_dependent_package() {
        assert_lockfile_change_selects("3.0.1", "3.0.2", &["c"]);
    }

    #[test]
    fn dev_dependency_version_change_selects_dependent_package() {
        assert_lockfile_change_selects("2.0.1", "2.0.2", &["c"]);
    }

    #[test]
    fn direct_checksum_only_change_selects_dependent_package() {
        assert_lockfile_change_selects("10/leftpad", "10/changed", &["a"]);
    }

    #[test]
    fn transitive_checksum_only_change_selects_dependent_package() {
        assert_lockfile_change_selects("10/bar", "10/changed", &["c"]);
    }

    #[test]
    fn failed_base_or_head_selects_all_packages() {
        let workspace = TestWorkspace::new();
        let failed = LockfileState::Failed("unreadable lockfile".into());
        let state = parsed(LOCKFILE_FIXTURE);
        for (base, head) in [
            (&failed, &LockfileState::Absent),
            (&failed, &state),
            (&failed, &failed),
            (&LockfileState::Absent, &failed),
            (&state, &failed),
        ] {
            assert_eq!(
                workspace.changed_packages(base, head),
                package_set(&["a", "b", "c"])
            );
        }
    }

    #[test]
    fn both_absent_select_nothing_without_reading_manifests() {
        let workspace = TestWorkspace::new();
        fs::remove_file(workspace.temp_dir.path().join("packages/b/package.json"))
            .expect("remove package manifest");

        assert!(workspace
            .changed_packages(&LockfileState::Absent, &LockfileState::Absent)
            .is_empty());
    }

    #[test]
    fn absent_to_parsed_selects_packages_with_external_dependencies() {
        let workspace = TestWorkspace::new();
        let head = parsed(LOCKFILE_FIXTURE);

        assert_eq!(
            workspace.changed_packages(&LockfileState::Absent, &head),
            package_set(&["a", "c"])
        );
    }

    #[test]
    fn parsed_to_absent_selects_packages_with_external_dependencies() {
        let workspace = TestWorkspace::new();
        let base = parsed(LOCKFILE_FIXTURE);

        assert_eq!(
            workspace.changed_packages(&base, &LockfileState::Absent),
            package_set(&["a", "c"])
        );
    }

    #[test]
    fn manifest_read_error_selects_only_that_package() {
        let workspace = TestWorkspace::new();
        fs::remove_file(workspace.temp_dir.path().join("packages/b/package.json"))
            .expect("remove package manifest");
        let state = parsed(LOCKFILE_FIXTURE);

        for (base, head, expected) in [
            (&state, &state, &["b"][..]),
            (&LockfileState::Absent, &state, &["a", "b", "c"][..]),
            (&state, &LockfileState::Absent, &["a", "b", "c"][..]),
        ] {
            assert_eq!(
                workspace.changed_packages(base, head),
                package_set(expected)
            );
        }
    }

    /// A manifest the graph accepts can still fail the closure read: graph
    /// building ignores `optionalDependencies` values, the closure needs them
    /// as strings. Only that package is selected, and only when a parsed
    /// lockfile makes the closure read the manifest.
    #[test]
    fn closure_parse_error_selects_only_that_package() {
        let workspace = TestWorkspace::with_a_manifest(
            r#"{"name":"a","version":"1.0.0","optionalDependencies":{"left-pad":1}}"#,
        );
        let state = parsed(LOCKFILE_FIXTURE);

        assert_eq!(
            workspace.changed_packages(&state, &state),
            package_set(&["a"])
        );
        assert!(workspace
            .changed_packages(&LockfileState::Absent, &LockfileState::Absent)
            .is_empty());
    }

    #[test]
    fn failed_state_selects_only_supplied_packages() {
        let workspace = TestWorkspace::new();
        let selected = workspace
            .packages
            .iter()
            .filter(|package| package.name.as_str() == "b");
        let failed = LockfileState::Failed("unreadable base".into());
        let changed = packages_with_changed_dep_closures(
            selected,
            &workspace.side(&failed),
            &workspace.side(&LockfileState::Absent),
        );

        assert_eq!(changed, package_set(&["b"]));
    }

    #[test]
    fn empty_candidates_stay_empty_with_failed_states() {
        let workspace = TestWorkspace::new();
        let failed = LockfileState::Failed("unreadable lockfile".into());

        assert!(packages_with_changed_dep_closures(
            [],
            &workspace.side(&failed),
            &workspace.side(&failed)
        )
        .is_empty());
    }

    /// A root `resolutions` retarget can move a dependency from one workspace
    /// to another while the lockfile and the dependent's files stay the same;
    /// only the graph edge differs.
    #[test]
    fn workspace_dependency_retarget_selects_dependent() {
        let a_depending_on = |workspace: &str| {
            format!(
                r#"{{"name":"a","version":"1.0.0","dependencies":{{"left-pad":"^1.0.0","{workspace}":"workspace:*"}}}}"#
            )
        };
        let base = TestWorkspace::with_a_manifest(&a_depending_on("b"));
        let head = TestWorkspace::with_a_manifest(&a_depending_on("c"));
        let unchanged = TestWorkspace::with_a_manifest(&a_depending_on("b"));

        for state in [parsed(LOCKFILE_FIXTURE), LockfileState::Absent] {
            assert_eq!(
                packages_with_changed_dep_closures(
                    &head.packages,
                    &base.side(&state),
                    &head.side(&state)
                ),
                package_set(&["a"])
            );
            assert!(packages_with_changed_dep_closures(
                &unchanged.packages,
                &base.side(&state),
                &unchanged.side(&state)
            )
            .is_empty());
        }
    }

    /// Root `resolutions` can swap where two dependencies point
    /// (`x→b, y→c` to `x→c, y→b`). The set of workspaces `a` depends
    /// on stays `{b, c}` and the overrides add no external pairs, so only the
    /// name-to-workspace bindings show the change.
    #[test]
    fn workspace_dependency_swap_selects_dependent() {
        let a = r#"{"name":"a","version":"1.0.0","dependencies":{"x":"^1.0.0","y":"^1.0.0"}}"#;
        let root_resolving = |x: &str, y: &str| {
            format!(
                r#"{{"name":"root","private":true,"packageManager":"yarn@4.14.1","workspaces":["packages/*"],"resolutions":{{"x":"workspace:packages/{x}","y":"workspace:packages/{y}"}}}}"#
            )
        };
        let base = TestWorkspace::with_manifests(&root_resolving("b", "c"), a);
        let head = TestWorkspace::with_manifests(&root_resolving("c", "b"), a);
        let unchanged = TestWorkspace::with_manifests(&root_resolving("b", "c"), a);
        let targets = |workspace: &TestWorkspace| {
            let mut names: Vec<_> = workspace
                .package_graph
                .dependencies_of(&PackageName::from("a"))
                .unwrap()
                .into_iter()
                .map(|package| package.name.as_str().to_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(targets(&base), ["b", "c"]);
        assert_eq!(targets(&head), ["b", "c"]);

        for state in [parsed(LOCKFILE_FIXTURE), LockfileState::Absent] {
            assert_eq!(
                packages_with_changed_dep_closures(
                    &head.packages,
                    &base.side(&state),
                    &head.side(&state)
                ),
                package_set(&["a"])
            );
            assert!(packages_with_changed_dep_closures(
                &unchanged.packages,
                &base.side(&state),
                &unchanged.side(&state)
            )
            .is_empty());
        }
    }

    /// A package the base graph doesn't have is selected even when nothing
    /// else about it differs, since it may have joined the workspace through
    /// a root `workspaces` change without any of its own files changing.
    #[test]
    fn package_missing_from_base_graph_is_selected() {
        let workspace = TestWorkspace::new();
        let without_b: Vec<_> = workspace
            .packages
            .iter()
            .filter(|package| package.name.as_str() != "b")
            .cloned()
            .collect();
        let base_graph = PackageGraph::build(without_b).expect("build base graph");

        for state in [parsed(LOCKFILE_FIXTURE), LockfileState::Absent] {
            let base = ClosureSide {
                lockfile: &state,
                package_graph: &base_graph,
                manifests: &FileSystemManifests,
            };
            assert_eq!(
                packages_with_changed_dep_closures(
                    &workspace.packages,
                    &base,
                    &workspace.side(&state)
                ),
                package_set(&["b"])
            );
        }
    }

    struct TestWorkspace {
        temp_dir: TempDir,
        packages: Vec<PackageNode>,
        package_graph: PackageGraph,
    }

    impl TestWorkspace {
        fn new() -> Self {
            Self::with_a_manifest(
                r#"{"name":"a","version":"1.0.0","dependencies":{"left-pad":"^1.0.0"}}"#,
            )
        }

        fn with_a_manifest(a_manifest: &str) -> Self {
            Self::build(
                r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
                a_manifest,
                |packages, _| PackageGraph::build(packages),
            )
        }

        /// Like [`TestWorkspace::with_a_manifest`] with a custom root
        /// manifest, whose `resolutions` the graph applies.
        fn with_manifests(root_manifest: &str, a_manifest: &str) -> Self {
            Self::build(root_manifest, a_manifest, |packages, root| {
                PackageGraph::build_for_workspace(packages, root)
            })
        }

        fn build(
            root_manifest: &str,
            a_manifest: &str,
            build_graph: impl FnOnce(
                Vec<PackageNode>,
                &Path,
            )
                -> Result<PackageGraph, luchta_workspace::WorkspaceError>,
        ) -> Self {
            let temp_dir = tempfile::tempdir().expect("create workspace");
            let root = temp_dir.path();
            fs::write(root.join("package.json"), root_manifest).expect("write workspace manifest");
            for (name, manifest) in [
                ("a", a_manifest),
                ("b", r#"{"name":"b","version":"1.0.0"}"#),
                (
                    "c",
                    r#"{"name":"c","version":"1.0.0","devDependencies":{"foo":"^2.0.0"}}"#,
                ),
            ] {
                let package_dir = root.join("packages").join(name);
                fs::create_dir_all(&package_dir).expect("create package directory");
                fs::write(package_dir.join("package.json"), manifest)
                    .expect("write package manifest");
            }
            let packages: Vec<_> = YarnWorkspace::new(root)
                .discover()
                .expect("discover workspace")
                .into_iter()
                .filter(|package| package.path != root)
                .collect();
            assert_eq!(packages.len(), 3);
            let package_graph = build_graph(packages.clone(), root).expect("build package graph");
            Self {
                temp_dir,
                packages,
                package_graph,
            }
        }

        fn changed_packages(
            &self,
            base: &LockfileState,
            head: &LockfileState,
        ) -> HashSet<PackageName> {
            packages_with_changed_dep_closures(&self.packages, &self.side(base), &self.side(head))
        }

        fn side<'a>(&'a self, lockfile: &'a LockfileState) -> ClosureSide<'a> {
            ClosureSide {
                lockfile,
                package_graph: &self.package_graph,
                manifests: &FileSystemManifests,
            }
        }
    }

    fn parsed(content: &str) -> LockfileState {
        let state = parse_lockfile_content(content);
        assert!(
            matches!(state, LockfileState::Parsed(_)),
            "expected parsed fixture, got {state:?}"
        );
        state
    }

    fn package_set(names: &[&str]) -> HashSet<PackageName> {
        names.iter().map(|name| PackageName::from(*name)).collect()
    }
}
