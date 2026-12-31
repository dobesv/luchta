//! Remembers what the lockfile installs below external packages.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use luchta_lockfiles::{EdgeOverride, Lockfile, Package};
use luchta_workspace::{PackageGraph, ResolutionOverride};
use miette::{IntoDiagnostic, Result};

use super::Pairs;
use crate::graph_check::CheckedManifests;

/// Closures of external packages in one lockfile, by the name a package is
/// installed under and its lockfile key.
///
/// Most of a workspace's packages share their external dependencies, and
/// walking the lockfile for each declaration again is what makes collecting
/// pairs slow. Like [`super::WorkspaceIdentities`], this goes with one package
/// graph, whose `resolutions` apply below external packages too.
#[derive(Debug, Default)]
pub(crate) struct Closures(Mutex<Remembered>);

#[derive(Debug, Default)]
struct Remembered {
    /// The lockfile that `closures` came from. Another one starts over.
    lockfile: Option<Arc<dyn Lockfile>>,
    closures: HashMap<(String, String), Arc<Pairs>>,
}

/// A dependency to look up in the lockfile.
#[derive(Clone, Copy)]
pub(crate) struct Lookup<'a> {
    /// The directory of the package that declares it.
    pub(crate) package_path: &'a Path,
    pub(crate) name: &'a str,
    pub(crate) range: &'a str,
    /// Looked up before `range`, if there is one.
    pub(crate) replacement: Option<&'a str>,
}

impl Closures {
    /// The pairs of what `lookup` finds in the lockfile and of everything
    /// below it. None when there's no entry or no lockfile.
    ///
    /// An edge that root `resolutions` send to a workspace ends the walk
    /// without a trace, so a workspace reached only that way is part of no
    /// cache key. That is deliberate: a filter that selects external packages
    /// only must not start depending on workspace manifests.
    pub(crate) fn installed_pairs(
        &self,
        manifests: &CheckedManifests<'_>,
        lookup: Lookup<'_>,
    ) -> Result<Pairs> {
        let Some(lockfile) = manifests.shared_lockfile() else {
            return Ok(Pairs::new());
        };
        let Lookup {
            package_path,
            name,
            range,
            replacement,
        } = lookup;
        let resolved = lockfile
            .resolve_replaced(&package_path.to_string_lossy(), name, range, replacement)
            .into_diagnostic()?;
        let Some(resolved) = resolved else {
            return Ok(Pairs::new());
        };
        let below = self.below(manifests.package_graph(), lockfile, name, &resolved)?;
        let mut pairs = Pairs::clone(&below);
        pairs.insert((name.to_owned(), resolved.lock_identity));
        Ok(pairs)
    }

    /// Walks without the lock, as [`super::memo::Memo`] does.
    fn below(
        &self,
        graph: &PackageGraph,
        lockfile: &Arc<dyn Lockfile>,
        name: &str,
        package: &Package,
    ) -> Result<Arc<Pairs>> {
        let key = (name.to_owned(), package.key.clone());
        if let Some(found) = self.get(lockfile, &key) {
            return Ok(found);
        }
        let below = Arc::new(walk(graph, lockfile.as_ref(), name, package)?);
        self.remember(lockfile, key, Arc::clone(&below));
        Ok(below)
    }

    fn get(&self, lockfile: &Arc<dyn Lockfile>, key: &(String, String)) -> Option<Arc<Pairs>> {
        let remembered = self.remembered();
        remembered
            .closures
            .get(key)
            .filter(|_| remembered.is_for(lockfile))
            .map(Arc::clone)
    }

    /// Forgets the closures of any other lockfile.
    fn remember(&self, lockfile: &Arc<dyn Lockfile>, key: (String, String), below: Arc<Pairs>) {
        let mut remembered = self.remembered();
        let replaced = (!remembered.is_for(lockfile)).then(|| {
            let empty = Remembered {
                lockfile: Some(Arc::clone(lockfile)),
                closures: HashMap::new(),
            };
            std::mem::replace(&mut *remembered, empty)
        });
        remembered.closures.insert(key, below);
        // Dropping the last handle to a lockfile frees all of it, which other
        // tasks shouldn't have to wait for.
        drop(remembered);
        drop(replaced);
    }

    fn remembered(&self) -> MutexGuard<'_, Remembered> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Remembered {
    fn is_for(&self, lockfile: &Arc<dyn Lockfile>) -> bool {
        self.lockfile
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, lockfile))
    }
}

/// The pairs of everything below `package`, installed as `name`. Root
/// `resolutions` apply there too, such as `"ext/leaf": "3.0.0"` replacing the
/// `leaf` range `ext` records.
fn walk(
    graph: &PackageGraph,
    lockfile: &dyn Lockfile,
    name: &str,
    package: &Package,
) -> Result<Pairs> {
    let edge_override = |parent: &str, name: &str, range: &str| {
        graph
            .dependency_override(parent, name, range)
            .map(|found| match found {
                ResolutionOverride::Workspace(_) => EdgeOverride::Workspace,
                ResolutionOverride::Replacement(replacement)
                | ResolutionOverride::WorkspacePortal { replacement, .. } => {
                    EdgeOverride::Replacement(replacement)
                }
            })
    };
    lockfile
        .transitive_dependencies_with(name, package, &edge_override)
        .into_diagnostic()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCKFILE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"x@npm:^1":
  version: 1.0.0
  resolution: "x@npm:1.0.0"
  dependencies:
    y: "npm:^1"

"y@npm:^1":
  version: 1.0.0
  resolution: "y@npm:1.0.0"
"#;

    fn parse() -> Arc<dyn Lockfile> {
        luchta_lockfiles::parse_lockfile(LOCKFILE).unwrap().into()
    }

    /// Tasks sharing external dependencies are the usual case, and walking the
    /// lockfile for each of them is slow. The same allocation comes back only
    /// if the walk was remembered.
    #[test]
    fn a_closure_is_walked_once_per_lockfile() {
        let graph = PackageGraph::build(Vec::new()).unwrap();
        let closures = Closures::default();
        let [first, second] = [parse(), parse()];
        let below = |lockfile: &Arc<dyn Lockfile>| {
            let package = lockfile.resolve_package("", "x", "^1").unwrap().unwrap();
            closures.below(&graph, lockfile, "x", &package).unwrap()
        };

        let walked = below(&first);
        assert_eq!(walked.first().unwrap().0, "y");
        assert!(Arc::ptr_eq(&walked, &below(&first)));
        assert!(!Arc::ptr_eq(&walked, &below(&second)));
    }
}
