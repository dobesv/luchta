//! Reads manifests for a dependency collection, refusing any that no longer
//! match the package graph.

use std::{path::Path, sync::Arc};

use luchta_lockfiles::Lockfile;
use luchta_workspace::{CurrentLockfile, FileSystemManifests, ManifestSource, PackageGraph};
use miette::{IntoDiagnostic, Result};

use crate::lockfile_state::LockfileState;

/// The manifests one dependency collection reads.
///
/// The package graph is built once and can't resolve declarations edited
/// after that. A collection that mixed its answers with newer manifests could
/// produce a key for dependencies that never existed together, so everything
/// read here has to match what the graph was built from.
pub(crate) struct CheckedManifests<'a> {
    package_graph: &'a PackageGraph,
    lockfile: Option<CurrentLockfile<'a>>,
    shared_lockfile: Option<&'a Arc<dyn Lockfile>>,
    source: &'a dyn ManifestSource,
}

impl<'a> CheckedManifests<'a> {
    /// Fails when the root manifest or the lockfile no longer fits
    /// `package_graph`, since both apply to every package, and when
    /// `lockfile` couldn't be read.
    pub(crate) fn new(
        package_graph: &'a PackageGraph,
        lockfile: &'a LockfileState,
        source: &'a dyn ManifestSource,
    ) -> Result<Self> {
        let shared_lockfile = lockfile.shared();
        let lockfile = lockfile.current()?;
        if package_graph.is_empty() {
            return Err(miette::miette!(
                "package graph is empty, so it can't be checked against the current manifests"
            ));
        }
        package_graph
            .check_root_manifest(source)
            .into_diagnostic()?;
        package_graph.check_lockfile(lockfile).into_diagnostic()?;
        Ok(Self {
            package_graph,
            lockfile,
            shared_lockfile,
            source,
        })
    }

    pub(crate) fn package_graph(&self) -> &'a PackageGraph {
        self.package_graph
    }

    /// The lockfile this collection uses, `None` when the project has none.
    pub(crate) fn lockfile(&self) -> Option<&'a dyn Lockfile> {
        self.lockfile.map(|lockfile| lockfile.parsed)
    }

    /// [`CheckedManifests::lockfile`] as a handle to keep. Two handles for
    /// which [`Arc::ptr_eq`] holds are the same parsed lockfile. That isn't
    /// true of plain addresses, which a new lockfile can take over once the
    /// old one is dropped.
    pub(crate) fn shared_lockfile(&self) -> Option<&'a Arc<dyn Lockfile>> {
        self.shared_lockfile
    }

    /// The text of the manifest in `package_path`. The text that was checked
    /// is the text returned, so an edit in between can't slip through.
    pub(crate) fn read(&self, package_path: &Path) -> Result<String> {
        let manifest = self.read_unchecked(package_path)?;
        self.check(package_path, &manifest)?;
        Ok(manifest)
    }

    /// The first half of [`CheckedManifests::read`], for a caller that can
    /// tell whether the same text already passed [`CheckedManifests::check`]
    /// with this graph and [`CheckedManifests::shared_lockfile`]. Parsing every
    /// manifest again for every task is most of the cost in a large workspace.
    pub(crate) fn read_unchecked(&self, package_path: &Path) -> Result<String> {
        self.source
            .read_to_string(&package_path.join("package.json"))
            .into_diagnostic()
    }

    /// Fails when `manifest`, read from `package_path`, no longer matches the
    /// graph.
    pub(crate) fn check(&self, package_path: &Path, manifest: &str) -> Result<()> {
        self.package_graph
            .check_manifest(package_path, manifest, self.lockfile)
            .into_diagnostic()
    }
}

/// Whether any manifest or the lockfile in the working tree no longer fits
/// `package_graph`. A lockfile that doesn't parse isn't counted: a rebuild
/// can't fix it, and fixing the file is itself a change that causes one. An
/// empty graph isn't either: rebuilding a workspace without packages gives
/// the same graph again.
pub(crate) fn graph_is_stale(package_graph: &PackageGraph, lockfile: &LockfileState) -> bool {
    !package_graph.is_empty()
        && !matches!(lockfile, LockfileState::Failed(_))
        && check_every_manifest(package_graph, lockfile).is_err()
}

fn check_every_manifest(package_graph: &PackageGraph, lockfile: &LockfileState) -> Result<()> {
    let manifests = CheckedManifests::new(package_graph, lockfile, &FileSystemManifests)?;
    package_graph
        .as_graph()
        .node_weights()
        .try_for_each(|package| manifests.read(&package.path).map(drop))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Discovery finding nothing leaves a graph with no manifests in it, and
    /// a graph without a root passes every other check here.
    #[test]
    fn an_empty_graph_cannot_be_checked() {
        let graph = PackageGraph::build(Vec::new()).expect("build graph");
        let error = CheckedManifests::new(&graph, &LockfileState::Absent, &FileSystemManifests)
            .err()
            .expect("an empty graph should be refused");
        assert!(error.to_string().contains("package graph is empty"));
    }
}
