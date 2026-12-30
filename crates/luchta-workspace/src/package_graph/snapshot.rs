//! Answers about single declarations, and whether the graph can still be
//! trusted to give them after files changed.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};

use luchta_lockfiles::Lockfile;

use super::{PackageGraph, PackageNode};
use crate::{
    dependency_spec::{normalize_path, WorkspaceTargets},
    manifest_dependencies::{declared_aliases, DeclaredAlias, PackageJsonDependencies},
    manifest_identity::RecordedManifest,
    resolutions::{CurrentLockfile, Redirects},
    ManifestSource, WorkspaceError,
};

/// What each manifest said when the graph was built, from the same reads the
/// graph was built from.
#[derive(Debug, Default)]
pub(super) struct ManifestSnapshot {
    /// The read of the root manifest that `resolutions` came from. `None`
    /// for a graph built without a workspace root.
    root: Option<RecordedManifest>,
    /// Each graph node, by normalized package directory.
    packages: HashMap<PathBuf, PackageSnapshot>,
}

#[derive(Debug)]
struct PackageSnapshot {
    manifest: RecordedManifest,
    /// The `npm:` declarations that the lockfile decided.
    aliases: Vec<DeclaredAlias>,
}

/// Everything graph construction reads from manifests. The snapshot describes
/// the very text each part of the graph came from. A root with a `name` is
/// read twice, once for its `resolutions` and once as a package, so the two
/// records of it are kept apart.
pub(super) struct ManifestReads {
    pub(super) root_text: Option<String>,
    /// Each package's dependency maps, in the order the packages came in.
    pub(super) dependencies: Vec<PackageJsonDependencies>,
    root: Option<RecordedManifest>,
    /// In the same order as `dependencies`.
    recorded: Vec<RecordedManifest>,
}

impl ManifestReads {
    /// Fails when a package's manifest can't be read or its dependency maps
    /// are malformed. A bad root manifest isn't an error here; discovery
    /// reports it.
    pub(super) fn read<'a>(
        root: Option<&Path>,
        packages: impl Iterator<Item = &'a PackageNode>,
        source: &dyn ManifestSource,
    ) -> Result<Self, WorkspaceError> {
        let root = root.map(|root| source.read_to_string(&root.join("package.json")));
        let (dependencies, recorded) = packages
            .map(|package| PackageJsonDependencies::read(package, source))
            .collect::<Result<Vec<_>, WorkspaceError>>()?
            .into_iter()
            .unzip();
        Ok(Self {
            dependencies,
            root: root.as_ref().map(RecordedManifest::from_read),
            recorded,
            root_text: root.and_then(Result::ok),
        })
    }

    /// The snapshot of these manifests, with what `lockfile` decided about
    /// their declarations. `packages` are the ones that were read, in order.
    ///
    /// Discovery read the manifests before this did, and the graph's packages
    /// are what it found then. A root whose `name` or `workspaces` changed in
    /// between, or a package whose `name` did, is recorded as inconsistent
    /// instead of failing the build. Other fields are only read here, so the
    /// graph is right about them.
    pub(super) fn into_snapshot<'a>(
        self,
        packages: impl Iterator<Item = &'a PackageNode>,
        targets: &WorkspaceTargets,
        redirects: &Redirects,
        lockfile: Option<&dyn Lockfile>,
    ) -> ManifestSnapshot {
        // With a root, finding no lockfile there is an answer too. Without
        // one, only a lockfile the caller supplied decided anything.
        let lockfile_consulted = targets.root().is_some() || lockfile.is_some();
        let packages: Vec<_> = packages.collect();
        // The same root read is attached to every package.
        let discovered = packages
            .iter()
            .find_map(|package| package.discovered_from());
        let root = self.root.map(|root| match discovered {
            Some(discovered) => root.expect_discovered(discovered),
            None => root,
        });
        let packages = packages
            .into_iter()
            .zip(self.dependencies.iter().zip(self.recorded))
            .map(|(package, (dependencies, manifest))| {
                let manifest = match package.discovered_from() {
                    Some(_) => manifest.expect_name(package.name.as_str()),
                    None => manifest,
                };
                let aliases = lockfile_consulted
                    .then(|| declared_aliases(package, dependencies, targets, redirects, lockfile));
                let snapshot = PackageSnapshot {
                    manifest,
                    aliases: aliases.unwrap_or_default(),
                };
                (normalize_path(&package.path), snapshot)
            })
            .collect();
        ManifestSnapshot { root, packages }
    }

    /// Whether any package declares an `npm:` dependency, whose workspace
    /// links only the lockfile can confirm.
    pub(super) fn has_npm_protocol(&self) -> bool {
        self.dependencies
            .iter()
            .any(PackageJsonDependencies::has_npm_protocol)
    }
}

