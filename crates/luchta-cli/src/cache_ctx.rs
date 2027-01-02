use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Path, PathBuf},
    sync::Arc,
};

use globset::{Glob, GlobSetBuilder};
use luchta_cache::{
    env_hash, pkg_dep_hash, resolve_inputs_with_semantics_and_options,
    resolve_outputs_with_options, task_spec_hash, CurrentState, FileEntry, FileStateResolver,
    ListingCache, ResolveOptions,
};
use luchta_engine::{expand_task_inputs, InputExpansionError, TaskInputs};
use luchta_lockfiles::{Lockfile, LockfileFormat};
use luchta_types::{EnvSpec, InputPattern, PackageName, TaskDefinition};
use luchta_workspace::{
    explicit_npm_alias_target, npm_alias_target, FileSystemManifests, ManifestSource, PackageGraph,
    PackageNode, ResolutionOverride,
};
use miette::{IntoDiagnostic, Result};
use serde::Deserialize;

pub(crate) use crate::lockfile_state::{
    load_lockfile_state, parse_lockfile_content, LockfileState,
};
use crate::{
    graph_check::CheckedManifests,
    workspace_identity::{Lookup, WorkspaceIdentities},
};

pub(crate) struct PackageDirResolver {
    package_dir: PathBuf,
    pub(crate) repo_root: PathBuf,
    source_pkg: PackageName,
    pub(crate) package_graph: Arc<PackageGraph>,
    listing_cache: Arc<ListingCache>,
    /// See [`TaskDefinition::literal_inputs`].
    literal_inputs: Vec<String>,
}

impl PackageDirResolver {
    pub(crate) fn new(
        package_dir: PathBuf,
        repo_root: PathBuf,
        source_pkg: PackageName,
        package_graph: impl Into<Arc<PackageGraph>>,
        listing_cache: Arc<ListingCache>,
    ) -> Self {
        Self {
            package_dir,
            repo_root,
            source_pkg,
            package_graph: package_graph.into(),
            listing_cache,
            literal_inputs: Vec::new(),
        }
    }
}

/// Makes `resolver` also resolve the literal inputs of `definition`, which its
/// patterns alone can't tell from globs.
pub(crate) fn resolver_for_task(
    resolver: PackageDirResolver,
    definition: &TaskDefinition,
) -> PackageDirResolver {
    PackageDirResolver {
        literal_inputs: definition.literal_inputs.clone(),
        ..resolver
    }
}

fn format_expansion_error(error: &InputExpansionError) -> String {
    // The wrapped `error`'s Display already names the offending pattern and a
    // user-safe package label (root renders as "the workspace root", never the
    // internal `//root` sentinel), so we only add the `input` prefix here. This
    // read/skip path has no task context to include.
    format!("input \"{}\": {}", error.pattern(), error)
}

impl FileStateResolver for PackageDirResolver {
    fn resolve_inputs(
        &self,
        patterns: &[String],
        prior_entries: &[FileEntry],
    ) -> luchta_cache::Result<Vec<FileEntry>> {
        let requests = expand_task_inputs(
            TaskInputs {
                patterns,
                literals: &self.literal_inputs,
            },
            &self.source_pkg,
            &self.package_graph,
            &self.repo_root,
        )
        .map_err(|e| luchta_cache::CacheError::InputExpansion(format_expansion_error(&e)))?;
        resolve_inputs_with_semantics_and_options(
            &requests,
            ResolveOptions {
                prior_entries,
                listing_cache: Some(self.listing_cache.as_ref()),
            },
        )
    }

    fn resolve_outputs(
        &self,
        patterns: &[String],
        prior_entries: &[FileEntry],
    ) -> luchta_cache::Result<Vec<FileEntry>> {
        resolve_outputs_with_options(
            &self.package_dir,
            patterns,
            ResolveOptions {
                prior_entries,
                listing_cache: Some(self.listing_cache.as_ref()),
            },
        )
    }

    fn blake3_file(&self, path: &Path) -> luchta_cache::Result<[u8; 32]> {
        let full_path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.package_dir.join(path)
        };
        luchta_cache::blake3_file(&full_path)
    }
}

#[derive(Debug, Deserialize)]
struct PackageJsonExternalDeps {
    #[serde(default)]
    dependencies: HashMap<String, String>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: HashMap<String, String>,
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: HashMap<String, String>,
}

/// Kept apart from [`PackageJsonExternalDeps`] and unparsed, so a malformed
/// entry only matters to a task that selects it.
#[derive(Debug, Deserialize)]
struct PackageJsonPeerDeps {
    #[serde(default, rename = "peerDependencies")]
    peer_dependencies: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SelectedDependencyRoot {
    pub(crate) name: String,
    pub(crate) version: String,
    /// The directory of the package that declares it.
    pub(crate) origin_package_path: PathBuf,
}

/// The dependencies that packages declare, or those a task selects.
#[derive(Debug, Default)]
struct DependencyRoots {
    /// `dependencies`, `devDependencies` and `optionalDependencies`.
    installed: BTreeSet<SelectedDependencyRoot>,
    /// The ranges in `peerDependencies` by declaring package and name. The
    /// consumer decides what an external peer is, so only the ones that are
    /// workspaces add to a key.
    peers: BTreeMap<(PathBuf, String), serde_json::Value>,
}

impl DependencyRoots {
    fn read(manifests: &CheckedManifests<'_>, package_path: &Path) -> Result<Self> {
        let manifest = manifests.read(package_path)?;
        let installed =
            collect_external_dependencies(serde_json::from_str(&manifest).into_diagnostic()?);
        let peers: PackageJsonPeerDeps = serde_json::from_str(&manifest).into_diagnostic()?;
        Ok(Self {
            installed: dependency_roots_from_pairs(&installed, package_path),
            peers: peers
                .peer_dependencies
                .as_object()
                .into_iter()
                .flatten()
                .map(|(name, range)| ((package_path.to_owned(), name.clone()), range.clone()))
                .collect(),
        })
    }

    fn extend(&mut self, other: Self) {
        self.installed.extend(other.installed);
        self.peers.extend(other.peers);
    }

    /// Every root, as [`WorkspaceIdentities::pairs`] takes them.
    fn all(&self) -> Result<BTreeSet<SelectedDependencyRoot>> {
        let mut all = self.installed.clone();
        for ((package_path, name), range) in &self.peers {
            let range = range.as_str().ok_or_else(|| {
                miette::miette!(
                    "the range of `{name}` in the peerDependencies of {} isn't a string",
                    package_path.display()
                )
            })?;
            all.insert(SelectedDependencyRoot {
                name: name.clone(),
                version: range.to_owned(),
                origin_package_path: package_path.clone(),
            });
        }
        Ok(all)
    }
}

/// A package graph with the identities remembered for it, which are no use for
/// any other graph.
#[derive(Clone, Copy)]
pub(crate) struct IdentifiedGraph<'a> {
    pub(crate) package_graph: &'a PackageGraph,
    pub(crate) identities: &'a WorkspaceIdentities,
}

pub(crate) fn gather_pkg_dep_pairs(
    package: &PackageNode,
    graph: IdentifiedGraph<'_>,
    lockfile: &LockfileState,
) -> Result<Vec<(String, String)>> {
    gather_pkg_dep_pairs_from_source(package, graph, lockfile, &FileSystemManifests)
}

