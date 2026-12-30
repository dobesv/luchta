//! Workspace dependencies read from member manifests.

use std::collections::{BTreeMap, HashMap};

use luchta_lockfiles::Lockfile;
use luchta_types::PackageName;
use serde::Deserialize;

use crate::{
    dependency_spec::WorkspaceTargets,
    manifest_identity::RecordedManifest,
    resolutions::{Override, Redirects},
    ManifestSource, PackageNode, WorkspaceError,
};

/// The dependency maps of a workspace manifest that produce graph edges.
/// `optionalDependencies` and `peerDependencies` never add one.
#[derive(Debug, Deserialize)]
pub(crate) struct PackageJsonDependencies {
    #[serde(default)]
    dependencies: HashMap<String, String>,
    #[serde(default, rename = "devDependencies")]
    dev_dependencies: HashMap<String, String>,
    /// Only consulted to drop keys the other maps repeat: Yarn marks such a
    /// dependency optional (`dependenciesMeta.<name>.optional`) either way.
    #[serde(default, rename = "optionalDependencies")]
    optional_dependencies: HashMap<String, serde::de::IgnoredAny>,
}

impl PackageJsonDependencies {
    /// Reads the dependency maps of `package`'s manifest from `source`, and
    /// records what the same text says for later comparison.
    pub(crate) fn read(
        package: &PackageNode,
        source: &dyn ManifestSource,
    ) -> Result<(Self, RecordedManifest), WorkspaceError> {
        let package_json_path = package.path.join("package.json");
        let contents = source.read_to_string(&package_json_path).map_err(|error| {
            WorkspaceError::Graph(format!(
                "failed to read {}: {error}",
                package_json_path.display()
            ))
        })?;
        let dependencies = serde_json::from_str(&contents).map_err(|error| {
            WorkspaceError::Graph(format!(
                "failed to parse {}: {error}",
                package_json_path.display()
            ))
        })?;
        Ok((dependencies, RecordedManifest::from_text(&contents)))
    }

    /// Effective non-optional declarations: a key `optionalDependencies` also
    /// lists is optional to Yarn, whichever other map declares it. A key in
    /// both `dependencies` and `devDependencies` takes the latter's range
    /// ([`effective_dependencies`]).
    fn entries(&self) -> impl Iterator<Item = (&String, &String)> {
        effective_dependencies(&self.dependencies, &self.dev_dependencies)
            .filter(|(key, _)| !self.optional_dependencies.contains_key(*key))
    }

    /// Returns whether any declaration uses the `npm:` protocol, whose
    /// workspace links only the lockfile can confirm.
    pub(crate) fn has_npm_protocol(&self) -> bool {
        self.entries().any(|(_, spec)| spec.starts_with("npm:"))
    }

    /// Returns the effective ranges declared in `dependencies` and
    /// `devDependencies`, by name.
    pub(crate) fn declared_ranges(&self) -> HashMap<String, String> {
        self.entries()
            .map(|(key, spec)| (key.clone(), spec.clone()))
            .collect()
    }
}

/// Merges a manifest's `dependencies` and `devDependencies` the way Berry's
/// `WorkspaceResolver` does: a key in both takes the `devDependencies` range.
pub fn effective_dependencies<'a>(
    dependencies: &'a HashMap<String, String>,
    dev_dependencies: &'a HashMap<String, String>,
) -> impl Iterator<Item = (&'a String, &'a String)> {
    dependencies
        .iter()
        .filter(|(key, _)| !dev_dependencies.contains_key(*key))
        .chain(dev_dependencies)
}

/// Returns the workspaces `package` depends on, keyed by the dependency name
/// it declares: by key, through an aliasing specifier, or through a root
/// `resolutions` redirect of the key.
///
/// Workspaces match by name alone, but Yarn links one only when its version
/// satisfies the range: next to a local `has-flag@1.0.0`, `npm:has-flag@^4`
/// installs the registry package. When `lockfile` records an `npm:`
/// declaration as installed from outside the project, it adds no edge.
pub(crate) fn workspace_dependency_bindings(
    package: &PackageNode,
    manifest: &PackageJsonDependencies,
    targets: &WorkspaceTargets,
    redirects: &Redirects,
    lockfile: Option<&dyn Lockfile>,
) -> BTreeMap<String, PackageName> {
    manifest
        .entries()
        .filter_map(|(key, spec)| {
            // A matching `resolutions` entry replaces the declared dependency
            // outright: an outside replacement means no edge, not the
            // declared one.
            let target = match redirects.target_for_workspace(
                package.name.as_str(),
                &package.path,
                key,
                spec,
            ) {
                Some(Override::Workspace(target) | Override::WorkspacePortal(target, _)) => {
                    Some(target.clone())
                }
                Some(Override::External(_)) => None,
                None => targets
                    .dependency_target(&package.path, key, spec)
                    .filter(|_| !installed_externally(lockfile, key, spec)),
            };
            target.map(|target| (key.clone(), target))
        })
        // A package linking itself, by redirect or by an alias such as
        // `"self": "workspace:packages/app"` in `packages/app`, is not a
        // graph edge.
        .filter(|(_, target)| *target != package.name)
        .collect()
}

/// Whether `lockfile` records `key@spec`, an `npm:` declaration or root
/// `resolutions` replacement, as installed from outside the project. `false`
/// for any other `spec`, without asking.
pub(crate) fn installed_externally(lockfile: Option<&dyn Lockfile>, key: &str, spec: &str) -> bool {
    spec.starts_with("npm:")
        && lockfile.is_some_and(|lockfile| lockfile.resolves_outside_workspaces("", key, spec))
}

/// An `npm:` declaration that names a workspace, and what the lockfile said
/// about it: the workspace, or a registry package of the same name.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DeclaredAlias {
    pub(crate) name: String,
    pub(crate) range: String,
    external: bool,
}

impl DeclaredAlias {
    /// Whether `lockfile` gives a different answer.
    pub(crate) fn differs_with(&self, lockfile: Option<&dyn Lockfile>) -> bool {
        self.external != installed_externally(lockfile, &self.name, &self.range)
    }
}

/// Returns the declarations for which [`workspace_dependency_bindings`] let
/// `lockfile` decide, sorted. One that a root `resolutions` entry replaces
/// isn't among them. One that names `package` itself is, though it never
/// makes an edge: whether it's a self-link still depends on the lockfile.
pub(crate) fn declared_aliases(
    package: &PackageNode,
    manifest: &PackageJsonDependencies,
    targets: &WorkspaceTargets,
    redirects: &Redirects,
    lockfile: Option<&dyn Lockfile>,
) -> Vec<DeclaredAlias> {
    let mut aliases: Vec<_> = manifest
        .entries()
        .filter(|(key, spec)| {
            spec.starts_with("npm:")
                && redirects
                    .target_for_workspace(package.name.as_str(), &package.path, key, spec)
                    .is_none()
                && targets
                    .dependency_target(&package.path, key, spec)
                    .is_some()
        })
        .map(|(key, spec)| DeclaredAlias {
            name: key.clone(),
            range: spec.clone(),
            external: installed_externally(lockfile, key, spec),
        })
        .collect();
    aliases.sort();
    aliases
}