impl PackageGraph {
    /// Returns the directory of the workspace package that `name@range`,
    /// declared by the package at `package_path`, binds to, or `None` for
    /// anything else. Works for every dependency map, including optional and
    /// peer dependencies, which have no graph edge.
    ///
    /// This reads the declaration alone, by the rules graph edges use for
    /// aliases, `workspace:` and `portal:` paths, and names. Root
    /// `resolutions` come first ([`PackageGraph::resolution_override_at`]),
    /// and the lockfile may show that a matching name was installed from the
    /// registry; the caller checks both.
    ///
    /// Only the name counts for `file:` and `link:`: `"lib": "link:../x"`
    /// binds to a workspace called `lib` whatever is at that path, and a path
    /// to a workspace declared under another name binds to nothing.
    /// A package that declares itself gets its own directory
    /// back.
    ///
    /// The result is a [`PackageNode::path`], or the workspace root when a
    /// path specifier names a root without a `name`, which has no node.
    // qual:api
    pub fn declared_workspace(
        &self,
        package_path: &Path,
        name: &str,
        range: &str,
    ) -> Option<&Path> {
        let target = self.targets.dependency_target(package_path, name, range)?;
        self.node(&target)
            .ok()
            .map(|package| package.path.as_path())
            .or_else(|| self.targets.root().filter(|_| target.is_root()))
    }

    /// Checks that the package at `package_path` still resolves dependencies
    /// as it did when the graph was built, given `manifest`, its current
    /// `package.json` text, and `lockfile`, `None` only when the project has
    /// none (see [`CurrentLockfile`]).
    ///
    /// In the manifest, `name`, `workspaces`, the four dependency maps,
    /// `packageManager` and `resolutions` (with its order) must be the same;
    /// any other field may change. The lockfile must give the same answer for
    /// each `npm:` declaration it decided for the graph: whether it installs
    /// the workspace it names, or a registry package of that name. Those are
    /// the declarations in `dependencies` and `devDependencies`, self-links
    /// included, that no root `resolutions` entry replaces. The graph never
    /// asked about optional and peer dependencies, nor about anything when it
    /// was built without a workspace root or a supplied lockfile.
    ///
    /// Other packages' changes pass, so check every package whose
    /// declarations or edges are used. That isn't enough on its own:
    /// [`PackageGraph::check_root_manifest`] and
    /// [`PackageGraph::check_lockfile`] cover what applies to all of them.
    ///
    /// Fails with [`WorkspaceError::ChangedSinceGraph`] on a difference, or
    /// for a directory that is neither a graph node nor the workspace root.
    /// Also fails when the package's `name` had already changed between
    /// discovery and graph construction. Discovery goes by no other field of a
    /// package, so an earlier edit to one is simply part of the graph.
    // qual:api
    pub fn check_manifest(
        &self,
        package_path: &Path,
        manifest: &str,
        lockfile: Option<CurrentLockfile<'_>>,
    ) -> Result<(), WorkspaceError> {
        let (recorded, aliases) = self.recorded_at(package_path).ok_or_else(|| {
            WorkspaceError::ChangedSinceGraph(format!(
                "{} was not a workspace package",
                package_path.display()
            ))
        })?;
        unchanged(
            package_path,
            recorded,
            &RecordedManifest::from_text(manifest),
        )?;
        aliases_unchanged(package_path, aliases, lockfile)
    }