/// The pairs of everything `package` depends on: `(name, version)` for its
/// external dependencies and their lockfile closures, and what
/// [`WorkspaceIdentities::pairs`] gives for the workspaces. Manifests are read
/// from `manifests`: `--since` passes the base commit's git tree here so the
/// base closure uses the manifests that commit had.
///
/// Fails when the root manifest, the manifest of `package` or of a workspace
/// below it, or the lockfile no longer matches the graph.
pub(crate) fn gather_pkg_dep_pairs_from_source(
    package: &PackageNode,
    graph: IdentifiedGraph<'_>,
    lockfile: &LockfileState,
    manifests: &dyn ManifestSource,
) -> Result<Vec<(String, String)>> {
    let manifests = CheckedManifests::new(graph.package_graph, lockfile, manifests)?;
    let declared = DependencyRoots::read(&manifests, &package.path)?;
    pairs_for_dependency_roots(package, &manifests, graph.identities, &declared)
}

/// The same pairs, but only for the dependencies that `dependency_patterns`, a
/// task's `dependencies`, select.
///
/// Fails when the root manifest, a manifest the patterns read, that of a
/// workspace they reach or the lockfile no longer matches the graph, which
/// can't resolve declarations it wasn't built from. `package`'s own
/// manifest always counts as read, even when nothing is selected.
pub(crate) fn gather_pkg_dep_pairs_filtered(
    package: &PackageNode,
    graph: IdentifiedGraph<'_>,
    repo_root: &Path,
    lockfile: &LockfileState,
    dependency_patterns: &[String],
) -> Result<Vec<(String, String)>> {
    let manifests = CheckedManifests::new(graph.package_graph, lockfile, &FileSystemManifests)?;
    let declared = DependencyRoots::read(&manifests, &package.path)?;
    let selected = select_dependency_roots(
        package,
        &manifests,
        repo_root,
        dependency_patterns,
        &declared,
    )?;
    pairs_for_dependency_roots(package, &manifests, graph.identities, &selected)
}

/// The pairs to hash for `roots`. Without a lockfile only workspaces have any.
fn pairs_for_dependency_roots(
    package: &PackageNode,
    manifests: &CheckedManifests<'_>,
    identities: &WorkspaceIdentities,
    roots: &DependencyRoots,
) -> Result<Vec<(String, String)>> {
    let mut pairs = identities.pairs(manifests, &roots.all()?)?;
    let external = manifests
        .lockfile()
        .map(|lockfile| external_pairs(package, manifests, lockfile, identities, &roots.installed));
    pairs.extend(external.transpose()?.unwrap_or_default());
    Ok(pairs.into_iter().collect())
}

/// Hashed `(name, version)` pairs for the external dependencies in
/// `selected_roots` and their lockfile closures.
fn external_pairs(
    package: &PackageNode,
    manifests: &CheckedManifests<'_>,
    lockfile: &dyn Lockfile,
    identities: &WorkspaceIdentities,
    selected_roots: &BTreeSet<SelectedDependencyRoot>,
) -> Result<BTreeSet<(String, String)>> {
    let package_graph = manifests.package_graph();
    let (workspace_names, workspace_paths) = workspace_closure(package, package_graph)?;
    let mut pairs = BTreeSet::new();

    for selected_root in selected_roots {
        // Root `resolutions` decide what Yarn installed for the declared
        // range. A workspace has pairs of its own instead of an external
        // one; a portal to it still needs its own installed closure.
        let replacement = match resolution_override(package_graph, selected_root) {
            Some(ResolutionOverride::Workspace(_)) => continue,
            Some(
                ResolutionOverride::Replacement(replacement)
                | ResolutionOverride::WorkspacePortal { replacement, .. },
            ) => Some(replacement),
            None => None,
        };
        if is_covered_elsewhere(
            lockfile,
            selected_root,
            replacement.as_deref(),
            &workspace_names,
            &workspace_paths,
        ) {
            continue;
        }
        let replacement =
            replacement.map(|found| recorded_replacement(package_graph, lockfile, found));
        let lookup = Lookup {
            package_path: &selected_root.origin_package_path,
            name: &selected_root.name,
            range: &selected_root.version,
            replacement: replacement.as_deref(),
        };
        pairs.extend(identities.closures().installed_pairs(manifests, lookup)?);
    }

    Ok(pairs)
}

/// How `lockfile` spells a root `resolutions` value.
///
/// Berry binds the relative path of a `patch:` to the root, and the lockfile
/// lookup doesn't. It does find a `file:` or `portal:` as written, and those
/// have to stay that way: with an outdated lockfile it can find something
/// where the bound range doesn't, which would change the key.
fn recorded_replacement(
    package_graph: &PackageGraph,
    lockfile: &dyn Lockfile,
    replacement: String,
) -> String {
    let bound = package_graph
        .workspace_root()
        .filter(|_| lockfile.format() == LockfileFormat::YarnBerry)
        .filter(|_| replacement.starts_with("patch:"))
        .and_then(|root| package_graph.locator_bound_range(root, &replacement));
    bound.unwrap_or(replacement)
}

/// Names and paths of `package` and its workspace dependency closure. A
/// package outside the graph (an unnamed root) has no workspace edges.
fn workspace_closure(
    package: &PackageNode,
    package_graph: &PackageGraph,
) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let mut closure = if package_graph.node(&package.name).is_ok() {
        package_graph
            .dependencies_of(&package.name)
            .into_diagnostic()?
    } else {
        Vec::new()
    };
    closure.push(package);
    let names = closure
        .iter()
        .map(|node| node.name.as_str().to_owned())
        .collect();
    let paths = closure
        .iter()
        .map(|node| node.path.to_string_lossy().into_owned())
        .collect();
    Ok((names, paths))
}

/// Returns whether `selected` has no external pairs: a workspace in the
/// closure, which [`WorkspaceIdentities`] covers, or a linked directory, which
/// nothing does. A `file:` replacement is hashed: Yarn fetches it like a
/// registry package and records its checksum and dependencies. A `portal:`
/// is hashed for the dependencies the lockfile records for it.
fn is_covered_elsewhere(
    lockfile: &dyn luchta_lockfiles::Lockfile,
    selected: &SelectedDependencyRoot,
    replacement: Option<&str>,
    workspace_names: &BTreeSet<String>,
    workspace_paths: &BTreeSet<String>,
) -> bool {
    match replacement {
        // A portal may point at a workspace directory without sharing its
        // installed identity. Neither that edge nor a workspace-named key
        // covers the portal locator's own dependency resolutions.
        Some(replacement) => is_linked_directory(replacement),
        None => {
            should_skip_dependency_spec(
                &selected.name,
                &selected.version,
                workspace_names,
                workspace_paths,
            ) && !installed_from_registry(
                lockfile,
                &selected.origin_package_path,
                &selected.name,
                &selected.version,
            )
        }
    }
}

/// Returns how root `resolutions` override `selected`, as declared by the
/// workspace it came from. `None` without a matching entry.
fn resolution_override(
    package_graph: &PackageGraph,
    selected: &SelectedDependencyRoot,
) -> Option<ResolutionOverride> {
    package_graph.resolution_override_at(
        &selected.origin_package_path,
        &selected.name,
        &selected.version,
    )
}

/// The manifest's dependencies, with `devDependencies` winning over
/// `dependencies` as in the package graph, plus `optionalDependencies`.
fn collect_external_dependencies(package_json: PackageJsonExternalDeps) -> Vec<(String, String)> {
    luchta_workspace::effective_dependencies(
        &package_json.dependencies,
        &package_json.dev_dependencies,
    )
    .map(|(name, range)| (name.clone(), range.clone()))
    .chain(package_json.optional_dependencies)
    .collect()
}

