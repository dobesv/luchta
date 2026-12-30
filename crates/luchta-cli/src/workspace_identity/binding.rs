//! Which package one dependency declaration installs.

use std::path::{Path, PathBuf};

use luchta_lockfiles::{Lockfile, LockfileFormat};
use luchta_workspace::{normalize_path, PackageGraph, ResolutionOverride};
use miette::{IntoDiagnostic, Result};

use super::{closures::Closures, Lookup, Pairs};
use crate::{cache_ctx::installed_from_registry, graph_check::CheckedManifests};

/// One entry of a dependency map.
#[derive(Debug, Clone, Copy)]
pub(super) struct Declaration<'a> {
    /// The directory of the package that declares it.
    pub(super) package_path: &'a Path,
    pub(super) name: &'a str,
    pub(super) range: &'a str,
}

/// What a declaration installs. `replacement` is the root `resolutions` value
/// that replaced the declared range, as written there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Binding {
    /// The workspace package in this directory, normalized.
    Workspace(PathBuf),
    /// The workspace package at `target`, installed as a portal. Yarn resolves
    /// the dependencies of a portal separately from the workspace's own.
    Portal {
        target: PathBuf,
        replacement: Option<String>,
    },
    External {
        replacement: Option<String>,
    },
}

impl Binding {
    /// Root `resolutions` decide first, then the lockfile, which may show that
    /// a workspace's name was installed from the registry, and then the
    /// declaration itself. Peers follow the same order, so a registry entry
    /// for the same name and range makes one external even if every consumer
    /// provides the workspace.
    ///
    /// `file:` and `link:` go by name, as in the package graph: `lib:
    /// "file:./lib.tgz"` binds to a workspace called `lib`, and changes to
    /// the tarball don't count.
    // qual:allow(iosp) — the order of the match arms is the precedence.
    pub(super) fn resolve(
        manifests: &CheckedManifests<'_>,
        declaration: Declaration<'_>,
    ) -> Result<Self> {
        let graph = manifests.package_graph();
        let Declaration {
            package_path,
            name,
            range,
        } = declaration;
        Ok(
            match graph.resolution_override_at(package_path, name, range) {
                Some(ResolutionOverride::Workspace(target)) => {
                    Self::Workspace(normalize_path(&graph.node(&target).into_diagnostic()?.path))
                }
                Some(ResolutionOverride::WorkspacePortal {
                    target,
                    replacement,
                }) => Self::Portal {
                    target: normalize_path(&graph.node(&target).into_diagnostic()?.path),
                    replacement: Some(replacement),
                },
                Some(ResolutionOverride::Replacement(replacement)) => {
                    Self::replaced(graph, name, replacement)
                }
                None if declaration.is_from_registry(manifests) => {
                    Self::External { replacement: None }
                }
                None => Self::declared(graph, declaration),
            },
        )
    }

    /// The binding of a dependency replaced with something that isn't a graph
    /// node. It can still be a workspace: a root without a `name` has no node,
    /// and `workspace:.` or `portal:.` leads to it.
    fn replaced(graph: &PackageGraph, name: &str, replacement: String) -> Self {
        let can_name_the_root = ["workspace:", "portal:"]
            .iter()
            .any(|protocol| replacement.starts_with(protocol));
        let target = graph
            .workspace_root()
            .filter(|_| can_name_the_root)
            .and_then(|root| graph.declared_workspace(root, name, &replacement));
        Self::new(target, &replacement, Some(replacement.clone()))
    }

    fn declared(graph: &PackageGraph, declaration: Declaration<'_>) -> Self {
        let Declaration {
            package_path,
            name,
            range,
        } = declaration;
        Self::new(
            graph.declared_workspace(package_path, name, range),
            range,
            None,
        )
    }

    fn new(target: Option<&Path>, range: &str, replacement: Option<String>) -> Self {
        match target.map(normalize_path) {
            Some(target) if range.starts_with("portal:") => Self::Portal {
                target,
                replacement,
            },
            Some(target) => Self::Workspace(target),
            None => Self::External { replacement },
        }
    }

