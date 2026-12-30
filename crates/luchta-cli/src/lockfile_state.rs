//! The workspace lockfile as the CLI sees it: missing, readable, or broken.

use std::{
    fs, io,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

use luchta_lockfiles::{parse_lockfile, Lockfile};
use luchta_workspace::CurrentLockfile;

#[derive(Clone, Debug)]
pub(crate) enum LockfileState {
    Absent,
    Parsed(ParsedLockfile),
    Failed(String),
}

impl LockfileState {
    /// The lockfile as the package graph's checks take it, `None` when the
    /// project has none. A failed one is an error: passing it on as `None`
    /// would check the graph against a project without a lockfile.
    pub(crate) fn current(&self) -> miette::Result<Option<CurrentLockfile<'_>>> {
        match self {
            Self::Absent => Ok(None),
            Self::Failed(message) => Err(miette::miette!("{message}")),
            Self::Parsed(parsed) => Ok(Some(CurrentLockfile {
                text: &parsed.text,
                parsed: parsed.lockfile.as_ref(),
            })),
        }
    }

    /// The parsed lockfile, `None` when there isn't one or it couldn't be
    /// read or parsed;
    /// [`LockfileState::current`] tells those apart.
    pub(crate) fn shared(&self) -> Option<&Arc<dyn Lockfile>> {
        match self {
            Self::Parsed(parsed) => Some(&parsed.lockfile),
            Self::Absent | Self::Failed(_) => None,
        }
    }
}

/// A parsed lockfile together with the text it was parsed from, which the
/// package graph's checks need and which shows whether a reread changed
/// anything.
#[derive(Clone, Debug)]
pub(crate) struct ParsedLockfile {
    text: Arc<str>,
    lockfile: Arc<dyn Lockfile>,
}

impl Deref for ParsedLockfile {
    type Target = dyn Lockfile;

    fn deref(&self) -> &Self::Target {
        self.lockfile.as_ref()
    }
}

/// Attempts to load workspace lockfile once and classify outcome:
/// missing/empty -> `Absent`, parses -> `Parsed`, parse error or non-NotFound
/// I/O error -> `Failed` (which `gather_pkg_dep_pairs` surfaces as `Err`, so the
/// caller disables caching for that task).
pub(crate) fn load_lockfile_state(workspace_root: &Path) -> LockfileState {
    RevalidatedLockfile::new(workspace_root).current()
}

/// Classifies lockfile content without filesystem access, treating blank content as absent.
pub(crate) fn parse_lockfile_content(content: &str) -> LockfileState {
    if content.trim().is_empty() {
        return LockfileState::Absent;
    }

    match parse_lockfile(content) {
        Ok(lockfile) => LockfileState::Parsed(ParsedLockfile {
            text: content.into(),
            lockfile: lockfile.into(),
        }),
        Err(error) => LockfileState::Failed(error.to_string()),
    }
}

/// The lockfile of a workspace whose tasks may edit it while it's in use.
///
/// Take one [`RevalidatedLockfile::current`] state per comparison and use it
/// throughout, so everything in that comparison sees the same lockfile.
#[derive(Debug)]
pub(crate) struct RevalidatedLockfile {
    path: PathBuf,
    last: Mutex<Option<(Vec<u8>, LockfileState)>>,
}

impl RevalidatedLockfile {
    pub(crate) fn new(workspace_root: &Path) -> Self {
        Self {
            path: workspace_root.join("yarn.lock"),
            last: Mutex::new(None),
        }
    }

    /// The state of the file as it is on disk now.
    ///
    /// Reads the file every time and parses it only when the bytes differ
    /// from the last ones parsed, whether or not those parsed. Size and modification time can't replace
    /// the read: a version bump can leave both as they were.
    pub(crate) fn current(&self) -> LockfileState {
        match fs::read(&self.path) {
            Ok(bytes) => self.state_of(&bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => LockfileState::Absent,
            Err(error) => LockfileState::Failed(error.to_string()),
        }
    }

    /// Parsing holds the lock, so tasks that find the same new lockfile at
    /// the same time parse it once.
    fn state_of(&self, bytes: &[u8]) -> LockfileState {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, state)) = last.as_ref().filter(|(seen, _)| seen == bytes) {
            return state.clone();
        }
        let state = match std::str::from_utf8(bytes) {
            Ok(text) => parse_lockfile_content(text),
            Err(error) => LockfileState::Failed(error.to_string()),
        };
        *last = Some((bytes.to_vec(), state.clone()));
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCKFILE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
"#;

    fn parsed(state: LockfileState) -> ParsedLockfile {
        match state {
            LockfileState::Parsed(parsed) => parsed,
            other => panic!("expected a parsed lockfile, got {other:?}"),
        }
    }

    #[test]
    fn unchanged_bytes_reuse_the_parsed_lockfile() {
        let root = tempfile::tempdir().expect("tempdir");
        fs::write(root.path().join("yarn.lock"), LOCKFILE).expect("write lockfile");
        let lockfile = RevalidatedLockfile::new(root.path());

        let first = parsed(lockfile.current());
        fs::write(root.path().join("yarn.lock"), LOCKFILE).expect("rewrite lockfile");

        assert!(Arc::ptr_eq(
            &first.lockfile,
            &parsed(lockfile.current()).lockfile
        ));
    }

    /// Every task collects its dependencies through this, so a broken
    /// lockfile must not cost each of them a full parse.
    #[test]
    fn unchanged_broken_bytes_are_not_reparsed() {
        let root = tempfile::tempdir().expect("tempdir");
        fs::write(root.path().join("yarn.lock"), "broken: [").expect("write lockfile");
        let lockfile = RevalidatedLockfile::new(root.path());
        assert!(matches!(lockfile.current(), LockfileState::Failed(_)));

        // A marker no parse would produce.
        let marker = LockfileState::Failed("remembered".into());
        lockfile.last.lock().unwrap().as_mut().unwrap().1 = marker;

        assert!(matches!(
            lockfile.current(),
            LockfileState::Failed(message) if message == "remembered"
        ));
    }

    #[test]
    fn an_edit_that_keeps_size_and_mtime_is_reparsed() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("yarn.lock");
        fs::write(&path, LOCKFILE).expect("write lockfile");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        let lockfile = RevalidatedLockfile::new(root.path());
        lockfile.current();

        fs::write(&path, LOCKFILE.replace(": 1.0.0", ": 1.0.1")).expect("edit lockfile");
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|file| file.set_modified(modified))
            .expect("restore mtime");

        let package = parsed(lockfile.current())
            .resolve_package("", "left-pad", "^1.0.0")
            .expect("resolve")
            .expect("left-pad");
        assert_eq!(package.version, "1.0.1");
    }

    #[test]
    fn each_read_reports_the_file_as_it_is_then() {
        let root = tempfile::tempdir().expect("tempdir");
        let path = root.path().join("yarn.lock");
        let lockfile = RevalidatedLockfile::new(root.path());
        assert!(matches!(lockfile.current(), LockfileState::Absent));

        fs::write(&path, LOCKFILE).expect("write lockfile");
        parsed(lockfile.current());
        fs::write(&path, [0xff, 0xfe]).expect("write invalid UTF-8");
        assert!(matches!(lockfile.current(), LockfileState::Failed(_)));
        fs::write(&path, LOCKFILE).expect("restore lockfile");
        parsed(lockfile.current());
        fs::remove_file(&path).expect("remove lockfile");
        assert!(matches!(lockfile.current(), LockfileState::Absent));
    }
}
