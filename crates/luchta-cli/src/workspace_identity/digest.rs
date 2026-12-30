//! The digest of one workspace package.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use luchta_workspace::{
    canonical_manifest_bytes, manifest_declarations, DependencyKind, ManifestDeclaration,
};
use miette::{IntoDiagnostic, Result};
use serde::Serialize;

use super::{
    binding::{Binding, Declaration},
    closures::Closures,
    path_in_workspace, Pairs,
};
use crate::graph_check::CheckedManifests;

/// What a workspace package provides to the packages depending on it.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct PackageIdentity {
    /// Hex BLAKE3 of a [`DigestInput`].
    pub(super) digest: String,
    /// Directories of the workspace packages it depends on, whose digests
    /// aren't part of this one.
    pub(super) dependencies: BTreeSet<PathBuf>,
}

/// Hashed as JSON, which quotes every string, so no two inputs share an
/// encoding.
#[derive(Serialize)]
struct DigestInput {
    /// JSON text from [`canonical_manifest_bytes`], kept as a string.
    manifest: String,
    declarations: Vec<Record>,
}

/// One dependency declaration. The same name can be declared in several maps,
/// and each entry counts on its own.
#[derive(Serialize)]
struct Record {
    /// The manifest field that holds the declaration.
    kind: &'static str,
    name: String,
    /// The root `resolutions` value that replaced the declared range, for
    /// anything but a workspace. A lockfile without an entry for it doesn't
    /// show that it changed.
    replacement: Option<String>,
    installs: Installed,
}

/// Changing a variant or its order changes every key that includes a
/// workspace.
#[derive(Serialize)]
enum Installed {
    /// The path of a workspace package. The declared range is left out, so a
    /// release that bumps internal ranges changes nothing.
    Workspace(String),
    /// The same for a portal, with what the lockfile installed under it. No
    /// pairs means that it has no entry.
    Portal { target: String, installed: Pairs },
    /// What the lockfile installed.
    External(Pairs),
    /// The declared range of an external package the lockfile doesn't have.
    Unresolved(String),
    /// The declared range of an external peer, which the consumer provides.
    Peer(String),
}

/// Computes the identity of the package at `package_path`, whose checked
/// manifest is `manifest`.
///
/// Fails when any dependency map is malformed, including the optional and peer
/// ones that graph construction lets through.
// qual:allow(iosp) — one loop fills both halves of the identity.
pub(super) fn package_identity(
    manifests: &CheckedManifests<'_>,
    closures: &Closures,
    package_path: &Path,
    manifest: &str,
    extra_fields: &[String],
) -> Result<PackageIdentity> {
    let canonical = canonical_manifest_bytes(manifest, extra_fields).into_diagnostic()?;
    let mut dependencies = BTreeSet::new();
    let mut declarations = Vec::new();
    for declared in manifest_declarations(manifest).into_diagnostic()? {
        let declaration = Declaration {
            package_path,
            name: &declared.name,
            range: &declared.range,
        };
        let binding = Binding::resolve(manifests, declaration)?;
        // Depending on itself says nothing new about a package. A portal to
        // itself still does: its dependencies are resolved separately.
        if matches!(&binding, Binding::Workspace(target) if !declaration.is_to_another_package(target))
        {
            continue;
        }
        let installs = installed(manifests, closures, declaration, declared.kind, &binding)?;
        declarations.push(record(declared, &binding, installs));
        dependencies.extend(binding.into_workspace());
    }
    let input = DigestInput {
        manifest: String::from_utf8(canonical).into_diagnostic()?,
        declarations,
    };
    let encoded = serde_json::to_vec(&input).into_diagnostic()?;
    Ok(PackageIdentity {
        digest: blake3::hash(&encoded).to_hex().to_string(),
        dependencies,
    })
}

fn record(declared: ManifestDeclaration, binding: &Binding, installs: Installed) -> Record {
    Record {
        kind: declared.kind.field(),
        name: declared.name,
        replacement: binding.replacement().map(str::to_owned),
        installs,
    }
}

fn installed(
    manifests: &CheckedManifests<'_>,
    closures: &Closures,
    declaration: Declaration<'_>,
    kind: DependencyKind,
    binding: &Binding,
) -> Result<Installed> {
    let range = || declaration.range.to_owned();
    let graph = manifests.package_graph();
    Ok(match binding {
        Binding::Workspace(target) => Installed::Workspace(path_in_workspace(graph, target)?),
        Binding::Portal { target, .. } => Installed::Portal {
            target: path_in_workspace(graph, target)?,
            installed: declaration.installed_pairs(manifests, closures, binding)?,
        },
        Binding::External { .. } if kind == DependencyKind::Peer => Installed::Peer(range()),
        Binding::External { .. } => {
            let pairs = declaration.installed_pairs(manifests, closures, binding)?;
            if pairs.is_empty() {
                Installed::Unresolved(range())
            } else {
                Installed::External(pairs)
            }
        }
    })
}