fn select_dependency_roots(
    package: &PackageNode,
    manifests: &CheckedManifests<'_>,
    repo_root: &Path,
    dependency_patterns: &[String],
    declared: &DependencyRoots,
) -> Result<DependencyRoots> {
    let package_graph = manifests.package_graph();
    let mut selected = DependencyRoots::default();

    for raw_pattern in dependency_patterns {
        let pattern = raw_pattern.parse::<InputPattern>().into_diagnostic()?;
        match pattern {
            InputPattern::SamePackage(glob) => {
                insert_matching_dependency_roots(&mut selected, declared, &glob)?;
            }
            InputPattern::DirectUpstream(glob) => {
                let mut candidates = DependencyRoots::default();
                for upstream in package_graph
                    .dependencies_of(&package.name)
                    .into_diagnostic()?
                {
                    candidates.extend(DependencyRoots::read(manifests, &upstream.path)?);
                }
                insert_matching_dependency_roots(&mut selected, &candidates, &glob)?;
            }
            InputPattern::TransitiveUpstream(glob) => {
                let mut candidates = DependencyRoots::default();
                for upstream_name in package_graph
                    .transitive_dependencies_of(&package.name)
                    .into_diagnostic()?
                    .into_iter()
                    .filter(|upstream_name| upstream_name != &package.name)
                {
                    let upstream = package_graph.node(&upstream_name).into_diagnostic()?;
                    candidates.extend(DependencyRoots::read(manifests, &upstream.path)?);
                }
                insert_matching_dependency_roots(&mut selected, &candidates, &glob)?;
            }
            InputPattern::Specific(package_name, glob) => {
                let target_path =
                    specific_package_path(package_graph, repo_root, &package_name, raw_pattern)?;
                let candidates = DependencyRoots::read(manifests, &target_path)?;
                insert_matching_dependency_roots(&mut selected, &candidates, &glob)?;
            }
            InputPattern::Root(glob) => {
                let candidates = DependencyRoots::read(manifests, repo_root)?;
                insert_matching_dependency_roots(&mut selected, &candidates, &glob)?;
            }
        }
    }

    Ok(selected)
}

fn insert_matching_dependency_roots(
    selected: &mut DependencyRoots,
    candidates: &DependencyRoots,
    glob: &str,
) -> Result<()> {
    let mut builder = GlobSetBuilder::new();
    builder.add(Glob::new(glob).into_diagnostic()?);
    let globset = builder.build().into_diagnostic()?;
    let installed = candidates.installed.iter();
    selected.installed.extend(
        installed
            .filter(|candidate| globset.is_match(candidate.name.as_str()))
            .cloned(),
    );
    let peers = candidates.peers.iter();
    selected.peers.extend(
        peers
            .filter(|((_, name), _)| globset.is_match(name.as_str()))
            .map(|(peer, range)| (peer.clone(), range.clone())),
    );
    Ok(())
}

fn dependency_roots_from_pairs(
    dependencies: &[(String, String)],
    package_path: &Path,
) -> BTreeSet<SelectedDependencyRoot> {
    dependencies
        .iter()
        .map(|(name, version)| SelectedDependencyRoot {
            name: name.clone(),
            version: version.clone(),
            origin_package_path: package_path.to_path_buf(),
        })
        .collect()
}

fn specific_package_path(
    package_graph: &PackageGraph,
    repo_root: &Path,
    package_name: &PackageName,
    pattern: &str,
) -> Result<std::path::PathBuf> {
    if package_name.is_root() {
        return Ok(repo_root.to_path_buf());
    }

    package_graph
        .node(package_name)
        .map(|node| node.path.clone())
        .map_err(|_| {
            miette::miette!(
                "unknown package '{}' in dependency pattern '{}'",
                package_name,
                pattern
            )
        })
}

pub fn build_current_state<'a>(
    task_def: &'a TaskDefinition,
    merged_env: &'a BTreeMap<String, EnvSpec>,
    dep_outputs: BTreeMap<String, [u8; 32]>,
    pkg_dep_pairs: &'a [(String, String)],
    resolver: &'a dyn FileStateResolver,
    nonce: Option<&'a str>,
) -> CurrentState<'a> {
    CurrentState {
        task_spec_hash: task_spec_hash(task_def, nonce),
        // Hash declared merged EnvSpec only. Built-in passthrough whitelist vars are
        // injected later into ExecutionRequest.env, so whitelist-only ambient changes
        // never enter env_hash.
        env_hash: env_hash(merged_env, |name| std::env::var(name).ok()),
        pkg_dep_hash: pkg_dep_hash(pkg_dep_pairs),
        dep_outputs,
        cache_nonce: nonce,
        declared_input_patterns: &task_def.inputs,
        declared_output_patterns: &task_def.outputs,
        resolver,
    }
}

/// Returns whether the lockfile shows a declaration that names a workspace
/// was installed from outside the project. Yarn links a workspace only when
/// its version satisfies the range, so next to a local `has-flag@1.0.0`,
/// both `hf: npm:has-flag@^4` and a plain `has-flag: ^4` install the
/// registry package, which must be hashed like any other. The name can
/// enter the closure through another package's edge (such as `app`'s
/// `hf1: npm:has-flag@^1`), so a plain range is checked too. Local protocols
/// never resolve to the registry.
pub(crate) fn installed_from_registry(
    lockfile: &dyn luchta_lockfiles::Lockfile,
    package_path: &Path,
    name: &str,
    version: &str,
) -> bool {
    !is_local_protocol(version)
        && lockfile.resolves_outside_workspaces(&package_path.to_string_lossy(), name, version)
}

/// Specifiers Yarn resolves to a directory on disk rather than a package it
/// downloads; there is nothing in the lockfile worth hashing for them.
fn is_local_protocol(version: &str) -> bool {
    ["workspace:", "link:", "portal:", "file:"]
        .iter()
        .any(|protocol| version.starts_with(protocol))
}

/// Replacement specifiers Yarn links in place with nothing in the lockfile
/// to hash. A `portal:` is linked too, but Yarn resolves its dependencies
/// and records them under its entry, so it's hashed like `file:`.
fn is_linked_directory(replacement: &str) -> bool {
    ["workspace:", "link:"]
        .iter()
        .any(|protocol| replacement.starts_with(protocol))
}

fn should_skip_dependency_spec(
    name: &str,
    version: &str,
    workspace_names: &BTreeSet<String>,
    workspace_paths: &BTreeSet<String>,
) -> bool {
    // `"@example/a": "npm:lodash@4"` installs lodash even when `@example/a`
    // is a workspace, so an explicit alias decides by its target alone.
    if let Some(target) = explicit_npm_alias_target(version) {
        return workspace_names.contains(target);
    }
    is_local_protocol(version)
        || workspace_names.contains(name)
        || npm_alias_target(version).is_some_and(|target| workspace_names.contains(target))
        || workspace_paths.iter().any(|path| version.contains(path))
}

/// Gathering for tests that build a graph for one call.
#[cfg(test)]
mod once {
    use super::*;

