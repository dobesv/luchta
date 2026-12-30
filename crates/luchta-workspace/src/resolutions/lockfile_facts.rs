//! What root `resolutions` take from the lockfile, and whether a later
//! lockfile still says the same.

use luchta_lockfiles::Lockfile;
use luchta_types::PackageName;

use super::{root_manifest::Dialect, Redirect, Redirects};
use crate::manifest_dependencies::installed_externally;

/// The lockfile a cache lookup is using, to check against the one a package
/// graph was built with.
///
/// Where the checks take an `Option` of this, `None` says the project has no
/// lockfile. Don't pass `None` for one that can't be read or parsed: the
/// checks could then succeed. Treat that as a failure of its own.
#[derive(Debug, Clone, Copy)]
pub struct CurrentLockfile<'a> {
    /// The content `parsed` came from. Graph construction can go by this
    /// rather than the parsed form to tell which Yarn wrote it.
    pub text: &'a str,
    /// `text` as [`luchta_lockfiles::parse_lockfile`] reads it.
    pub parsed: &'a dyn Lockfile,
}

impl Redirects {
    /// Drops the workspace target of `npm:` alias replacements the lockfile
    /// records as installed from the registry. `"hf": "npm:has-flag@^4"`
    /// names a local `has-flag`, but when that one is at 1.0.0 Yarn installs
    /// `has-flag@npm:4.0.0`, so the entry is an outside replacement. Without
    /// a lockfile entry for the alias, the name match stands. The answer
    /// depends only on `lockfile`, not on one confirmed against earlier.
    pub(crate) fn confirm_alias_targets(&mut self, lockfile: Option<&dyn Lockfile>) {
        for redirect in &mut self.redirects {
            redirect.target = redirect.target_with(lockfile).cloned();
        }
    }

    /// Returns which fact these redirects took from the lockfile would come
    /// out differently with `lockfile`, or `None` when they all stand: the
    /// Yarn dialect, and which `npm:` replacements install a workspace.
    /// `None` for `lockfile` means the project has none.
    pub(crate) fn changed_lockfile_fact(
        &self,
        lockfile: Option<CurrentLockfile<'_>>,
    ) -> Option<&'static str> {
        // Without a root nothing was read from a lockfile.
        self.root.as_ref()?;
        if self.dialect_with(lockfile) != self.dialect {
            return Some("the Yarn version");
        }
        let lockfile = lockfile.map(|lockfile| lockfile.parsed);
        self.redirects
            .iter()
            .any(|redirect| redirect.target_with(lockfile) != redirect.target.as_ref())
            .then_some("whether an `npm:` entry in root `resolutions` installs a workspace")
    }

    /// The dialect [`Dialect::detect`] would find with `lockfile`, going by
    /// what it went by for these redirects. The two ways of reading a
    /// lockfile can disagree: a `__metadata` block past the part that is
    /// sniffed still parses as Berry.
    fn dialect_with(&self, lockfile: Option<CurrentLockfile<'_>>) -> Dialect {
        let format = lockfile
            .filter(|_| self.lockfile_supplied)
            .map(|lockfile| lockfile.parsed.format());
        Dialect::without_sniffing(self.package_manager.as_deref(), format).unwrap_or_else(|| {
            Dialect::sniff_text(lockfile.map_or(&[], |lockfile| lockfile.text.as_bytes()))
        })
    }
}

impl Redirect {
    /// The workspace this entry installs, going by `lockfile`.
    fn target_with(&self, lockfile: Option<&dyn Lockfile>) -> Option<&PackageName> {
        self.named_target
            .as_ref()
            .filter(|_| !installed_externally(lockfile, &self.name, &self.replacement))
    }
}
