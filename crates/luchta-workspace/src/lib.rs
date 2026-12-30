//! Workspace discovery and package graph construction for Luchta.
//!
//! [`YarnWorkspace`] discovers workspace packages from the root `package.json`,
//! and [`PackageGraph`] builds the workspace dependency graph from manifest
//! declarations, `npm:`/`workspace:`/`portal:` aliases, and root `resolutions` redirects
//! (walking `yarn.lock` via `luchta-lockfiles` when needed).

mod dependency_spec;
pub mod discovery;
mod lockfile_redirects;
mod manifest_dependencies;
mod manifest_identity;
mod manifest_source;
pub mod package_graph;
mod resolutions;
mod yarn_classic;

use thiserror::Error;

pub use dependency_spec::{explicit_npm_alias_target, normalize_path, npm_alias_target};
pub use discovery::{find_package_name_at, WorkspaceDiscovery, YarnWorkspace};
pub use manifest_dependencies::effective_dependencies;
pub use manifest_identity::{
    canonical_manifest_bytes, manifest_declarations, DependencyKind, ManifestDeclaration,
};
pub use manifest_source::{FileSystemManifests, ManifestSource};
pub use package_graph::{PackageGraph, PackageNode, ResolutionOverride};
pub use resolutions::CurrentLockfile;

/// Errors produced by workspace discovery and package graph operations.
#[derive(Debug, Error)]
pub enum WorkspaceError {
    /// Workspace metadata could not be read or interpreted.
    #[error("workspace discovery failed: {0}")]
    Discovery(String),

    /// Package graph could not be built or queried.
    #[error("package graph error: {0}")]
    Graph(String),

    /// A `package.json` could not be parsed, or a dependency map in it is
    /// malformed.
    #[error("invalid package.json: {0}")]
    Manifest(String),

    /// A manifest or the lockfile doesn't say what the package graph was built
    /// from, so the graph can't be relied on to resolve dependencies. Usually
    /// it changed after the graph was built; it can also have changed between
    /// discovering the packages and building the graph.
    #[error("package graph is out of date: {0}")]
    ChangedSinceGraph(String),
}
