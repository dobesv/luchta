//! Package graph primitives.
//!
//! Graph edges point from dependent package to dependency package: `A -> B`
//! means `A` directly depends on `B`. Topological ordering returned by this
//! module reverses `petgraph::algo::toposort` output so dependencies come before
//! dependents, which matches build-order semantics.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

use luchta_lockfiles::Lockfile;
use luchta_types::PackageName;
use petgraph::{
    algo::toposort,
    graph::{DiGraph, NodeIndex},
    Direction,
};

use crate::{
    dependency_spec::WorkspaceTargets,
    lockfile_redirects::{load_root_lockfile, lockfile_redirect_edges},
    manifest_dependencies::{workspace_dependency_bindings, PackageJsonDependencies},
    resolutions::Redirects,
    FileSystemManifests, ManifestSource, WorkspaceError,
};

mod overrides;
pub use overrides::ResolutionOverride;

/// Workspace package represented as graph node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageNode {
    /// Package name from package.json.
    pub name: PackageName,
    /// Filesystem path to package root.
    pub path: PathBuf,
    /// Script names declared in the package's `package.json` `scripts` map.
    ///
    /// Empty when the package has no `scripts` field or no `package.json`.
    pub scripts: HashSet<String>,
}

impl PackageNode {
    /// Creates package node from name and path with no declared scripts.
    pub fn new(name: PackageName, path: impl Into<PathBuf>) -> Self {
        Self {
            name,
            path: path.into(),
            scripts: HashSet::new(),
        }
    }

    /// Sets the package's declared script names.
    pub fn with_scripts(mut self, scripts: HashSet<String>) -> Self {
        self.scripts = scripts;
        self
    }

    /// Returns true when the package declares a script with the given name.
    pub fn has_script(&self, name: &str) -> bool {
        self.scripts.contains(name)
    }
}

/// A package graph under construction: the node graph plus a name→index lookup.
type GraphNodes = (DiGraph<PackageNode, ()>, HashMap<PackageName, NodeIndex>);

/// Directed graph of workspace packages and their dependency edges.
#[derive(Debug, Default, Clone)]
pub struct PackageGraph {
    graph: DiGraph<PackageNode, ()>,
    indices_by_name: HashMap<PackageName, NodeIndex>,
    root_package: Option<PackageName>,
    redirects: Redirects,
    /// Each package's manifest-declared workspace dependencies, keyed by the
    /// dependency name it declares.
    bindings: HashMap<PackageName, BTreeMap<String, PackageName>>,
}

impl PackageGraph {
    /// Creates empty package graph.
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds graph from discovered workspace packages by re-reading each
    /// package's `package.json` and extracting workspace dependencies from both
    /// `dependencies` and `devDependencies`.
    ///
    /// A dependency counts when its key names a workspace or its specifier
    /// aliases one (`npm:<name>@<range>`, `workspace:<path>`, `portal:<path>`). Without a
    /// workspace root, `workspace:<path>` resolves only against the declaring
    /// package's directory and root `resolutions` are not read; use
    /// [`PackageGraph::build_for_workspace`] for discovered workspaces.
    pub fn build(packages: Vec<PackageNode>) -> Result<Self, WorkspaceError> {
        Self::build_with(packages, None, None)
    }

    /// Builds graph like [`PackageGraph::build`], also applying the root
    /// manifest's `resolutions` entries that redirect a dependency to a
    /// workspace.
    ///
    /// Redirects of direct dependencies come from manifests. Redirects that
    /// apply to dependencies of third-party packages are found by walking the
    /// root `yarn.lock`; when it is missing, unreadable or a format that
    /// doesn't record workspaces (Yarn 1), only manifest edges are added.
    ///
    /// The same lockfile drops `npm:` edges Yarn didn't link: an alias whose
    /// target names a workspace but which the lockfile resolves to a registry
    /// package (`npm:has-flag@^4` next to a local `has-flag@1.0.0`) adds no
    /// edge. Yarn 1 fetches every `npm:` alias, so any Yarn 1 entry for it
    /// counts. Without a lockfile entry, the name match stands.
    pub fn build_for_workspace(
        packages: Vec<PackageNode>,
        workspace_root: &Path,
    ) -> Result<Self, WorkspaceError> {
        Self::build_with(packages, Some(workspace_root), None)
    }

