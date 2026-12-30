//! Remembers package identities within one run.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use luchta_lockfiles::Lockfile;
use miette::Result;

use super::digest::PackageIdentity;

/// The last identity computed for each package.
///
/// An entry holds the content it was computed from, so a rewritten manifest or
/// lockfile can't get an old answer. Only the latest is kept: files rarely
/// change during a run, and every entry keeps its lockfile alive.
#[derive(Debug, Default)]
pub(super) struct Memo(Mutex<HashMap<PathBuf, Entry>>);

#[derive(Debug)]
struct Entry {
    manifest: String,
    /// `None` when there was no lockfile, which is a state of its own.
    lockfile: Option<Arc<dyn Lockfile>>,
    identity: Arc<PackageIdentity>,
}

impl Memo {
    /// Returns the identity remembered for these inputs, or else remembers
    /// what `compute` returns, unless it fails.
    ///
    /// `compute` runs without the lock. Tasks that miss at the same time may
    /// each compute the same identity, which is cheaper than making every
    /// other lookup wait.
    pub(super) fn get_or_compute(
        &self,
        package: &Path,
        manifest: &str,
        lockfile: Option<&Arc<dyn Lockfile>>,
        compute: impl FnOnce() -> Result<PackageIdentity>,
    ) -> Result<Arc<PackageIdentity>> {
        if let Some(identity) = self.get(package, manifest, lockfile) {
            return Ok(identity);
        }
        let identity = Arc::new(compute()?);
        let entry = Entry {
            manifest: manifest.to_owned(),
            lockfile: lockfile.cloned(),
            identity: Arc::clone(&identity),
        };
        let replaced = self.entries().insert(package.to_owned(), entry);
        // Dropping the last handle to a lockfile frees all of it. The lock is
        // already released here.
        drop(replaced);
        Ok(identity)
    }

    fn get(
        &self,
        package: &Path,
        manifest: &str,
        lockfile: Option<&Arc<dyn Lockfile>>,
    ) -> Option<Arc<PackageIdentity>> {
        self.entries()
            .get(package)
            .filter(|entry| entry.manifest == manifest)
            .filter(|entry| same_lockfile(entry.lockfile.as_ref(), lockfile))
            .map(|entry| Arc::clone(&entry.identity))
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Entry>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn same_lockfile(left: Option<&Arc<dyn Lockfile>>, right: Option<&Arc<dyn Lockfile>>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => Arc::ptr_eq(left, right),
        (None, None) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, path::Path};

    use super::{Memo, PackageIdentity};

    fn identity(digest: &str) -> PackageIdentity {
        PackageIdentity {
            digest: digest.to_owned(),
            dependencies: BTreeSet::new(),
        }
    }

    #[test]
    fn a_failure_is_not_remembered() {
        let memo = Memo::default();
        let package = Path::new("/ws/lib");
        memo.get_or_compute(package, "{}", None, || Err(miette::miette!("no")))
            .unwrap_err();
        let retried = memo
            .get_or_compute(package, "{}", None, || Ok(identity("a")))
            .unwrap();
        assert_eq!(retried.digest, "a");
    }

    /// Two packages can have the same manifest text.
    #[test]
    fn packages_with_the_same_manifest_are_kept_apart() {
        let memo = Memo::default();
        for name in ["a", "b"] {
            let found = memo
                .get_or_compute(&Path::new("/ws").join(name), "{}", None, || {
                    Ok(identity(name))
                })
                .unwrap();
            assert_eq!(found.digest, name);
        }
    }

    /// Closure work can take long, and every other task would wait for it.
    #[test]
    fn other_packages_can_be_looked_up_while_one_is_computed() {
        let memo = Memo::default();
        memo.get_or_compute(Path::new("/ws/a"), "{}", None, || {
            assert!(memo.0.try_lock().is_ok());
            Ok(identity("a"))
        })
        .unwrap();
    }
}