    /// Drops what a workspace provides, which is an opaque hash. The pair that
    /// says which workspace a dependency binds to stays.
    pub(super) fn without_digests(pairs: &[(String, String)]) -> Vec<(&str, &str)> {
        pairs
            .iter()
            .filter(|(name, _)| !name.starts_with("workspace:"))
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    pub(super) fn gather_pkg_dep_pairs(
        package: &PackageNode,
        package_graph: &PackageGraph,
        lockfile: &LockfileState,
    ) -> Result<Vec<(String, String)>> {
        let graph = IdentifiedGraph {
            package_graph,
            identities: &WorkspaceIdentities::new(Vec::new()),
        };
        super::gather_pkg_dep_pairs(package, graph, lockfile)
    }

    pub(super) fn gather_pkg_dep_pairs_filtered(
        package: &PackageNode,
        package_graph: &PackageGraph,
        repo_root: &Path,
        lockfile: &LockfileState,
        patterns: &[String],
    ) -> Result<Vec<(String, String)>> {
        let graph = IdentifiedGraph {
            package_graph,
            identities: &WorkspaceIdentities::new(Vec::new()),
        };
        super::gather_pkg_dep_pairs_filtered(package, graph, repo_root, lockfile, patterns)
    }
}

#[cfg(test)]
#[path = "cache_ctx_resolution_tests.rs"]
mod resolution_tests;

#[cfg(test)]
mod tests {
    use std::fs;

    use super::once::{gather_pkg_dep_pairs, gather_pkg_dep_pairs_filtered, without_digests};
    use super::*;
    use luchta_types::PackageName;
    use luchta_workspace::PackageNode;
    use tempfile::TempDir;

    const BERRY_CHECKSUM_FIXTURE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
  checksum: 10/leftpad1
  dependencies:
    repeat-string: "npm:^3.0.0"

"repeat-string@npm:^3.0.0":
  version: 3.0.0
  resolution: "repeat-string@npm:3.0.0"
  checksum: 10/repeat3
"#;

    const YARN1_PARSE_FIXTURE: &str = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#abc123"
  integrity sha512-leftpad1
"#;

    #[test]
    fn parse_lockfile_content_blank_is_absent() {
        for content in ["", " \t\r\n "] {
            assert!(matches!(
                parse_lockfile_content(content),
                LockfileState::Absent
            ));
        }
    }

    #[test]
    fn parse_lockfile_content_garbage_is_failed() {
        match parse_lockfile_content("not-a-real-lockfile") {
            LockfileState::Failed(msg) => assert!(!msg.is_empty()),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn parse_lockfile_content_valid_formats_are_parsed() {
        for (content, expected_identity) in [
            (
                BERRY_CHECKSUM_FIXTURE,
                "1.0.0 resolution=left-pad@npm:1.0.0 checksum=10/leftpad1",
            ),
            (
                YARN1_PARSE_FIXTURE,
                "1.0.0 resolved=https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#abc123 integrity=sha512-leftpad1",
            ),
        ] {
            let LockfileState::Parsed(lockfile) = parse_lockfile_content(content) else {
                panic!("valid lockfile should parse");
            };
            let package = lockfile
                .resolve_package("", "left-pad", "^1.0.0")
                .expect("resolution should succeed")
                .expect("package should exist");
            assert_eq!(package.lock_identity, expected_identity);
        }
    }

    #[test]
    fn load_lockfile_state_read_error_is_failed() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("yarn.lock")).unwrap();
        match load_lockfile_state(dir.path()) {
            LockfileState::Failed(msg) => assert!(!msg.is_empty()),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    fn assert_checksum_changes_dep_pairs(checksum: &str, changed_dependency: &str) {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(dir.path(), r#"{"dependencies":{"left-pad":"^1.0.0"}}"#);
        fs::write(dir.path().join("yarn.lock"), BERRY_CHECKSUM_FIXTURE).unwrap();
        let base = parse_lockfile_content(BERRY_CHECKSUM_FIXTURE);
        let changed = BERRY_CHECKSUM_FIXTURE.replace(checksum, "10/changed");
        let head = parse_lockfile_content(&changed);
        let base_pairs =
            gather_pkg_dep_pairs(&package, &lone_graph(&package), &base).expect("base pairs");
        let head_pairs =
            gather_pkg_dep_pairs(&package, &lone_graph(&package), &head).expect("head pairs");

        assert_eq!(base_pairs.len(), 2);
        assert_eq!(head_pairs.len(), 2);
        assert_ne!(base_pairs, head_pairs);
        assert_ne!(pkg_dep_hash(&base_pairs), pkg_dep_hash(&head_pairs));
        for ((base_name, base_identity), (head_name, head_identity)) in
            base_pairs.iter().zip(&head_pairs)
        {
            assert_eq!(base_name, head_name);
            assert_eq!(
                base_identity != head_identity,
                base_name == changed_dependency
            );
        }
    }

    #[test]
    fn gather_pkg_dep_pairs_detects_direct_checksum_only_change() {
        assert_checksum_changes_dep_pairs("10/leftpad1", "left-pad");
    }

    #[test]
    fn gather_pkg_dep_pairs_detects_transitive_checksum_only_change() {
        assert_checksum_changes_dep_pairs("10/repeat3", "repeat-string");
    }

    #[test]
    fn load_lockfile_state_missing_file_is_absent() {
        // No yarn.lock at all -> Absent (caching proceeds with empty pairs).
        let dir = TempDir::new().unwrap();
        match load_lockfile_state(dir.path()) {
            LockfileState::Absent => {}
            other => panic!("expected Absent, got {other:?}"),
        }
    }

    #[test]
    fn load_lockfile_state_empty_file_is_absent() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("yarn.lock"), "   \n").unwrap();
        match load_lockfile_state(dir.path()) {
            LockfileState::Absent => {}
            other => panic!("expected Absent, got {other:?}"),
        }
    }

    #[test]
    fn load_lockfile_state_unparseable_file_is_failed() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("yarn.lock"), "not-a-real-lockfile").unwrap();
        match load_lockfile_state(dir.path()) {
            LockfileState::Failed(msg) => assert!(!msg.is_empty()),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn gather_pkg_dep_pairs_absent_lockfile_yields_no_pairs() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(dir.path(), "{}\n");
        let pairs = gather_pkg_dep_pairs(&package, &lone_graph(&package), &LockfileState::Absent)
            .expect("absent lockfile should not error");
        assert!(pairs.is_empty());
    }

    #[test]
    fn gather_pkg_dep_pairs_failed_lockfile_errors() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(dir.path(), "{}\n");
        let err = gather_pkg_dep_pairs(
            &package,
            &lone_graph(&package),
            &LockfileState::Failed("boom".into()),
        )
        .expect_err("failed lockfile should error");
        assert!(format!("{err}").contains("boom"));
    }

    /// The dependencies selected besides peers, for a `package` that declares
    /// `dependencies`.
    fn select_dependency_roots(
        package: &PackageNode,
        manifests: &CheckedManifests<'_>,
        repo_root: &Path,
        patterns: &[String],
        dependencies: &[(String, String)],
    ) -> Result<BTreeSet<SelectedDependencyRoot>> {
        let declared = DependencyRoots {
            installed: dependency_roots_from_pairs(dependencies, &package.path),
            ..DependencyRoots::default()
        };
        super::select_dependency_roots(package, manifests, repo_root, patterns, &declared)
            .map(|selected| selected.installed)
    }

