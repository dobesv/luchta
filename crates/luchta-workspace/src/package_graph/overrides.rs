//! How root `resolutions` override what a workspace's declared dependency
//! installs, for cache hashing.

use std::path::Path;

use luchta_types::PackageName;
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use super::PackageGraph;
use crate::{
    dependency_spec::normalize_path,
    resolutions::{workspace_relative_path, Override, Parent},
};

/// What Node's `querystring.stringify`, which Berry encodes locators with,
/// escapes in a value.
const QUERY_VALUE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

/// What a root `resolutions` entry does to a dependency a workspace declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolutionOverride {
    /// The dependency installs this workspace instead.
    Workspace(PackageName),
    /// The directory is registered as `target`, but Yarn installs the portal
    /// through `replacement` under its own locator. Its dependency closure
    /// still needs hashing: alias-scoped child resolutions can differ.
    WorkspacePortal {
        target: PackageName,
        replacement: String,
    },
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
        // Parent-scoped entries name an unnamed root by its ident too, such as
        // `root-workspace-0b6124/left-pad`.
        self.override_for(self.ident_at(path)?, path, name, range)
    }

    /// The ident Yarn gives the workspace in the directory `path`.
    fn ident_at(&self, path: &Path) -> Option<&str> {
        self.package_at(path)
            .map(|package| package.name.as_str())
            .or_else(|| {
                self.redirects
                    .root_is(path)
                    .then(|| self.redirects.root_ident())
            })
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
        self.redirects
            .target_for(parent, name, range)
            .map(ResolutionOverride::from)
    }

    /// The workspace root the graph was built with, normalized, or `None`
    /// when it was built without one.
    pub fn workspace_root(&self) -> Option<&Path> {
        self.targets.root()
    }

    /// Returns `path` relative to the workspace root with `/` separators, and
    /// `.` for the root itself. `None` for a path outside the root, or when
    /// the graph was built without one.
    pub fn path_in_workspace(&self, path: &Path) -> Option<String> {
        let root = self.workspace_root()?;
        normalize_path(path)
            .starts_with(root)
            .then(|| workspace_relative_path(root, path))
    }

    /// Returns the range Berry's lockfile records for a path dependency
    /// (`file:`, `portal:`, `link:`, `patch:`, or a plain path starting with
    /// `./`, `../`, or `/`, which Berry records as `file:`) that the workspace
    /// at `path` declares as `range`, or that root `resolutions` contain when
    /// `path` is the root:
    /// `portal:../lib::locator=app%40workspace%3Apackages%2Fapp`, or
    /// `file:./v::locator=app%40workspace%3Apackages%2Fapp` for a plain path.
    /// Two packages can declare the same path and get different entries, which
    /// only the bound range tells apart.
    ///
    /// `None` when Berry records `range` as it is, and for directories that
    /// aren't workspaces. It leaves other specifiers and ranges that already
    /// have a locator alone, as well as a `patch:` whose patch files don't
    /// depend on the declaring package: absolute, `~/` for the project root,
    /// built in, or absent. Absolute plain paths (`/v.tgz`) and `file:`,
    /// `portal:`, and `link:` ranges are still bound.
    pub fn locator_bound_range(&self, path: &Path, range: &str) -> Option<String> {
        if range.contains("::") {
            return None;
        }
        let protocol = declaring_package_protocol(range)?;
        let ident = self.ident_at(path)?;
        let locator = format!("{ident}@workspace:{}", self.path_in_workspace(path)?);
        let locator = utf8_percent_encode(&locator, QUERY_VALUE);
        Some(format!("{protocol}{range}::locator={locator}"))
    }

    fn override_for(
        &self,
        workspace_name: &str,
        path: &Path,
        name: &str,
        range: &str,
    ) -> Option<ResolutionOverride> {
        self.redirects
            .target_for_workspace(workspace_name, path, name, range)
            .map(ResolutionOverride::from)
    }
}

impl From<Override<'_>> for ResolutionOverride {
    fn from(found: Override<'_>) -> Self {
        match found {
            Override::Workspace(target) => Self::Workspace(target.clone()),
            Override::WorkspacePortal(target, replacement) => Self::WorkspacePortal {
                target: target.clone(),
                replacement: replacement.to_owned(),
            },
            Override::External(replacement) => Self::Replacement(replacement.to_owned()),
        }
    }
}

/// What Berry puts in front of `range` when it binds it to the package that
/// declares it: `file:` for a plain path, nothing when it has a protocol.
/// `None` when the declaring package doesn't affect what is installed.
fn declaring_package_protocol(range: &str) -> Option<&'static str> {
    let starts_with_any = |prefixes: &[&str]| prefixes.iter().any(|it| range.starts_with(it));
    if starts_with_any(&["./", "../", "/"]) {
        return Some("file:");
    }
    let bound = match range.strip_prefix("patch:") {
        Some(patch) => has_relative_patch_file(patch),
        None => starts_with_any(&["file:", "portal:", "link:"]),
    };
    bound.then_some("")
}

/// Reads the patch files of `<source>#<file>[&<file>...]` as Berry's
/// `patchUtils` does. Each can have flags in front: `optional!./fix.patch`.
/// Nothing after the `#` means no patch files.
fn has_relative_patch_file(patch: &str) -> bool {
    let files = patch.split_once('#').map_or("", |(_, files)| files);
    if files.is_empty() {
        return false;
    }
    let files = percent_decode_str(files).decode_utf8_lossy();
    files.split('&').any(|file| {
        let path = file.rsplit('!').next().unwrap_or(file);
        !(path.starts_with("~/") || path.starts_with('/') || path.starts_with("builtin<"))
    })
}