    /// The records of the package at `path`. A root without a `name` isn't a
    /// graph node, so the lockfile decided nothing about its declarations.
    fn recorded_at(&self, path: &Path) -> Option<(&RecordedManifest, &[DeclaredAlias])> {
        self.snapshot
            .packages
            .get(&normalize_path(path))
            .map(|package| (&package.manifest, package.aliases.as_slice()))
            .or_else(|| {
                let root = self.snapshot.root.as_ref()?;
                self.redirects
                    .root_is(path)
                    .then_some((root, [].as_slice()))
            })
    }

    /// Checks the workspace root's manifest, read from `source`, as
    /// [`PackageGraph::check_manifest`] checks a package's. Every lookup
    /// depends on it, whichever packages are involved: its `resolutions` apply
    /// to all of them and its `workspaces` decide which there are. A new
    /// directory that `workspaces` already matches goes unnoticed, since no
    /// manifest the graph read has changed.
    ///
    /// Also fails when `name` or `workspaces` had already changed between
    /// discovery and graph construction, unless discovery found no packages.
    /// Always passes for a graph built without a workspace root.
    // qual:api
    pub fn check_root_manifest(&self, source: &dyn ManifestSource) -> Result<(), WorkspaceError> {
        let (Some(root), Some(recorded)) = (self.targets.root(), &self.snapshot.root) else {
            return Ok(());
        };
        let current = source.read_to_string(&root.join("package.json"));
        unchanged(root, recorded, &RecordedManifest::from_read(&current))
    }

    /// Checks that `lockfile`, `None` only when the project has none (see
    /// [`CurrentLockfile`]), still supports what the graph took from the
    /// lockfile about root `resolutions`: which Yarn's rules apply, and which
    /// `npm:` replacements install a workspace. These affect every package. What the lockfile
    /// decided about one package's own declarations is up to
    /// [`PackageGraph::check_manifest`].
    ///
    /// Other lockfile changes pass. That includes ones that would move the
    /// graph edges found by walking the lockfile, for a workspace that
    /// `resolutions` puts below an external package: such a workspace isn't
    /// part of its dependents' identity.
    ///
    /// Fails with [`WorkspaceError::ChangedSinceGraph`] on a difference.
    /// Always passes for a graph built without a workspace root.
    // qual:api
    pub fn check_lockfile(
        &self,
        lockfile: Option<CurrentLockfile<'_>>,
    ) -> Result<(), WorkspaceError> {
        self.redirects
            .changed_lockfile_fact(lockfile)
            .map_or(Ok(()), |fact| {
                Err(WorkspaceError::ChangedSinceGraph(format!(
                    "yarn.lock gives a different answer for {fact}"
                )))
            })
    }
}

/// Turns a difference between two records of the manifest in `package_path`
/// into an error.
fn unchanged(
    package_path: &Path,
    recorded: &RecordedManifest,
    current: &RecordedManifest,
) -> Result<(), WorkspaceError> {
    recorded.difference(current).map_or(Ok(()), |difference| {
        Err(WorkspaceError::ChangedSinceGraph(format!(
            "{}: {difference}",
            package_path.join("package.json").display()
        )))
    })
}

/// Fails when `lockfile` decides one of `aliases`, declared by the package in
/// `package_path`, differently.
fn aliases_unchanged(
    package_path: &Path,
    aliases: &[DeclaredAlias],
    lockfile: Option<CurrentLockfile<'_>>,
) -> Result<(), WorkspaceError> {
    let lockfile = lockfile.map(|lockfile| lockfile.parsed);
    aliases
        .iter()
        .find(|alias| alias.differs_with(lockfile))
        .map_or(Ok(()), |alias| {
            Err(WorkspaceError::ChangedSinceGraph(format!(
                "yarn.lock gives a different answer for whether `{}@{}` in {} installs a workspace",
                alias.name,
                alias.range,
                package_path.join("package.json").display()
            )))
        })
}

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod tests;