    /// The root `resolutions` value that was applied, as written there. A
    /// workspace has none: where the dependency leads says it all.
    pub(super) fn replacement(&self) -> Option<&str> {
        match self {
            Self::Workspace(_) => None,
            Self::Portal { replacement, .. } | Self::External { replacement } => {
                replacement.as_deref()
            }
        }
    }

    pub(super) fn into_workspace(self) -> Option<PathBuf> {
        match self {
            Self::Workspace(target) | Self::Portal { target, .. } => Some(target),
            Self::External { .. } => None,
        }
    }
}

impl Declaration<'_> {
    /// Whether `target` is a package other than the declaring one, which can
    /// depend on itself.
    pub(super) fn is_to_another_package(&self, target: &Path) -> bool {
        normalize_path(self.package_path) != target
    }

    /// The pairs of what the lockfile installs for this declaration, including
    /// everything below it. Empty when it has no entry or there's no lockfile.
    pub(super) fn installed_pairs(
        &self,
        manifests: &CheckedManifests<'_>,
        closures: &Closures,
        binding: &Binding,
    ) -> Result<Pairs> {
        let Some(lockfile) = manifests.lockfile() else {
            return Ok(Pairs::new());
        };
        let graph = manifests.package_graph();
        for range in self.lookup_ranges(graph, lockfile, binding) {
            let lookup = Lookup {
                package_path: self.package_path,
                name: self.name,
                range: &range,
                replacement: None,
            };
            let pairs = closures.installed_pairs(manifests, lookup)?;
            if !pairs.is_empty() {
                return Ok(pairs);
            }
        }
        Ok(Pairs::new())
    }

    /// The ranges to look up in the lockfile, until one has an entry. A
    /// relative path in `resolutions` is only looked up as the root's: written
    /// as it is, it could find the entry of another package.
    fn lookup_ranges(
        &self,
        graph: &PackageGraph,
        lockfile: &dyn Lockfile,
        binding: &Binding,
    ) -> Vec<String> {
        let declared = || recorded_range(graph, lockfile, self.package_path, self.range);
        let replaced = |replacement: &str| match graph.workspace_root() {
            Some(root) => recorded_range(graph, lockfile, root, replacement),
            None => replacement.to_owned(),
        };
        match binding {
            Binding::Workspace(_) => Vec::new(),
            // The declared range would find what was installed before the
            // portal, which has nothing to do with it.
            Binding::Portal {
                replacement: Some(replacement),
                ..
            } => vec![replaced(replacement)],
            // The lockfile can be from before the replacement was added. Cache
            // keys use the declared range then, for a selected dependency.
            Binding::External {
                replacement: Some(replacement),
            } => vec![replaced(replacement), declared()],
            Binding::Portal {
                replacement: None, ..
            }
            | Binding::External { replacement: None } => vec![declared()],
        }
    }

    fn is_from_registry(&self, manifests: &CheckedManifests<'_>) -> bool {
        manifests.lockfile().is_some_and(|lockfile| {
            let graph = manifests.package_graph();
            let range = recorded_range(graph, lockfile, self.package_path, self.range);
            installed_from_registry(lockfile, self.package_path, self.name, &range)
        })
    }
}

/// How `lockfile` spells a range written in the manifest of `package_path`.
///
/// Berry binds relative paths to the declaring package. Looking up the range
/// as written would then find the entry of the root, or of the only other
/// package with the same path, when this one's is missing. Yarn 1 records
/// ranges as they are.
fn recorded_range(
    graph: &PackageGraph,
    lockfile: &dyn Lockfile,
    package_path: &Path,
    range: &str,
) -> String {
    (lockfile.format() == LockfileFormat::YarnBerry)
        .then(|| graph.locator_bound_range(package_path, range))
        .flatten()
        .unwrap_or_else(|| range.to_owned())
}