    #[test]
    fn select_dependency_roots_preserves_upstream_origin_and_version() {
        let source_dir = TempDir::new().unwrap();
        write_package_json(
            source_dir.path(),
            "{\"name\":\"@repo/app\",\"dependencies\":{\"@repo/lib\":\"workspace:*\",\"left-pad\":\"^1.0.0\"}}\n",
        );
        let source = PackageNode::new(
            PackageName::from("@repo/app"),
            source_dir.path().to_path_buf(),
        );

        let upstream_dir = TempDir::new().unwrap();
        write_package_json(
            upstream_dir.path(),
            "{\"name\":\"@repo/lib\",\"dependencies\":{\"chalk\":\"^5.0.0\",\"kleur\":\"^4.0.0\"}}\n",
        );
        let upstream = PackageNode::new(
            PackageName::from("@repo/lib"),
            upstream_dir.path().to_path_buf(),
        );

        let graph = PackageGraph::build(vec![upstream.clone(), source.clone()])
            .expect("graph")
            .with_root_package(PackageName::from("//root"));

        let selected = select_dependency_roots(
            &source,
            &checked_manifests(&graph),
            source_dir.path(),
            &["^chalk".to_string()],
            &[("left-pad".to_string(), "^1.0.0".to_string())],
        )
        .expect("select roots");

        assert_eq!(selected.len(), 1);
        let root = selected.iter().next().expect("root");
        assert_eq!(root.name, "chalk");
        assert_eq!(root.version, "^5.0.0");
        assert_eq!(root.origin_package_path, upstream.path);
    }

    fn checked_manifests(graph: &PackageGraph) -> CheckedManifests<'_> {
        CheckedManifests::new(graph, &LockfileState::Absent, &FileSystemManifests)
            .expect("checked manifests")
    }

    #[test]
    fn select_dependency_roots_default_parity_matches_source_dependencies() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(dir.path(), "{}\n");
        let external_dependencies = vec![
            ("left-pad".to_string(), "^1.0.0".to_string()),
            ("chalk".to_string(), "^5.0.0".to_string()),
        ];

        let selected = select_dependency_roots(
            &package,
            &checked_manifests(&lone_graph(&package)),
            dir.path(),
            &["**/*".to_string()],
            &external_dependencies,
        )
        .expect("select roots");

        let expected = dependency_roots_from_pairs(&external_dependencies, dir.path());
        assert_eq!(selected, expected);
    }

    #[test]
    fn select_dependency_roots_transitive_upstream_excludes_source_package() {
        let transitive_dir = TempDir::new().unwrap();
        write_package_json(
            transitive_dir.path(),
            "{\"name\":\"@repo/core\",\"dependencies\":{\"lodash\":\"^4.17.0\"}}\n",
        );
        let transitive = PackageNode::new(
            PackageName::from("@repo/core"),
            transitive_dir.path().to_path_buf(),
        );

        let upstream_dir = TempDir::new().unwrap();
        write_package_json(
            upstream_dir.path(),
            "{\"name\":\"@repo/lib\",\"dependencies\":{\"@repo/core\":\"workspace:*\",\"chalk\":\"^5.0.0\"}}\n",
        );
        let upstream = PackageNode::new(
            PackageName::from("@repo/lib"),
            upstream_dir.path().to_path_buf(),
        );

        let source_dir = TempDir::new().unwrap();
        write_package_json(
            source_dir.path(),
            "{\"name\":\"@repo/app\",\"dependencies\":{\"@repo/lib\":\"workspace:*\",\"left-pad\":\"^1.0.0\"}}\n",
        );
        let source = PackageNode::new(
            PackageName::from("@repo/app"),
            source_dir.path().to_path_buf(),
        );

        let graph = PackageGraph::build(vec![transitive.clone(), upstream.clone(), source.clone()])
            .expect("graph")
            .with_root_package(PackageName::from("//root"));

        let selected = select_dependency_roots(
            &source,
            &checked_manifests(&graph),
            source_dir.path(),
            &["^^*".to_string()],
            &[("left-pad".to_string(), "^1.0.0".to_string())],
        )
        .expect("select roots");

        let names = selected
            .into_iter()
            .map(|root| root.name)
            .collect::<BTreeSet<_>>();
        assert!(names.contains("chalk"));
        assert!(names.contains("lodash"));
        assert!(!names.contains("left-pad"));
    }

    #[test]
    fn should_skip_dependency_spec_returns_true_for_workspace_prefix() {
        let names = BTreeSet::new();
        let paths = BTreeSet::new();
        assert!(should_skip_dependency_spec(
            "foo",
            "workspace:*",
            &names,
            &paths,
        ));
    }

    #[test]
    fn should_skip_dependency_spec_returns_true_for_workspace_name_match() {
        let names = BTreeSet::from(["foo".to_owned()]);
        let paths = BTreeSet::new();
        assert!(should_skip_dependency_spec("foo", "1.0.0", &names, &paths));
    }

    #[test]
    fn should_skip_dependency_spec_skips_npm_alias_to_workspace_only() {
        let names = BTreeSet::from(["@example/fork".to_owned()]);
        let paths = BTreeSet::new();
        assert!(should_skip_dependency_spec(
            "upstream",
            "npm:@example/fork@1.0.0",
            &names,
            &paths,
        ));
        assert!(!should_skip_dependency_spec(
            "upstream",
            "npm:@example/elsewhere@1.0.0",
            &names,
            &paths,
        ));
        // A workspace-named key aliased to an outside package is external.
        assert!(!should_skip_dependency_spec(
            "@example/fork",
            "npm:lodash@4",
            &names,
            &paths,
        ));
        assert!(should_skip_dependency_spec(
            "@example/fork",
            "npm:^1.0.0",
            &names,
            &paths,
        ));
    }

    /// Lockfile Yarn 4.14.1 writes when `hf: npm:has-flag@^4` sits beside a
    /// local `has-flag@1.0.0` workspace: the alias installs the registry
    /// package, so it is hashed, while `hf1: npm:has-flag@^1` links the
    /// workspace and is not.
    #[test]
    fn gather_pkg_dep_pairs_hashes_alias_installed_from_registry() {
        let root = TempDir::new().unwrap();
        write_package_json(
            root.path(),
            r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#,
        );
        let app_dir = root.path().join("packages/app");
        let fork_dir = root.path().join("packages/fork");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&fork_dir).unwrap();
        write_package_json(
            &app_dir,
            r#"{"name":"app","dependencies":{"hf":"npm:has-flag@^4","hf1":"npm:has-flag@^1"}}"#,
        );
        write_package_json(&fork_dir, r#"{"name":"has-flag","version":"1.0.0"}"#);
        const LOCKFILE: &str = r#"__metadata:
  version: 9
  cacheKey: 10c0

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    hf: "npm:has-flag@^4"
    hf1: "npm:has-flag@^1"

"has-flag@workspace:packages/fork, hf1@npm:has-flag@^1":
  version: 0.0.0-use.local
  resolution: "has-flag@workspace:packages/fork"

"hf@npm:has-flag@^4":
  version: 4.0.0
  resolution: "has-flag@npm:4.0.0"
  checksum: 10c0/hf4
"#;
        fs::write(root.path().join("yarn.lock"), LOCKFILE).unwrap();
        let app = PackageNode::new(PackageName::from("app"), app_dir);
        let fork = PackageNode::new(PackageName::from("has-flag"), fork_dir);
        let graph =
            PackageGraph::build_for_workspace(vec![app.clone(), fork], root.path()).expect("graph");
        assert!(graph
            .dependencies_of(&PackageName::from("app"))
            .expect("app deps")
            .iter()
            .any(|package| package.name.as_str() == "has-flag"));

        let lockfile = parse_lockfile_content(LOCKFILE);
        let pairs = gather_pkg_dep_pairs(&app, &graph, &lockfile).expect("pairs");

        assert_eq!(
            without_digests(&pairs),
            [
                (
                    "hf",
                    "4.0.0 resolution=has-flag@npm:4.0.0 checksum=10c0/hf4"
                ),
                ("workspace-root:packages/app:hf1", "packages/fork"),
            ]
        );
    }

    /// Berry lockfile as Yarn writes it for the root manifest below: the
    /// redirected `other-pkg` has no entry of its own, and `left-pad` is
    /// keyed by its replacement. The stale `other-pkg@npm:^1.0.0` entry stands
    /// in for a lockfile not yet updated, which must still not be hashed.
    const RESOLUTIONS_LOCKFILE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"app@workspace:packages/app":
  version: 0.0.0-use.local
  resolution: "app@workspace:packages/app"
  dependencies:
    left-pad: "npm:^1.0.0"
    other-pkg: "npm:^1.0.0"