    /// Builds graph with an explicit workspace root and lockfile. `lockfile`
    /// of `None` loads `<workspace_root>/yarn.lock` when root `resolutions`
    /// redirect anything to a workspace or a manifest uses `npm:`.
    pub fn build_with(
        packages: Vec<PackageNode>,
        workspace_root: Option<&Path>,
        lockfile: Option<&dyn Lockfile>,
    ) -> Result<Self, WorkspaceError> {
        Self::build_with_source(packages, workspace_root, lockfile, &FileSystemManifests)
    }

    /// Builds graph like [`PackageGraph::build_with`], reading every
    /// `package.json` (and `yarn.lock`, when `lockfile` is `None`) from
    /// `source` instead of the filesystem. `--since` uses this to build the
    /// graph a base commit had straight from its git tree.
    pub fn build_with_source(
        packages: Vec<PackageNode>,
        workspace_root: Option<&Path>,
        lockfile: Option<&dyn Lockfile>,
        source: &dyn ManifestSource,
    ) -> Result<Self, WorkspaceError> {
        let (mut graph, indices_by_name) = Self::insert_nodes(packages)?;
        let targets = WorkspaceTargets::new(
            graph
                .node_weights()
                .map(|package| (&package.name, package.path.as_path())),
            workspace_root,
        );
        let mut redirects = Redirects::read(&targets, lockfile, source);
        let manifests = graph
            .node_weights()
            .map(|package| PackageJsonDependencies::read(package, source))
            .collect::<Result<Vec<_>, _>>()?;
        let loaded = lockfile
            .is_none()
            .then(|| Self::lockfile_needed(&targets, &redirects, &manifests))
            .flatten()
            .and_then(|root| load_root_lockfile(root, source));
        let lockfile = lockfile.or(loaded.as_deref());
        redirects.confirm_alias_targets(lockfile);
        let bindings = Self::bind_dependencies(&graph, &manifests, &targets, &redirects, lockfile);
        let edges = Self::collect_dependency_edges(&graph, &indices_by_name, &bindings)?;
        let declared = manifests
            .iter()
            .map(PackageJsonDependencies::declared_ranges)
            .collect::<Vec<_>>();
        let redirected_edges = lockfile_redirect_edges(
            graph.node_weights().zip(&declared),
            &targets,
            &redirects,
            lockfile,
        )
        .into_iter()
        .filter_map(|(source, target)| {
            Some((
                *indices_by_name.get(&source)?,
                *indices_by_name.get(&target)?,
            ))
        })
        .collect::<Vec<_>>();

        for (source_index, dependency_index) in edges.into_iter().chain(redirected_edges) {
            graph.update_edge(source_index, dependency_index, ());
        }

        Ok(Self {
            graph,
            indices_by_name,
            root_package: None,
            redirects,
            bindings,
        })
    }

    /// Returns the package whose root directory is `path`.
    pub fn package_at(&self, path: &Path) -> Option<&PackageNode> {
        self.graph
            .node_weights()
            .find(|package| package.path == path)
    }

    /// Tags graph with workspace root package name.
    pub fn with_root_package(mut self, name: PackageName) -> Self {
        self.root_package = Some(name);
        self
    }

    /// Returns workspace root package when known.
    pub fn root_package(&self) -> Option<&PackageName> {
        self.root_package.as_ref()
    }

    /// Adds every package as a node, erroring on duplicate names.
    fn insert_nodes(packages: Vec<PackageNode>) -> Result<GraphNodes, WorkspaceError> {
        let mut graph = DiGraph::new();
        let mut indices_by_name = HashMap::with_capacity(packages.len());

        for package in packages {
            let name = package.name.clone();
            let index = graph.add_node(package);
            if indices_by_name.insert(name.clone(), index).is_some() {
                return Err(WorkspaceError::Graph(format!(
                    "duplicate package name in workspace graph: {name}"
                )));
            }
        }

        Ok((graph, indices_by_name))
    }

