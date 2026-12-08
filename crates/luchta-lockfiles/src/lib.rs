//! Lockfile abstractions for Luchta.
//!
//! This crate defines a small trait surface for resolving external packages from
//! workspace dependency declarations. Concrete parsers can implement this trait
//! for different lockfile formats.

mod yarn1;
mod yarn_berry;

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};

use thiserror::Error;

pub use yarn1::Yarn1Lockfile;
pub use yarn_berry::YarnBerryLockfile;

/// Resolved package entry in a lockfile.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Package {
    /// Opaque lockfile key used to look up dependency metadata later.
    pub key: String,
    /// Concrete version selected by lockfile.
    pub version: String,
    /// Version plus resolution and integrity metadata used for dependency change detection.
    ///
    /// Format: `"{version}"` followed by space-separated `"resolution=..."` (Berry) or
    /// `"resolved=..."` (Yarn 1), then `"checksum=..."` / `"integrity=..."` if present.
    /// Designed to be hashable; used for cache keys and --since/watch dependency-closure
    /// comparisons. Changes that affect only patch integrity (`checksum`/`integrity`) or
    /// Berry `resolution` patch hash invalidate affected packages without version bumps.
    pub lock_identity: String,
}

impl Package {
    /// Creates a resolved package record with version-only lock identity.
    pub fn new(key: impl Into<String>, version: impl Into<String>) -> Self {
        let version = version.into();
        Self {
            key: key.into(),
            lock_identity: version.clone(),
            version,
        }
    }
}

/// Which Yarn wrote a lockfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockfileFormat {
    /// Yarn 1 (Classic): `# yarn lockfile v1`.
    Yarn1,
    /// Yarn 2+ (Berry): opens with a `__metadata` block.
    YarnBerry,
}

/// What the caller's `resolutions` make of one dependency edge met while
/// walking a lockfile closure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EdgeOverride {
    /// The edge installs a local workspace, which has nothing to hash.
    Workspace,
    /// The edge installs this replacement range instead of the declared one.
    Replacement(String),
}

/// Common lockfile operations needed by workspace graph construction.
pub trait Lockfile: Send + Sync + std::fmt::Debug {
    /// Which Yarn wrote this lockfile.
    fn format(&self) -> LockfileFormat;

    /// Resolves dependency declaration from a workspace package into lockfile entry.
    fn resolve_package(
        &self,
        workspace_path: &str,
        name: &str,
        version: &str,
    ) -> Result<Option<Package>, LockfileError>;

    /// Returns all direct dependencies for package identified by lockfile key.
    fn all_dependencies(&self, key: &str) -> Result<BTreeMap<String, String>, LockfileError>;

    /// Returns the workspace path, relative to the project root, when the
    /// package identified by lockfile key is a local workspace rather than a
    /// fetched package.
    ///
    /// Formats that don't record workspaces (Yarn 1) keep the default `None`.
    /// Backends whose lockfiles record local workspaces must implement this so
    /// transitive lockfile walks stop at workspace boundaries.
    fn workspace_path(&self, _key: &str) -> Result<Option<String>, LockfileError> {
        Ok(None)
    }

    /// Returns the locator the package identified by lockfile key resolved
    /// to, such as `ext@npm:1.0.0` for the key `alias@npm:ext@^1`. Unlike the
    /// key, it names the installed package rather than the declaring alias.
    ///
    /// Formats that don't record locators (Yarn 1) keep the default `None`.
    fn resolution(&self, _key: &str) -> Result<Option<String>, LockfileError> {
        Ok(None)
    }

    /// Returns whether the lockfile records `name@range` as installed from
    /// outside the project, such as `hf: npm:has-flag@^4` resolving to the
    /// registry `has-flag@npm:4.0.0` while a local workspace `has-flag` is
    /// only at 1.0.0.
    ///
    /// `false` when the entry is missing. The default reads locators; formats
    /// without them must override it.
    fn resolves_outside_workspaces(&self, workspace_path: &str, name: &str, range: &str) -> bool {
        let Ok(Some(package)) = self.resolve_package(workspace_path, name, range) else {
            return false;
        };
        matches!(
            (
                self.resolution(&package.key),
                self.workspace_path(&package.key)
            ),
            (Ok(Some(_)), Ok(None))
        )
    }

    /// Returns full transitive dependency closure for package identified by lockfile key.
    ///
    /// Result contains external dependency `(name, lock_identity)` pairs reachable from
    /// `key` through its dependency closure. In cyclic graphs this may conservatively
    /// include the seed package if a cycle points back to it.
    fn transitive_dependencies(
        &self,
        key: &str,
    ) -> Result<BTreeSet<(String, String)>, LockfileError> {
        let mut pending = VecDeque::new();
        for (name, range) in self.all_dependencies(key)? {
            pending.push_back((String::new(), name, range));
        }
        self.walk_dependencies(pending, &|_, _, _| None)
    }