"fork@workspace:packages/fork, other-pkg@workspace:packages/fork":
  version: 0.0.0-use.local
  resolution: "fork@workspace:packages/fork"

"left-pad@npm:1.3.0":
  version: 1.3.0
  resolution: "left-pad@npm:1.3.0"
  checksum: 10/leftpad13

"other-pkg@npm:^1.0.0":
  version: 1.0.0
  resolution: "other-pkg@npm:1.0.0"
  checksum: 10/other1
"#;

    #[test]
    fn gather_pkg_dep_pairs_applies_root_resolutions() {
        let root = TempDir::new().unwrap();
        write_package_json(
            root.path(),
            r#"{"name":"root","private":true,"workspaces":["packages/*"],
                "packageManager":"yarn@4.14.1",
                "resolutions":{"other-pkg":"workspace:packages/fork","left-pad":"1.3.0"}}"#,
        );
        let app_dir = root.path().join("packages/app");
        let fork_dir = root.path().join("packages/fork");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&fork_dir).unwrap();
        write_package_json(
            &app_dir,
            r#"{"name":"app","dependencies":{"other-pkg":"^1.0.0","left-pad":"^1.0.0"}}"#,
        );
        write_package_json(&fork_dir, r#"{"name":"fork","version":"1.0.0"}"#);
        let app = PackageNode::new(PackageName::from("app"), app_dir);
        let fork = PackageNode::new(PackageName::from("fork"), fork_dir);
        let graph =
            PackageGraph::build_for_workspace(vec![app.clone(), fork], root.path()).expect("graph");

        let lockfile = parse_lockfile_content(RESOLUTIONS_LOCKFILE);
        let pairs = gather_pkg_dep_pairs(&app, &graph, &lockfile).expect("pairs");

        assert_eq!(
            without_digests(&pairs),
            [
                (
                    "left-pad",
                    "1.3.0 resolution=left-pad@npm:1.3.0 checksum=10/leftpad13"
                ),
                ("workspace-root:packages/app:other-pkg", "packages/fork"),
            ]
        );
    }

    /// A root manifest without `name` isn't a graph node, but Yarn still
    /// applies root `resolutions` to its own dependencies.
    #[test]
    fn gather_pkg_dep_pairs_applies_root_resolutions_to_unnamed_root() {
        let root = TempDir::new().unwrap();
        write_package_json(
            root.path(),
            r#"{"private":true,"workspaces":["packages/*"],
                "dependencies":{"left-pad":"^1.0.0"},
                "resolutions":{"left-pad":"1.3.0"}}"#,
        );
        let fork_dir = root.path().join("packages/fork");
        fs::create_dir_all(&fork_dir).unwrap();
        write_package_json(&fork_dir, r#"{"name":"fork","version":"1.0.0"}"#);
        let fork = PackageNode::new(PackageName::from("fork"), fork_dir);
        fs::write(root.path().join("yarn.lock"), RESOLUTIONS_LOCKFILE).unwrap();
        let graph =
            PackageGraph::build_for_workspace(vec![fork.clone()], root.path()).expect("graph");

        let lockfile = parse_lockfile_content(RESOLUTIONS_LOCKFILE);
        let pairs = gather_pkg_dep_pairs_filtered(
            &fork,
            &graph,
            root.path(),
            &lockfile,
            &["#left-pad".to_string()],
        )
        .expect("pairs");
        // A root task gets a node that isn't in the graph.
        let root_task = PackageNode::new(PackageName::from("root"), root.path().to_path_buf());
        assert_eq!(
            gather_pkg_dep_pairs(&root_task, &graph, &lockfile).expect("root pairs"),
            pairs
        );

        assert_eq!(
            pairs,
            vec![(
                "left-pad".to_string(),
                "1.3.0 resolution=left-pad@npm:1.3.0 checksum=10/leftpad13".to_string()
            )]
        );
    }

    fn make_package(path: &Path) -> PackageNode {
        PackageNode::new(PackageName::from("pkg"), path.to_path_buf())
    }

    /// A graph holding only `package`, rooted at its own directory.
    fn lone_graph(package: &PackageNode) -> PackageGraph {
        PackageGraph::build_for_workspace(vec![package.clone()], &package.path).expect("graph")
    }

    fn write_package_json(dir: &Path, contents: &str) {
        fs::write(dir.join("package.json"), contents).unwrap();
    }

    // =============================================================================
    // Phase 2: dependencies filter tests
    // =============================================================================

    /// Test 1: default_dependencies_includes_all — a task WITHOUT an explicit
    /// `dependencies` filter (default `["**/*"]`) produces the SAME dep-pair set /
    /// same pkg_dep_hash as the full Phase-1 closure.
    #[test]
    fn default_dependencies_includes_all_yarn1() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        // Source package depends on left-pad and chalk
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0","chalk":"^5.0.0"}}"#,
        );
        // Yarn v1 lockfile with resolved versions
        let lockfile_content = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-XI5MPzVNApjAyhQzZWn7Q4oJ4kBzP4Qzy6wKzH8w0v7lidh+NROm4tW7x1YgnPZXoqBYwygJyI072QtdgQXl3g==

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk0
"#;
        fs::write(dir.path().join("yarn.lock"), lockfile_content).unwrap();

        let lockfile_state = load_lockfile_state(dir.path());
        let pairs_unfiltered =
            gather_pkg_dep_pairs(&package, &lone_graph(&package), &lockfile_state)
                .expect("gather unfiltered should succeed");
        let pairs_default_filtered = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &["**/*".to_string()],
        )
        .expect("gather filtered default should succeed");

        // Default filter produces same pairs as unfiltered
        assert_eq!(
            pairs_unfiltered, pairs_default_filtered,
            "default **/* filter should match unfiltered closure"
        );
    }

    /// Test 1 (Berry variant): default filter produces same pairs.
    #[test]
    fn default_dependencies_includes_all_yarn_berry() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0","chalk":"^5.0.0"}}"#,
        );
        let lockfile_content = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
  checksum: 10/c84e2417581bbb8eaf2b9e3d7a122e572ab1af37
  languageName: node
  linkType: hard

"chalk@npm:^5.0.0":
  version: 5.0.0
  resolution: "chalk@npm:5.0.0"
  checksum: 10/abc123def456
  languageName: node
  linkType: hard

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    left-pad: "npm:^1.0.0"
    chalk: "npm:^5.0.0"
  languageName: node
  linkType: soft
