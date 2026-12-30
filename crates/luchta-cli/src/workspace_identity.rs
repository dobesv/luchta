//! What a cache key has to say about the workspace packages a task depends on.
//!
//! A dependency's task outputs don't show everything a consumer sees of it:
//! `exports` decides which files resolve, and its own dependencies decide
//! which versions load at run time. [`WorkspaceIdentities`] turns those into
//! `(name, value)` pairs to hash next to the ones for external packages:
//!
//! - `workspace-root:<declaring package>:<declared name>` gives the package a
//!   selected dependency binds to, so swapping two names changes the key.
//! - `workspace:<package>` gives a digest of that package, once for every
//!   package reached. A digest covers the package's own manifest and external
//!   dependencies, and only names the workspaces it depends on. Those have
//!   pairs of their own, which is why cycles need no special treatment and a
//!   digest is the same whichever dependency led to the package.
//!
//! Packages are written as `/`-separated paths from the workspace root, `.`
//! for the root itself, so a root without a `name` works and machines sharing
//! a cache agree. npm names can't contain a colon, so these names are never
//! mistaken for an external package's.
//!
//! A workspace that root `resolutions` put below an *external* package is left
//! out; see `collect_dep_pairs_for_package`.

mod binding;
mod digest;
mod memo;

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::Arc,
};

use luchta_workspace::{normalize_path, PackageGraph};
use miette::Result;

use crate::{cache_ctx::SelectedDependencyRoot, graph_check::CheckedManifests};
use binding::{Binding, Declaration};
use digest::PackageIdentity;
use memo::Memo;

/// `(name, value)` pairs to hash, sorted.
type Pairs = BTreeSet<(String, String)>;

/// Computes workspace pairs, remembering each package's digest.
///
/// Tasks running in parallel can share one. Use it for a single
/// [`PackageGraph`] only: a digest depends on how the graph binds
/// declarations, and that isn't compared. The two sides of `--since` and
/// successive watch iterations each need their own.
#[derive(Debug)]
pub(crate) struct WorkspaceIdentities {
    /// Manifest fields that count besides the built-in ones. They are fixed
    /// here because remembered digests depend on them.
    extra_fields: Vec<String>,
    memo: Memo,
}

impl WorkspaceIdentities {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "called from cache_ctx in #1401's PR 4")
    )]
    pub(crate) fn new(extra_fields: Vec<String>) -> Self {
        Self {
            extra_fields,
            memo: Memo::default(),
        }
    }

    /// The pairs for the workspaces that `roots` bind to and everything those
    /// depend on. Roots bound to external packages add nothing.
    ///
    /// Take the roots from manifests read through the same `manifests`, which
    /// checks them: the packages declaring them aren't read again here.
    ///
    /// A root bound through a portal also adds ordinary external pairs for
    /// the dependencies Yarn installed under the portal, which can differ
    /// from the ones its target has as a workspace.
    ///
    /// Fails when a package's manifest can't be read or no longer matches the
    /// graph. Every package's manifest is read on every call, whether or not
    /// its digest is remembered.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "called from cache_ctx in #1401's PR 4")
    )]
    pub(crate) fn pairs(
        &self,
        manifests: &CheckedManifests<'_>,
        roots: &BTreeSet<SelectedDependencyRoot>,
    ) -> Result<Pairs> {
        let mut pairs = Pairs::new();
        let mut pending = Vec::new();
        for root in roots {
            pending.extend(add_root(manifests, root, &mut pairs)?);
        }
        let mut visited = BTreeSet::new();
        while let Some(package) = pending.pop() {
            if !visited.insert(package.clone()) {
                continue;
            }
            let path = path_in_workspace(manifests.package_graph(), &package)?;
            // The cause goes in the message itself: callers print errors with
            // `{error}`, which leaves out what is wrapped.
            let identity = self.identity(manifests, &package).map_err(|error| {
                miette::miette!("can't tell what workspace package `{path}` provides: {error:#}")
            })?;
            pairs.insert((format!("workspace:{path}"), identity.digest.clone()));
            pending.extend(identity.dependencies.iter().cloned());
        }
        Ok(pairs)
    }

    fn identity(
        &self,
        manifests: &CheckedManifests<'_>,
        package: &Path,
    ) -> Result<Arc<PackageIdentity>> {
        // Reading comes first even for a remembered digest: it also checks the
        // manifest against the graph.
        let manifest = manifests.read(package)?;
        let lockfile = manifests.shared_lockfile();
        self.memo.get_or_compute(package, &manifest, lockfile, || {
            digest::package_identity(manifests, package, &manifest, &self.extra_fields)
        })
    }
}

/// Adds the pairs of `root` itself and returns the workspace it binds to.
fn add_root(
    manifests: &CheckedManifests<'_>,
    root: &SelectedDependencyRoot,
    pairs: &mut Pairs,
) -> Result<Option<PathBuf>> {
    let declaration = Declaration {
        package_path: &root.origin_package_path,
        name: &root.name,
        range: &root.version,
    };
    let binding = Binding::resolve(manifests, declaration)?;
    pairs.extend(portal_pairs(manifests, declaration, &binding)?);
    let target = binding
        .into_workspace()
        .filter(|target| declaration.is_to_another_package(target));
    let root_pair = target
        .as_deref()
        .map(|target| root_pair(manifests.package_graph(), declaration, target));
    pairs.extend(root_pair.transpose()?);
    Ok(target)
}

/// What Yarn installed for `declaration` if it is a portal, else nothing.
fn portal_pairs(
    manifests: &CheckedManifests<'_>,
    declaration: Declaration<'_>,
    binding: &Binding,
) -> Result<Pairs> {
    match binding {
        Binding::Portal { .. } => declaration.installed_pairs(manifests, binding),
        Binding::Workspace(_) | Binding::External { .. } => Ok(Pairs::new()),
    }
}

fn root_pair(
    graph: &PackageGraph,
    declaration: Declaration<'_>,
    target: &Path,
) -> Result<(String, String)> {
    let origin = path_in_workspace(graph, declaration.package_path)?;
    Ok((
        format!("workspace-root:{origin}:{}", declaration.name),
        path_in_workspace(graph, target)?,
    ))
}

/// An absolute path would make the key differ between checkouts, so a package
/// that has no path from the workspace root is an error.
fn path_in_workspace(graph: &PackageGraph, package: &Path) -> Result<String> {
    graph.path_in_workspace(package).ok_or_else(|| {
        miette::miette!(
            "workspace package {} is not inside the workspace root",
            normalize_path(package).display()
        )
    })
}

#[cfg(test)]
mod tests;