    /// Returns the workspace root when the build needs its `yarn.lock`: for
    /// redirects below third-party packages, or to check `npm:` links.
    fn lockfile_needed<'a>(
        targets: &'a WorkspaceTargets,
        redirects: &Redirects,
        manifests: &[PackageJsonDependencies],
    ) -> Option<&'a Path> {
        let needed = redirects.has_workspace_targets()
            || manifests
                .iter()
                .any(PackageJsonDependencies::has_npm_protocol);
        targets.root().filter(|_| needed)
    }

    /// Each package's manifest-declared workspace dependencies, by the
    /// dependency name that declares them.
    fn bind_dependencies(
        graph: &DiGraph<PackageNode, ()>,
        manifests: &[PackageJsonDependencies],
        targets: &WorkspaceTargets,
        redirects: &Redirects,
        lockfile: Option<&dyn Lockfile>,
    ) -> HashMap<PackageName, BTreeMap<String, PackageName>> {
        graph
            .node_weights()
            .zip(manifests)
            .map(|(package, manifest)| {
                let bound =
                    workspace_dependency_bindings(package, manifest, targets, redirects, lockfile);
                (package.name.clone(), bound)
            })
            .collect()
    }

    /// Resolves intra-workspace dependency edges from each package's manifest,
    /// using `bindings` to name the workspaces each one depends on.
    fn collect_dependency_edges(
        graph: &DiGraph<PackageNode, ()>,
        indices_by_name: &HashMap<PackageName, NodeIndex>,
        bindings: &HashMap<PackageName, BTreeMap<String, PackageName>>,
    ) -> Result<HashSet<(NodeIndex, NodeIndex)>, WorkspaceError> {
        let mut edges = HashSet::new();

        for (source_index, package) in graph.node_indices().zip(graph.node_weights()) {
            let dependency_names = bindings
                .get(&package.name)
                .into_iter()
                .flat_map(|bound| bound.values());
            for dependency_name in dependency_names {
                let dependency_index = *indices_by_name.get(dependency_name).ok_or_else(|| {
                    WorkspaceError::Graph(format!(
                        "workspace dependency '{}' referenced by '{}' was not discovered",
                        dependency_name, package.name
                    ))
                })?;
                edges.insert((source_index, dependency_index));
            }
        }

        Ok(edges)
    }

    /// Returns number of package nodes currently stored.
    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    /// Returns true when graph contains no package nodes.
    pub fn is_empty(&self) -> bool {
        self.graph.node_count() == 0
    }

    /// Returns the workspaces `name`'s manifest depends on, by the dependency
    /// name it declares (`"foo": "workspace:*"` or a root `resolutions`
    /// redirect of `foo` both bind `foo`). Edges added for redirects below
    /// third-party packages have no declared name and aren't included; see
    /// [`PackageGraph::dependencies_of`] for every edge. Empty for a package
    /// the graph doesn't have.
    pub fn workspace_dependency_bindings(
        &self,
        name: &PackageName,
    ) -> impl Iterator<Item = (&str, &PackageName)> {
        self.bindings
            .get(name)
            .into_iter()
            .flat_map(|bound| bound.iter().map(|(key, target)| (key.as_str(), target)))
    }

    /// Returns packages that `name` directly depends on.
    pub fn dependencies_of(&self, name: &PackageName) -> Result<Vec<&PackageNode>, WorkspaceError> {
        let index = self.node_index(name)?;
        Ok(self
            .graph
            .neighbors_directed(index, Direction::Outgoing)
            .map(|dependency_index| &self.graph[dependency_index])
            .collect())
    }

    /// Returns node for package name.
    pub fn node(&self, name: &PackageName) -> Result<&PackageNode, WorkspaceError> {
        let index = self.node_index(name)?;
        Ok(&self.graph[index])
    }

    /// Returns packages that directly depend on `name`.
    pub fn dependents_of(&self, name: &PackageName) -> Result<Vec<&PackageNode>, WorkspaceError> {
        let index = self.node_index(name)?;
        Ok(self
            .graph
            .neighbors_directed(index, Direction::Incoming)
            .map(|dependent_index| &self.graph[dependent_index])
            .collect())
    }

    /// Returns seeds plus all packages that transitively depend on them.
    pub fn transitive_dependents_of(
        &self,
        seeds: impl IntoIterator<Item = PackageName>,
    ) -> Result<HashSet<PackageName>, WorkspaceError> {
        self.transitive_neighbors(seeds, Direction::Incoming)
    }

    /// Returns `name` plus all packages it transitively depends on.
    pub fn transitive_dependencies_of(
        &self,
        name: &PackageName,
    ) -> Result<HashSet<PackageName>, WorkspaceError> {
        self.transitive_neighbors([name.clone()], Direction::Outgoing)
    }

    fn transitive_neighbors(
        &self,
        seeds: impl IntoIterator<Item = PackageName>,
        direction: Direction,
    ) -> Result<HashSet<PackageName>, WorkspaceError> {
        let mut visited = HashSet::new();
        let mut pending = Vec::new();

        for seed in seeds {
            let Some(&index) = self.indices_by_name.get(&seed) else {
                continue;
            };
            if visited.insert(index) {
                pending.push(index);
            }
        }

        while let Some(index) = pending.pop() {
            for neighbor_index in self.graph.neighbors_directed(index, direction) {
                if visited.insert(neighbor_index) {
                    pending.push(neighbor_index);
                }
            }
        }

        Ok(visited
            .into_iter()
            .map(|index| self.graph[index].name.clone())
            .collect())
    }

    /// Returns build-order topological sequence with dependencies before dependents.
    ///
    /// No test pins the exact order among nodes with no dependency relation to
    /// each other, so a future `petgraph` bump that changed tie-breaking would
    /// have no automated tripwire here — it would need the same manual diff of
    /// `toposort` and the graph's neighbour-iteration order against the new
    /// version that the 0.6->0.8 bump required.
    pub fn topological_order(&self) -> Result<Vec<&PackageNode>, WorkspaceError> {
        let mut order = toposort(&self.graph, None).map_err(|cycle| {
            WorkspaceError::Graph(format!(
                "package graph cycle detected at {}",
                self.graph[cycle.node_id()].name
            ))
        })?;
        order.reverse();
        Ok(order.into_iter().map(|index| &self.graph[index]).collect())
    }

    /// Exposes underlying petgraph directed graph.
    pub fn as_graph(&self) -> &DiGraph<PackageNode, ()> {
        &self.graph
    }

    fn node_index(&self, name: &PackageName) -> Result<NodeIndex, WorkspaceError> {
        self.indices_by_name
            .get(name)
            .copied()
            .ok_or_else(|| WorkspaceError::Graph(format!("package '{}' not found in graph", name)))
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, fs, path::Path, path::PathBuf};

    use tempfile::tempdir;

    use super::{PackageGraph, PackageNode};
    use luchta_types::PackageName;

    #[test]
    fn builds_dependency_graph_and_queries_relationships() {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            package_name("@repo/a"),
            &[package_name("@repo/b")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            package_name("@repo/b"),
            &[package_name("@repo/c")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/c/package.json"),
            package_name("@repo/c"),
            &[],
            &[],
        );

        let graph = PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), package_name("@repo/a")),
            package_node(temp_dir.path().join("packages/b"), package_name("@repo/b")),
            package_node(temp_dir.path().join("packages/c"), package_name("@repo/c")),
        ])
        .expect("build graph");

        assert_eq!(
            package_names(
                graph
                    .dependencies_of(&PackageName::from("@repo/a"))
                    .expect("deps")
            ),
            vec!["@repo/b"]
        );
        assert_eq!(
            package_names(
                graph
                    .dependents_of(&PackageName::from("@repo/c"))
                    .expect("dependents")
            ),
            vec!["@repo/b"]
        );

        let order = package_names(graph.topological_order().expect("topological order"));
        assert_eq!(order, vec!["@repo/c", "@repo/b", "@repo/a"]);
    }

    #[test]
    fn returns_transitive_dependents_for_linear_chain_seeds() {
        let graph = transitive_dependents_graph();

        assert_transitive_dependents(
            &graph,
            [package_name("@repo/a")],
            ["@repo/a", "@repo/b", "@repo/c"],
        );
        assert_transitive_dependents(&graph, [package_name("@repo/b")], ["@repo/b", "@repo/c"]);
        assert_transitive_dependents(&graph, [package_name("@repo/c")], ["@repo/c"]);
        assert!(!graph
            .transitive_dependents_of([package_name("@repo/a")])
            .expect("transitive dependents")
            .contains(&package_name("@repo/d")));
    }

    #[test]
    fn transitive_dependents_skip_unknown_seed_packages() {
        let graph = transitive_dependents_graph();

        assert_transitive_dependents(
            &graph,
            [package_name("@repo/a"), package_name("@repo/missing")],
            ["@repo/a", "@repo/b", "@repo/c"],
        );
    }

    #[test]
    fn transitive_dependents_handle_cycles_without_looping() {
        let graph = transitive_dependents_graph();

        assert_transitive_dependents(&graph, [package_name("@repo/e")], ["@repo/e", "@repo/f"]);
    }

    #[test]
    fn stores_root_package_name() {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("package.json"),
            package_name("root"),
            &[],
            &[],
        );

        let graph = PackageGraph::build(vec![package_node(temp_dir.path(), package_name("root"))])
            .expect("build graph")
            .with_root_package(package_name("root"));

        assert_eq!(graph.root_package(), Some(&PackageName::from("root")));
    }

    #[test]
    fn topological_order_reports_cycle() {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            package_name("@repo/a"),
            &[package_name("@repo/b")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            package_name("@repo/b"),
            &[package_name("@repo/a")],
            &[],
        );

        let graph = PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), package_name("@repo/a")),
            package_node(temp_dir.path().join("packages/b"), package_name("@repo/b")),
        ])
        .expect("build graph");

        let error = graph.topological_order().expect_err("cycle expected");
        assert!(error.to_string().contains("cycle detected"));
    }

    #[test]
    fn ignores_external_dependencies() {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            package_name("@repo/a"),
            &[package_name("react")],
            &[package_name("eslint")],
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            package_name("@repo/b"),
            &[],
            &[],
        );

        let graph = PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), package_name("@repo/a")),
            package_node(temp_dir.path().join("packages/b"), package_name("@repo/b")),
        ])
        .expect("build graph");

        assert!(graph
            .dependencies_of(&PackageName::from("@repo/a"))
            .expect("deps")
            .is_empty());
        assert!(graph
            .dependents_of(&PackageName::from("@repo/b"))
            .expect("dependents")
            .is_empty());
        assert_eq!(graph.as_graph().edge_count(), 0);
    }

    fn transitive_dependents_graph() -> PackageGraph {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            package_name("@repo/a"),
            &[],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            package_name("@repo/b"),
            &[package_name("@repo/a")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/c/package.json"),
            package_name("@repo/c"),
            &[package_name("@repo/b")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/d/package.json"),
            package_name("@repo/d"),
            &[],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/e/package.json"),
            package_name("@repo/e"),
            &[package_name("@repo/f")],
            &[],
        );
        write_package(
            temp_dir.path().join("packages/f/package.json"),
            package_name("@repo/f"),
            &[package_name("@repo/e")],
            &[],
        );

        PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), package_name("@repo/a")),
            package_node(temp_dir.path().join("packages/b"), package_name("@repo/b")),
            package_node(temp_dir.path().join("packages/c"), package_name("@repo/c")),
            package_node(temp_dir.path().join("packages/d"), package_name("@repo/d")),
            package_node(temp_dir.path().join("packages/e"), package_name("@repo/e")),
            package_node(temp_dir.path().join("packages/f"), package_name("@repo/f")),
        ])
        .expect("build graph")
    }

    fn assert_transitive_dependents(
        graph: &PackageGraph,
        seeds: impl IntoIterator<Item = PackageName>,
        expected: impl IntoIterator<Item = &'static str>,
    ) {
        assert_eq!(
            package_name_set(
                graph
                    .transitive_dependents_of(seeds)
                    .expect("transitive dependents")
            ),
            hashset(expected)
        );
    }

    fn package_name(value: &'static str) -> PackageName {
        PackageName::from(value)
    }

    fn package_node(path: impl Into<PathBuf>, name: PackageName) -> PackageNode {
        PackageNode::new(name, path.into())
    }

    fn package_names(packages: Vec<&PackageNode>) -> Vec<String> {
        packages
            .into_iter()
            .map(|package| package.name.to_string())
            .collect()
    }

    fn package_name_set(packages: HashSet<PackageName>) -> HashSet<String> {
        packages
            .into_iter()
            .map(|package| package.to_string())
            .collect()
    }

    fn hashset(entries: impl IntoIterator<Item = &'static str>) -> HashSet<String> {
        entries.into_iter().map(str::to_string).collect()
    }

    fn write_package(
        path: impl AsRef<Path>,
        name: PackageName,
        dependencies: &[PackageName],
        dev_dependencies: &[PackageName],
    ) {
        let dependencies_json = dependency_entries_json(dependencies);
        let dev_dependencies_json = dependency_entries_json(dev_dependencies);
        write_json(
            path,
            &format!(
                r#"{{
                    "name": "{name}",
                    "scripts": {{ "build": "echo build" }},
                    "dependencies": {dependencies_json},
                    "devDependencies": {dev_dependencies_json}
                }}"#
            ),
        );
    }

    fn dependency_entries_json(entries: &[PackageName]) -> String {
        if entries.is_empty() {
            return "{}".to_string();
        }

        let joined = entries
            .iter()
            .map(|name| format!(r#""{name}": "workspace:*""#))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{{ {joined} }}")
    }

    fn write_json(path: impl AsRef<Path>, contents: &str) {
        let path = path.as_ref();
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dir");
        fs::write(path, contents).expect("write json");
    }
}

#[cfg(test)]
#[path = "package_graph_alias_tests.rs"]
mod alias_tests;
