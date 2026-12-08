//! How root `resolutions` override what a workspace's declared dependency
//! installs, for cache hashing.

use std::path::Path;

use luchta_types::PackageName;

use super::PackageGraph;
use crate::resolutions::{Override, Parent};

/// What a root `resolutions` entry does to a dependency a workspace declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionOverride {
    /// The dependency installs this workspace instead.
    Workspace(PackageName),
    /// The dependency installs this replacement specifier (`2.0.0`,
    /// `npm:other@1`) instead of the declared one.
    Replacement(String),
}

impl PackageGraph {
    /// Returns how root `resolutions` override dependency `name@range` that
    /// workspace `dependent` declares, or `None` when no entry applies or
    /// `dependent` isn't in the graph. Always `None` for graphs built
    /// without a workspace root.
    pub fn resolution_override(
        &self,
        dependent: &PackageName,
        name: &str,
        range: &str,
    ) -> Option<ResolutionOverride> {
        let package = self.node(dependent).ok()?;
        self.override_for(package.name.as_str(), &package.path, name, range)
    }

    /// Like [`PackageGraph::resolution_override`] for the workspace whose
    /// directory is `path`. Also covers a root manifest without a `name`,
    /// which isn't a graph node but still declares dependencies that root
    /// `resolutions` apply to.
    pub fn resolution_override_at(
        &self,
        path: &Path,
        name: &str,
        range: &str,
    ) -> Option<ResolutionOverride> {
        if let Some(package) = self.package_at(path) {
            return self.override_for(package.name.as_str(), &package.path, name, range);
        }
        if self.redirects.root_is(path) {
            // Parent-scoped entries name the root by its ident, such as
            // `root-workspace-0b6124/left-pad` for one without a `name`.
            return self.override_for(self.redirects.root_ident(), path, name, range);
        }
        None
    }

    /// Like [`PackageGraph::resolution_override`] for a dependency of an
    /// installed package rather than a workspace, identified by the locator
    /// it resolved to (`ext@npm:2.0.0`). Parent-scoped entries such as
    /// `"ext/leaf": "3.0.0"` apply here, as do unscoped ones.
    pub fn dependency_override(
        &self,
        parent_locator: &str,
        name: &str,
        range: &str,
    ) -> Option<ResolutionOverride> {
        let parent = Parent::from_locator(parent_locator);
        Some(match self.redirects.target_for(parent, name, range)? {
            Override::Workspace(target) => ResolutionOverride::Workspace(target.clone()),
            Override::External(replacement) => {
                ResolutionOverride::Replacement(replacement.to_string())
            }
        })
    }

    fn override_for(
        &self,
        workspace_name: &str,
        path: &Path,
        name: &str,
        range: &str,
    ) -> Option<ResolutionOverride> {
        match self
            .redirects
            .target_for_workspace(workspace_name, path, name, range)?
        {
            Override::Workspace(target) => Some(ResolutionOverride::Workspace(target.clone())),
            Override::External(replacement) => {
                Some(ResolutionOverride::Replacement(replacement.to_string()))
            }
        }
    }
}