"#;
        fs::write(dir.path().join("yarn.lock"), lockfile_content).unwrap();

        let lockfile_state = load_lockfile_state(dir.path());
        let pairs_unfiltered =
            gather_pkg_dep_pairs(&package, &lone_graph(&package), &lockfile_state)
                .expect("gather unfiltered should succeed");
        let pairs_default_filtered = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &["**/*".to_string()],
        )
        .expect("gather filtered default should succeed");

        assert_eq!(
            pairs_unfiltered, pairs_default_filtered,
            "default **/* filter should match unfiltered closure (Berry)"
        );
    }

    /// Test 2: filter_narrows_roots — with a filter selecting only one dep,
    /// changing a NON-matched external dep does NOT change the resulting pairs/hash,
    /// while changing the matched dep DOES.
    #[test]
    fn filter_narrows_roots_yarn1() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        // Source depends on left-pad and chalk; filter selects only left-pad
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0","chalk":"^5.0.0"}}"#,
        );
        // Base lockfile with left-pad@1.0.0 and chalk@5.0.0
        let lockfile_v1 = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-leftpad1

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk5
"#;
        // Lockfile where left-pad version changed to 1.1.0 (matched by filter)
        let lockfile_leftpad_bump = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.1.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.1.0.tgz#different"
  integrity sha512-leftpad11

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk5
"#;
        // Lockfile where chalk version changed to 5.1.0 (NOT matched by filter)
        let lockfile_chalk_bump = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-leftpad1

chalk@^5.0.0:
  version "5.1.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.1.0.tgz#different"
  integrity sha512-chalk51
"#;

        fs::write(dir.path().join("yarn.lock"), lockfile_v1).unwrap();
        let lockfile_state = load_lockfile_state(dir.path());
        let pairs_base = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");

        // left-pad bump changes pairs (matched)
        fs::write(dir.path().join("yarn.lock"), lockfile_leftpad_bump).unwrap();
        let lockfile_state_matched = load_lockfile_state(dir.path());
        let pairs_leftpad_bump = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state_matched,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");
        assert_ne!(
            pairs_base, pairs_leftpad_bump,
            "matched dep version change should affect pairs"
        );

        // chalk bump does NOT change pairs (not matched)
        fs::write(dir.path().join("yarn.lock"), lockfile_chalk_bump).unwrap();
        let lockfile_state_unmatched = load_lockfile_state(dir.path());
        let pairs_chalk_bump = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state_unmatched,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");
        assert_eq!(
            pairs_base, pairs_chalk_bump,
            "non-matched dep version change should not affect filtered pairs"
        );
    }

    /// Test 3: filter_root_pulls_full_closure — filter matches a root;
    /// a TRANSITIVE dep of that root changing version DOES change the pairs/hash.
    /// (Interpretation A: matched root pulls its whole closure)
    #[test]
    fn filter_root_pulls_full_closure_yarn1() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        // Source depends on left-pad; left-pad depends on repeat-string (transitive)
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0"}}"#,
        );
        // lockfile with left-pad@1.0.0 → repeat-string@3.0.0
        let lockfile_v300 = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-XI5MPzVNApjAyhQzZWn7Q4oJ4kBzP4Qzy6wKzH8w0v7lidh+NROm4tW7x1YgnPZXoqBYwygJyI072QtdgQXl3g==
  dependencies:
    repeat-string "^3.0.0"

repeat-string@^3.0.0:
  version "3.0.0"
  resolved "https://registry.yarnpkg.com/repeat-string/-/repeat-string-3.0.0.tgz#abc123def456"
  integrity sha512-repeat0
"#;
        // lockfile with left-pad@1.0.0 → repeat-string@3.0.1
        let lockfile_v301 = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-XI5MPzVNApjAyhQzZWn7Q4oJ4kBzP4Qzy6wKzH8w0v7lidh+NROm4tW7x1YgnPZXoqBYwygJyI072QtdgQXl3g==
  dependencies:
    repeat-string "^3.0.0"

repeat-string@^3.0.0:
  version "3.0.1"
  resolved "https://registry.yarnpkg.com/repeat-string/-/repeat-string-3.0.1.tgz#abc123def789"
  integrity sha512-repeat1
"#;

        fs::write(dir.path().join("yarn.lock"), lockfile_v300).unwrap();
        let lockfile_state = load_lockfile_state(dir.path());
        let pairs_v300 = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");

        // Transitive dep change affects pairs (closure semantics)
        fs::write(dir.path().join("yarn.lock"), lockfile_v301).unwrap();
        let lockfile_state_v301 = load_lockfile_state(dir.path());
        let pairs_v301 = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state_v301,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");

        assert_ne!(
            pairs_v300, pairs_v301,
            "transitive dep version change should affect pairs (closure semantics)"
        );
        // Both should contain left-pad and repeat-string (closure pulled)
        assert!(
            pairs_v300.iter().any(|(n, _)| n == "repeat-string"),
            "pairs should include transitive dep repeat-string"
        );
    }

    /// Test 3 Berry variant: transitive closure pulled for matched root.
    #[test]
    fn filter_root_pulls_full_closure_yarn_berry() {
        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0"}}"#,
        );
        let lockfile_v300 = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
  checksum: 10/c84e2417581bbb8eaf2b9e3d7a122e572ab1af37
  languageName: node
  linkType: hard
  dependencies:
    repeat-string: "npm:^3.0.0"

"repeat-string@npm:^3.0.0":
  version: 3.0.0
  resolution: "repeat-string@npm:3.0.0"
  checksum: 10/abc123def456
  languageName: node
  linkType: hard

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    left-pad: "npm:^1.0.0"
  languageName: node
  linkType: soft
"#;
        let lockfile_v301 = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
  checksum: 10/c84e2417581bbb8eaf2b9e3d7a122e572ab1af37
  languageName: node
  linkType: hard
  dependencies:
    repeat-string: "npm:^3.0.0"

"repeat-string@npm:^3.0.0":
  version: 3.0.1
  resolution: "repeat-string@npm:3.0.1"
  checksum: 10/abc123def789
  languageName: node
  linkType: hard

"app@workspace:.":
  version: 0.0.0-use.local
  resolution: "app@workspace:."
  dependencies:
    left-pad: "npm:^1.0.0"
  languageName: node
  linkType: soft
