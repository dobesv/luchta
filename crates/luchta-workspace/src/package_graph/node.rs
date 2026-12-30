//! The packages a graph is built from.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use luchta_types::PackageName;

use crate::manifest_identity::RecordedManifest;

/// Workspace package represented as graph node.
///
/// Two nodes are equal when their name, path and scripts are, whether or not
/// discovery made them.
#[derive(Debug, Clone)]
pub struct PackageNode {
    /// Package name from package.json.
    pub name: PackageName,
    /// Filesystem path to package root.
    pub path: PathBuf,
    /// Script names declared in the package's `package.json` `scripts` map.
    ///
    /// Empty when the package has no `scripts` field or no `package.json`.
    pub scripts: HashSet<String>,
    /// What discovery went by in the root manifest when it found this
    /// package. `None` for a node made by hand.
    discovered_from: Option<Arc<RecordedManifest>>,
}

impl PartialEq for PackageNode {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            name,
            path,
            scripts,
            discovered_from: _,
        } = self;
        *name == other.name && *path == other.path && *scripts == other.scripts
    }
}

impl Eq for PackageNode {}

impl PackageNode {
    /// Creates package node from name and path with no declared scripts.
    pub fn new(name: PackageName, path: impl Into<PathBuf>) -> Self {
        Self {
            name,
            path: path.into(),
            scripts: HashSet::new(),
            discovered_from: None,
        }
    }

    /// Sets the package's declared script names.
    pub fn with_scripts(mut self, scripts: HashSet<String>) -> Self {
        self.scripts = scripts;
        self
    }

    /// Records the root manifest read that discovery found this package by.
    pub(crate) fn with_discovered_from(mut self, root: Arc<RecordedManifest>) -> Self {
        self.discovered_from = Some(root);
        self
    }

    /// The root manifest read that discovery found this package by.
    pub(crate) fn discovered_from(&self) -> Option<&RecordedManifest> {
        self.discovered_from.as_deref()
    }

    /// Returns true when the package declares a script with the given name.
    pub fn has_script(&self, name: &str) -> bool {
        self.scripts.contains(name)
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, sync::Arc};

    use super::PackageNode;
    use crate::manifest_identity::RecordedManifest;

    #[test]
    fn equality_ignores_where_a_node_came_from() {
        let made = PackageNode::new("app".into(), "/ws/app");
        let root = RecordedManifest::for_discovery(r#"{"workspaces":["app"]}"#);
        let discovered = made.clone().with_discovered_from(Arc::new(root));
        assert_eq!(made, discovered);

        assert_ne!(made, PackageNode::new("lib".into(), "/ws/app"));
        assert_ne!(made, PackageNode::new("app".into(), Path::new("/ws/lib")));
        let scripts = ["build".to_owned()].into();
        assert_ne!(made, made.clone().with_scripts(scripts));
    }
}