    /// Like [`Lockfile::transitive_dependencies`] for package `name`
    /// resolved to `package`, asking `edge_override(parent, name, range)`
    /// about every edge first. `parent` is the installed parent's locator
    /// (`ext@npm:2.0.0`, or `ext@2.0.0` for formats without locators).
    ///
    /// The lockfile records a dependency by its declared range while Yarn
    /// keys the installed entry by the `resolutions` replacement, so
    /// without the override a replaced child, such as `leaf` under
    /// `"ext/leaf": "3.0.0"`, would be missed under Berry. A workspace edge
    /// is skipped.
    fn transitive_dependencies_with(
        &self,
        name: &str,
        package: &Package,
        edge_override: &dyn Fn(&str, &str, &str) -> Option<EdgeOverride>,
    ) -> Result<BTreeSet<(String, String)>, LockfileError> {
        let parent = self.locator(name, package)?;
        let mut pending = VecDeque::new();
        for (name, range) in self.all_dependencies(&package.key)? {
            pending.push_back((parent.clone(), name, range));
        }
        self.walk_dependencies(pending, edge_override)
    }

    /// Breadth-first walk over `(parent locator, name, range)` edges.
    #[doc(hidden)]
    fn walk_dependencies(
        &self,
        mut pending: VecDeque<(String, String, String)>,
        edge_override: &dyn Fn(&str, &str, &str) -> Option<EdgeOverride>,
    ) -> Result<BTreeSet<(String, String)>, LockfileError> {
        let mut dependencies = BTreeSet::new();
        let mut visited = HashSet::new();

        while let Some((parent, dependency_name, dependency_range)) = pending.pop_front() {
            let replacement = match edge_override(&parent, &dependency_name, &dependency_range) {
                Some(EdgeOverride::Workspace) => continue,
                Some(EdgeOverride::Replacement(replacement)) => Some(replacement),
                None => None,
            };
            let resolved = self.resolve_replaced(
                "",
                &dependency_name,
                &dependency_range,
                replacement.as_deref(),
            )?;
            let Some(package) = resolved else {
                continue;
            };

            dependencies.insert((dependency_name.clone(), package.lock_identity.clone()));

            if visited.insert(package.key.clone()) {
                let locator = self.locator(&dependency_name, &package)?;
                for (name, range) in self.all_dependencies(&package.key)? {
                    pending.push_back((locator.clone(), name, range));
                }
            }
        }

        Ok(dependencies)
    }

    /// Resolves `name@declared` that root `resolutions` replaced with
    /// `replacement`. Berry keys the installed entry by the replacement, and
    /// Yarn 1.22.22 installs the replacement's entry even next to a separate
    /// one for the declared range, so the replacement is tried first; the
    /// declared range is the fallback for a lockfile written before the
    /// resolution.
    fn resolve_replaced(
        &self,
        workspace_path: &str,
        name: &str,
        declared: &str,
        replacement: Option<&str>,
    ) -> Result<Option<Package>, LockfileError> {
        for range in replacement.into_iter().chain([declared]) {
            if let Some(package) = self.resolve_package(workspace_path, name, range)? {
                return Ok(Some(package));
            }
        }
        Ok(None)
    }

    /// The installed locator of `package`, which Yarn matches parent-scoped
    /// `resolutions` against. Formats without locators get `name@version`.
    #[doc(hidden)]
    fn locator(&self, name: &str, package: &Package) -> Result<String, LockfileError> {
        Ok(self
            .resolution(&package.key)?
            .unwrap_or_else(|| format!("{name}@{}", package.version)))
    }
}

/// Parses supported Yarn lockfile content and returns matching backend.
///
/// Detects Yarn Berry via mandatory `__metadata` block. Falls back to Yarn v1.
pub fn parse_lockfile(content: &str) -> Result<Box<dyn Lockfile>, LockfileError> {
    if content.contains("__metadata:") {
        YarnBerryLockfile::parse(content).map(|lockfile| Box::new(lockfile) as Box<dyn Lockfile>)
    } else {
        Yarn1Lockfile::parse(content).map(|lockfile| Box::new(lockfile) as Box<dyn Lockfile>)
    }
}

/// Errors produced by lockfile loading or lookup.
#[derive(Debug, Error)]
pub enum LockfileError {
    /// Lockfile contents could not be parsed.
    #[error("failed to parse lockfile: {0}")]
    Parse(String),

    /// Requested package key was malformed for backend.
    #[error("invalid package reference: {0}")]
    InvalidPackageReference(String),
}