"#;

        fs::write(dir.path().join("yarn.lock"), lockfile_v300).unwrap();
        let lockfile_state = load_lockfile_state(dir.path());
        let pairs_v300 = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");

        fs::write(dir.path().join("yarn.lock"), lockfile_v301).unwrap();
        let lockfile_state_v301 = load_lockfile_state(dir.path());
        let pairs_v301 = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state_v301,
            &["left-pad".to_string()],
        )
        .expect("gather filtered should succeed");

        assert_ne!(
            pairs_v300, pairs_v301,
            "transitive dep version change should affect pairs (Berry)"
        );
        assert!(
            pairs_v300.iter().any(|(n, _)| n == "repeat-string"),
            "pairs should include transitive dep repeat-string (Berry)"
        );
    }

    /// Test 4: upstream_prefix_inherits_dep_specs — `^glob` selects a dep declared by
    /// a DIRECT upstream workspace package (NOT by the source package) and it
    /// contributes to the pairs. Also covers `^^` from a transitive upstream.
    #[test]
    fn upstream_prefix_inherits_dep_specs_direct() {
        let source_dir = TempDir::new().unwrap();
        write_package_json(
            source_dir.path(),
            r#"{"name":"@repo/app","dependencies":{"@repo/lib":"workspace:*","left-pad":"^1.0.0"}}"#,
        );
        let source = PackageNode::new(
            PackageName::from("@repo/app"),
            source_dir.path().to_path_buf(),
        );

        let upstream_dir = TempDir::new().unwrap();
        write_package_json(
            upstream_dir.path(),
            r#"{"name":"@repo/lib","dependencies":{"chalk":"^5.0.0"}}"#,
        );
        let upstream = PackageNode::new(
            PackageName::from("@repo/lib"),
            upstream_dir.path().to_path_buf(),
        );

        let graph = PackageGraph::build(vec![upstream.clone(), source.clone()])
            .expect("graph")
            .with_root_package(PackageName::from("//root"));

        // Lockfile containing source's left-pad AND upstream's chalk
        let lockfile_content = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-leftpad1

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk5
"#;
        fs::write(source_dir.path().join("yarn.lock"), lockfile_content).unwrap();

        let lockfile_state = load_lockfile_state(source_dir.path());

        // ^chalk selects chalk from upstream's package.json
        let pairs = gather_pkg_dep_pairs_filtered(
            &source,
            &graph,
            source_dir.path(),
            &lockfile_state,
            &["^chalk".to_string()],
        )
        .expect("gather filtered should succeed");

        // Should include chalk from upstream's dependencies
        assert!(
            pairs.iter().any(|(n, identity)| n == "chalk"
                && identity == "5.0.0 resolved=https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0 integrity=sha512-chalk5"),
            "^chalk should select upstream's chalk dependency"
        );
        // Should NOT include source's own left-pad
        assert!(
            !pairs.iter().any(|(n, _)| n == "left-pad"),
            "^chalk should not include source's own left-pad"
        );
    }

    /// Test 4 (transitive upstream variant): `^^` selects from transitive upstream.
    /// Uses Yarn Berry lockfile to exercise Berry parser.
    #[test]
    fn upstream_prefix_inherits_dep_specs_transitive_yarn_berry() {
        // Build chain: source → upstream → upstream2
        let source_dir = TempDir::new().unwrap();
        write_package_json(
            source_dir.path(),
            r#"{"name":"@repo/app","dependencies":{"@repo/lib":"workspace:*"}}"#,
        );
        let source = PackageNode::new(
            PackageName::from("@repo/app"),
            source_dir.path().to_path_buf(),
        );

        let upstream_dir = TempDir::new().unwrap();
        write_package_json(
            upstream_dir.path(),
            r#"{"name":"@repo/lib","dependencies":{"@repo/core":"workspace:*","chalk":"^5.0.0"}}"#,
        );
        let upstream = PackageNode::new(
            PackageName::from("@repo/lib"),
            upstream_dir.path().to_path_buf(),
        );

        let upstream2_dir = TempDir::new().unwrap();
        write_package_json(
            upstream2_dir.path(),
            r#"{"name":"@repo/core","dependencies":{"glob":"^10.0.0"}}"#,
        );
        let upstream2 = PackageNode::new(
            PackageName::from("@repo/core"),
            upstream2_dir.path().to_path_buf(),
        );

        let graph = PackageGraph::build(vec![upstream2.clone(), upstream.clone(), source.clone()])
            .expect("graph")
            .with_root_package(PackageName::from("//root"));

        // Yarn Berry lockfile
        let lockfile_content = r#"__metadata:
  version: 8
  cacheKey: 10

"chalk@npm:^5.0.0":
  version: 5.0.0
  resolution: "chalk@npm:5.0.0"
  checksum: 10/chalk5
  languageName: node
  linkType: hard

"glob@npm:^10.0.0":
  version: 10.0.0
  resolution: "glob@npm:10.0.0"
  checksum: 10/glob10
  languageName: node
  linkType: hard
"#;
        fs::write(source_dir.path().join("yarn.lock"), lockfile_content).unwrap();

        let lockfile_state = load_lockfile_state(source_dir.path());

        // ^^glob selects glob from transitive upstream (upstream2/@repo/core)
        let pairs = gather_pkg_dep_pairs_filtered(
            &source,
            &graph,
            source_dir.path(),
            &lockfile_state,
            &["^^glob".to_string()],
        )
        .expect("gather filtered should succeed");

        assert!(
            pairs.iter().any(|(n, identity)| n == "glob"
                && identity == "10.0.0 resolution=glob@npm:10.0.0 checksum=10/glob10"),
            "^^glob should select transitive upstream's glob dependency (Berry)"
        );
    }

    /// Test 5: worker_override_replaces_dependency_set — apply a TaskModification
    /// with dependencies: Some(...) to a TaskDefinition, then resolve pairs;
    /// assert a dep dropped by the worker's narrowed set no longer contributes.
    #[test]
    fn worker_override_replaces_dependency_set() {
        use luchta_worker::TaskModification;

        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0","chalk":"^5.0.0"}}"#,
        );
        let lockfile_content = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-leftpad1

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk5
"#;
        fs::write(dir.path().join("yarn.lock"), lockfile_content).unwrap();
        let lockfile_state = load_lockfile_state(dir.path());

        // Worker narrows to just left-pad
        let mut definition = TaskDefinition::default();
        let modification = TaskModification {
            command: None,
            depends_on: None,
            weight: None,
            dependencies: Some(vec!["left-pad".to_string()]),
            inputs: None,
            tool_version: None,
        };
        modification.apply_to(&mut definition);

        let pairs = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &definition.dependencies,
        )
        .expect("gather filtered should succeed");

        // Should include left-pad
        assert!(
            pairs.iter().any(|(n, _)| n == "left-pad"),
            "worker-narrowed filter should include left-pad"
        );
        // Should NOT include chalk (dropped by worker)
        assert!(
            !pairs.iter().any(|(n, _)| n == "chalk"),
            "worker-narrowed filter should NOT include chalk (dropped)"
        );
    }

    /// Test 6: worker_override_none_keeps_static — TaskModification with
    /// dependencies: None leaves the static filter untouched.
    #[test]
    fn worker_override_none_keeps_static() {
        use luchta_worker::TaskModification;

        let dir = TempDir::new().unwrap();
        let package = make_package(dir.path());
        write_package_json(
            dir.path(),
            r#"{"name":"app","dependencies":{"left-pad":"^1.0.0","chalk":"^5.0.0"}}"#,
        );
        let lockfile_content = r#"# THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.
# yarn lockfile v1

left-pad@^1.0.0:
  version "1.0.0"
  resolved "https://registry.yarnpkg.com/left-pad/-/left-pad-1.0.0.tgz#c84e2417581bbb8eaf2b9e3d7a122e572ab1af37"
  integrity sha512-leftpad1

chalk@^5.0.0:
  version "5.0.0"
  resolved "https://registry.yarnpkg.com/chalk/-/chalk-5.0.0.tgz#ae417bf7adye0"
  integrity sha512-chalk5
"#;
        fs::write(dir.path().join("yarn.lock"), lockfile_content).unwrap();
        let lockfile_state = load_lockfile_state(dir.path());

        // Start with static filter selecting only left-pad
        let mut definition = TaskDefinition {
            dependencies: vec!["left-pad".to_string()],
            ..TaskDefinition::default()
        };

        // Apply modification with None for dependencies
        let modification = TaskModification {
            command: None,
            depends_on: None,
            weight: None,
            dependencies: None,
            inputs: None,
            tool_version: None,
        };
        modification.apply_to(&mut definition);

        // Static filter should remain ["left-pad"]
        assert_eq!(
            definition.dependencies,
            vec!["left-pad"],
            "dependencies should remain unchanged when modification is None"
        );

        let pairs = gather_pkg_dep_pairs_filtered(
            &package,
            &lone_graph(&package),
            dir.path(),
            &lockfile_state,
            &definition.dependencies,
        )
        .expect("gather filtered should succeed");

        // Only left-pad should contribute
        assert!(
            pairs.iter().any(|(n, _)| n == "left-pad"),
            "should include left-pad"
        );
        assert!(
            !pairs.iter().any(|(n, _)| n == "chalk"),
            "should NOT include chalk (static filter remains)"
        );
    }
}
