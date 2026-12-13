//! Root `resolutions` redirects that apply below third-party packages.
//!
//! A redirect such as `"ext/leaf": "workspace:packages/fork"` links a
//! workspace into a package that no workspace manifest names. Only the
//! resolved external graph shows where that happens, so
//! [`lockfile_redirect_edges`] walks it from each workspace's `yarn.lock`
//! entry.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use luchta_lockfiles::{parse_lockfile, Lockfile};
use luchta_types::PackageName;

use crate::{
    dependency_spec::WorkspaceTargets,
    resolutions::{ranges_match, workspace_relative_path, Override, Parent, Redirects},
    ManifestSource, PackageNode,
};

/// Returns `(dependent, workspace)` pairs for workspaces that root
/// `resolutions` substitute for a dependency of some third-party package a
/// workspace installs.
///
/// Each package comes with the ranges its manifest declares in
/// `dependencies` and `devDependencies`, by name. The lockfile lists
/// optional dependencies alongside regular ones, so the walk starts from the
/// declared names only, and only where the lockfile still records the
/// declared range: after a manifest edit, a stale entry describes what used
/// to be installed.
///
/// Without a workspace root, redirects or a lockfile there is nothing to
/// walk.
pub(crate) fn lockfile_redirect_edges<'a>(
    packages: impl IntoIterator<Item = (&'a PackageNode, &'a HashMap<String, String>)>,
    targets: &WorkspaceTargets,
    redirects: &Redirects,
    lockfile: Option<&dyn Lockfile>,
) -> Vec<(PackageName, PackageName)> {
    let (Some(root), true, Some(lockfile)) =
        (targets.root(), redirects.has_workspace_targets(), lockfile)
    else {
        return Vec::new();
    };

    packages
        .into_iter()
        .flat_map(|(package, declared)| {
            RedirectWalk::new(lockfile, redirects)
                .run(
                    &package.name,
                    &workspace_relative_path(root, &package.path),
                    declared,
                )
                .into_iter()
                .map(|target| (package.name.clone(), target))
        })
        .collect()
}

/// Parses `<root>/yarn.lock`, or returns `None` when it is absent or
/// unparsable. Graph edges from the lockfile are a refinement, so a bad
/// lockfile must not stop the build; cache keying reports it separately.
pub(crate) fn load_root_lockfile(
    root: &Path,
    source: &dyn ManifestSource,
) -> Option<Box<dyn Lockfile>> {
    let contents = source.read_to_string(&root.join("yarn.lock")).ok()?;
    parse_lockfile(&contents).ok()
}

/// Walk over one workspace's external dependency closure in the lockfile.
///
/// The walk starts at the workspace's lockfile entry and follows external
/// packages only: it stops at any dependency that is itself a workspace, since
/// that workspace's own edges cover what lies beyond it. Workspace portals
/// also record a target, but continue through their installed alias locator:
/// parent-scoped child resolutions can differ from the workspace's. Missing
/// entries end that branch quietly, so a stale or partial lockfile only loses edges.
///
/// Redirects are matched against each package's resolved locator, as Yarn
/// does: an aliased package (`alias: npm:ext@1.0.0`) is `ext@npm:1.0.0` to a
/// `ext@1.0.0/leaf` pattern.
struct RedirectWalk<'a> {
    lockfile: &'a dyn Lockfile,
    redirects: &'a Redirects,
    visited: HashSet<String>,
    /// `(name the package was reached by, lockfile key)` still to expand. The
    /// name stands in for the locator when the lockfile records none.
    pending: Vec<(String, String)>,
    targets: HashSet<PackageName>,
}

impl<'a> RedirectWalk<'a> {
    fn new(lockfile: &'a dyn Lockfile, redirects: &'a Redirects) -> Self {
        Self {
            lockfile,
            redirects,
            visited: HashSet::new(),
            pending: Vec::new(),
            targets: HashSet::new(),
        }
    }

    /// Returns the redirect targets reachable from the workspace, excluding
    /// the workspace itself.
    fn run(
        mut self,
        workspace_name: &PackageName,
        relative_path: &str,
        declared: &HashMap<String, String>,
    ) -> HashSet<PackageName> {
        let start = self.lockfile.resolve_package(
            "",
            workspace_name.as_str(),
            &format!("workspace:{relative_path}"),
        );
        if let Ok(Some(start)) = start {
            self.visited.insert(start.key.clone());
            self.expand(workspace_name.as_str(), &start.key, |name, range| {
                declared
                    .get(name)
                    .is_some_and(|declared| ranges_match(declared, range))
            });
        }
        while let Some((reached_as, key)) = self.pending.pop() {
            self.expand(&reached_as, &key, |_, _| true);
        }
        self.targets.remove(workspace_name);
        self.targets
    }

    /// Queues the external dependencies of the package at `key` for which
    /// `include` holds, recording any that redirect to a workspace.
    fn expand(&mut self, reached_as: &str, key: &str, include: impl Fn(&str, &str) -> bool) {
        let redirects = self.redirects;
        let locator = self.lockfile.resolution(key).ok().flatten();
        let parent = locator.as_deref().map_or(
            Parent {
                name: reached_as,
                reference: None,
            },
            Parent::from_locator,
        );
        for (name, range) in self.lockfile.all_dependencies(key).unwrap_or_default() {
            if !include(&name, &range) {
                continue;
            }
            // The lockfile still lists the declared range, but Yarn installed
            // the replacement: follow its entry, and drop the branch when
            // there isn't one rather than walk a package Yarn replaced.
            let installed = match redirects.target_for(parent, &name, &range) {
                Some(Override::Workspace(target)) => {
                    self.targets.insert(target.clone());
                    continue;
                }
                Some(Override::WorkspacePortal(target, replacement)) => {
                    // The directory supplies build outputs, but this alias
                    // locator can select additional workspace prerequisites.
                    self.targets.insert(target.clone());
                    replacement
                }
                Some(Override::External(replacement)) => replacement,
                None => range.as_str(),
            };
            if let Some(next) = external_package_key(self.lockfile, &name, installed) {
                self.enqueue(name, next);
            }
        }
    }

    fn enqueue(&mut self, name: String, key: String) {
        if self.visited.insert(key.clone()) {
            self.pending.push((name, key));
        }
    }
}

/// Resolves a dependency to its lockfile key unless it is a workspace.
fn external_package_key(lockfile: &dyn Lockfile, name: &str, range: &str) -> Option<String> {
    let package = lockfile.resolve_package("", name, range).ok()??;
    match lockfile.workspace_path(&package.key) {
        Ok(None) => Some(package.key),
        _ => None,
    }
}
