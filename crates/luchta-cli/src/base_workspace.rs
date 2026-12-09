//! The workspace as a base commit recorded it, for `--since`.
//!
//! Comparing a package's external dependency closure at the base ref with
//! HEAD's only means something when each side uses its own package graph:
//! root `resolutions`, npm aliases and the workspace list decide which
//! dependencies are workspaces, and so which ones the lockfile is asked about.
//! [`base_package_graph`] discovers the base workspace and builds its graph
//! from the `package.json` files in the base commit's git tree, read straight
//! from the object database.

use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};

use luchta_lockfiles::Lockfile;
use luchta_workspace::{normalize_path, ManifestSource, PackageGraph, YarnWorkspace};

use crate::{cache_ctx::LockfileState, dep_closure_diff::ClosureSide};

/// The base side of a `--since` dependency-closure comparison.
pub(crate) struct BaseWorkspace<'repo> {
    lockfile: LockfileState,
    graph: PackageGraph,
    manifests: TreeManifests<'repo>,
}

impl<'repo> BaseWorkspace<'repo> {
    /// Reads the workspace at `workspace_relative` in the base commit's
    /// `tree`, whose `yarn.lock` is `lockfile`.
    ///
    /// Manifests are read unless the lockfile failed to parse, which already
    /// selects every package. An absent lockfile still needs the base graph:
    /// its workspace edges are compared even when neither side has external
    /// dependencies. When the base workspace can't be read or its graph
    /// can't be built (including a workspace glob that matches a symlinked
    /// `package.json`, or a submodule or anything a glob could match below
    /// one), a warning is printed and the lockfile state becomes `Failed`, so
    /// every package is selected rather than compared against a guess.
    pub(crate) fn load(
        tree: &gix::Tree<'repo>,
        workspace_relative: &Path,
        workspace_root: &Path,
        lockfile: LockfileState,
    ) -> Self {
        // Keys and node paths use the normalized root, as `WorkspaceTargets`
        // does, so `nested/../nested` still finds the root manifest.
        let workspace_root = normalize_path(workspace_root);
        let built = (!is_failed(&lockfile)).then(|| {
            read_base_graph(
                tree,
                workspace_relative,
                &workspace_root,
                parsed_lockfile(&lockfile),
            )
        });
        let (lockfile, parts) = settle(lockfile, built);
        let (graph, manifests) =
            parts.unwrap_or_else(|| (PackageGraph::new(), TreeManifests::empty(tree.repo())));
        Self {
            lockfile,
            graph,
            manifests,
        }
    }

    /// The comparison side this workspace describes.
    pub(crate) fn side(&self) -> ClosureSide<'_> {
        ClosureSide {
            lockfile: &self.lockfile,
            package_graph: &self.graph,
            manifests: &self.manifests,
        }
    }
}

/// Every `package.json` under the workspace root in a git tree, by the
/// normalized path it would have in the working tree.
///
/// Only `package.json` files are recorded; reading `yarn.lock` through this
/// source fails with `NotFound`. That's fine because the base lockfile is
/// read separately: graph building gets it when it parsed, and when the base
/// has none, `NotFound` is the truth.
struct TreeManifests<'repo> {
    repo: &'repo gix::Repository,
    entries: HashMap<PathBuf, TreeManifest>,
    /// Submodule directories. Their contents aren't in this repository, so
    /// discovery fails if a workspace glob could reach into one.
    submodules: Vec<PathBuf>,
}

/// A `package.json` location in the base tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeManifest {
    /// A regular file with this blob.
    Blob(gix::ObjectId),
    /// A symlinked `package.json`: its target may live anywhere, so the
    /// tree can't supply it. Reading it is an error, so a workspace glob that
    /// matches one makes the base side unknown.
    Symlink,
}

/// What [`TreeManifests::walk`] does with one tree entry.
enum EntryKind {
    Descend,
    Manifest,
    SymlinkedManifest,
    Submodule,
    Skip,
}

/// Classifies a tree entry named `name` with `mode`. `node_modules` isn't
/// walked, matching disk discovery.
fn classify(mode: gix::object::tree::EntryMode, name: &Path) -> EntryKind {
    let is_manifest = name.as_os_str() == "package.json";
    if mode.is_commit() {
        EntryKind::Submodule
    } else if mode.is_tree() && name.as_os_str() != "node_modules" {
        EntryKind::Descend
    } else if is_manifest && mode.is_link() {
        EntryKind::SymlinkedManifest
    } else if is_manifest && mode.is_blob() {
        EntryKind::Manifest
    } else {
        EntryKind::Skip
    }
}

impl<'repo> TreeManifests<'repo> {
    fn empty(repo: &'repo gix::Repository) -> Self {
        Self {
            repo,
            entries: HashMap::new(),
            submodules: Vec::new(),
        }
    }

    /// Collects the manifests below `workspace_relative` in `tree`, keyed by
    /// their path under `workspace_root`. A missing workspace directory
    /// yields no manifests.
    fn collect(
        tree: &gix::Tree<'repo>,
        workspace_relative: &Path,
        workspace_root: &Path,
    ) -> Result<Self, String> {
        let mut manifests = Self::empty(tree.repo());
        workspace_subtree(tree, workspace_relative)?.map_or(Ok(()), |workspace_tree| {
            manifests.walk(workspace_tree, &normalize_path(workspace_root))
        })?;
        Ok(manifests)
    }

    /// Records the manifests and submodules in `tree` and every directory
    /// below it.
    fn walk(&mut self, tree: gix::Tree<'repo>, workspace_root: &Path) -> Result<(), String> {
        let mut pending = vec![(tree, workspace_root.to_path_buf())];
        while let Some((tree, dir)) = pending.pop() {
            for entry in tree.iter() {
                let entry = entry.map_err(|error| error.to_string())?;
                let name = gix::path::from_bstr(entry.inner.filename)
                    .map_err(|error| error.to_string())?;
                let path = dir.join(&name);
                match classify(entry.inner.mode, &name) {
                    EntryKind::Descend => pending.push((
                        self.repo
                            .find_tree(entry.inner.oid)
                            .map_err(|error| error.to_string())?,
                        path,
                    )),
                    EntryKind::Manifest => {
                        self.entries
                            .insert(path, TreeManifest::Blob(entry.inner.oid.to_owned()));
                    }
                    EntryKind::SymlinkedManifest => {
                        self.entries.insert(path, TreeManifest::Symlink);
                    }
                    EntryKind::Submodule => self.submodules.push(path),
                    EntryKind::Skip => {}
                }
            }
        }
        Ok(())
    }

    /// Directories that hold a `package.json`, including symlinked ones.
    fn manifest_dirs(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.entries
            .keys()
            .filter_map(|path| path.parent().map(Path::to_path_buf))
    }
}

impl ManifestSource for TreeManifests<'_> {
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        let path = normalize_path(path);
        match self.entries.get(&path) {
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} is not in the base tree", path.display()),
            )),
            Some(TreeManifest::Symlink) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("{} is a symlink in the base tree", path.display()),
            )),
            Some(TreeManifest::Blob(id)) => {
                let blob = self.repo.find_blob(*id).map_err(io::Error::other)?;
                String::from_utf8(blob.data.clone())
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            }
        }
    }
}

/// The tree at `workspace_relative` in `tree`, or `None` when the commit has
/// nothing there.
fn workspace_subtree<'repo>(
    tree: &gix::Tree<'repo>,
    workspace_relative: &Path,
) -> Result<Option<gix::Tree<'repo>>, String> {
    if workspace_relative.as_os_str().is_empty() {
        return Ok(Some(tree.clone()));
    }
    let Some(entry) = tree
        .lookup_entry_by_path(workspace_relative)
        .map_err(|error| error.to_string())?
    else {
        return Ok(None);
    };
    if !entry.mode().is_tree() {
        return Ok(None);
    }
    tree.repo()
        .find_tree(entry.object_id())
        .map(Some)
        .map_err(|error| error.to_string())
}

type BaseGraph<'repo> = (PackageGraph, TreeManifests<'repo>);

/// Whether the lockfile failed to parse. Every package is selected then,
/// so the base graph isn't needed.
fn is_failed(state: &LockfileState) -> bool {
    matches!(state, LockfileState::Failed(_))
}

/// The lockfile in `state` if it parsed.
fn parsed_lockfile(state: &LockfileState) -> Option<&dyn Lockfile> {
    match state {
        LockfileState::Parsed(parsed) => Some(&**parsed),
        _ => None,
    }
}

/// Reads the base workspace's manifests from `tree` and builds its graph.
/// A base without a readable workspace, including one with no root
/// `package.json` or no `workspaces` field, is an error like any other.
fn read_base_graph<'repo>(
    tree: &gix::Tree<'repo>,
    workspace_relative: &Path,
    workspace_root: &Path,
    lockfile: Option<&dyn Lockfile>,
) -> Result<BaseGraph<'repo>, String> {
    TreeManifests::collect(tree, workspace_relative, workspace_root).and_then(|manifests| {
        base_package_graph(&manifests, workspace_root, lockfile).map(|graph| (graph, manifests))
    })
}

/// Turns a failed base graph into a `Failed` lockfile state, so every
/// package is selected rather than compared against a guess. `None` means
/// the graph wasn't needed.
fn settle<'repo>(
    lockfile: LockfileState,
    built: Option<Result<BaseGraph<'repo>, String>>,
) -> (LockfileState, Option<BaseGraph<'repo>>) {
    match built {
        Some(Ok(parts)) => (lockfile, Some(parts)),
        Some(Err(error)) => {
            // The error quotes paths from the repository, which can hold
            // terminal control characters.
            let shown = escape_control_chars(&error);
            eprintln!(
                "warning: --since could not read the workspace at the base ref, so every \
                 package counts as changed: {shown}"
            );
            (
                LockfileState::Failed(format!(
                    "could not read the workspace at the base ref: {error}"
                )),
                None,
            )
        }
        None => (lockfile, None),
    }
}

/// `text` with control characters and Unicode bidi controls written as
/// escapes (`\u{1b}`, `\n`, `\u{202e}`), so printing it can't move the
/// cursor, restyle the terminal or reorder what the reader sees.
fn escape_control_chars(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() || is_bidi_control(ch) {
                ch.escape_default().to_string()
            } else {
                ch.to_string()
            }
        })
        .collect()
}

/// Unicode characters that change text direction: the marks, embeddings,
/// overrides and isolates.
fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
    )
}

/// Discovers the workspace `manifests` describe and builds its package graph
/// with `lockfile`, the base commit's `yarn.lock` if it has one. Node paths are under
/// `workspace_root`, like HEAD's graph. Any manifest that is missing,
/// unreadable or invalid where discovery or the graph needs it is an error:
/// the caller can't tell what that commit installed.
fn base_package_graph(
    manifests: &TreeManifests<'_>,
    workspace_root: &Path,
    lockfile: Option<&dyn Lockfile>,
) -> Result<PackageGraph, String> {
    let packages = YarnWorkspace::new(workspace_root)
        .discover_from(
            manifests,
            manifests.manifest_dirs(),
            manifests.submodules.iter().cloned(),
        )
        .map_err(|error| error.to_string())?;
    PackageGraph::build_with_source(packages, Some(workspace_root), lockfile, manifests)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::{fs, process::Command};

    use luchta_types::PackageName;
    use tempfile::TempDir;

    use super::*;
    use crate::cache_ctx::parse_lockfile_content;

    const ROOT: &str = r#"{"name":"root","private":true,"workspaces":["packages/*"]}"#;
    const LOCKFILE: &str = r#"__metadata:
  version: 8
  cacheKey: 10

"left-pad@npm:^1.0.0":
  version: 1.0.0
  resolution: "left-pad@npm:1.0.0"
"#;

    /// A git repository with one commit holding `files`.
    struct Fixture {
        dir: TempDir,
        repo: gix::Repository,
    }

    impl Fixture {
        fn new(files: &[(&str, &[u8])]) -> Self {
            Self::with(files, |_| {})
        }

        /// Writes `files`, lets `extra` stage anything else, then commits.
        fn with(files: &[(&str, &[u8])], extra: impl FnOnce(&Path)) -> Self {
            let dir = TempDir::new().unwrap();
            git(dir.path(), &["init", "-q"]);
            for (path, contents) in files {
                let path = dir.path().join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents).unwrap();
            }
            git(dir.path(), &["add", "-A"]);
            extra(dir.path());
            git(dir.path(), &["commit", "-q", "-m", "base"]);
            let repo = gix::open(dir.path()).unwrap();
            Self { dir, repo }
        }

        fn tree(&self) -> gix::Tree<'_> {
            self.repo.head_commit().unwrap().tree().unwrap()
        }

        fn load(&self, workspace_root: &Path) -> BaseWorkspace<'_> {
            self.load_with(workspace_root, parse_lockfile_content(LOCKFILE))
        }

        fn load_with(&self, workspace_root: &Path, lockfile: LockfileState) -> BaseWorkspace<'_> {
            BaseWorkspace::load(&self.tree(), Path::new(""), workspace_root, lockfile)
        }
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args([
                "-c",
                "user.name=Luchta Tests",
                "-c",
                "user.email=luchta@example.com",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    /// Stages a submodule entry at `path` pointing at an arbitrary commit.
    fn add_gitlink(dir: &Path, path: &str) {
        git(
            dir,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{},{path}", "1".repeat(40)),
            ],
        );
    }

    #[cfg(unix)]
    fn add_symlinked_manifest(dir: &Path, path: &str) {
        let link = dir.join(path);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("../a/package.json", &link).unwrap();
        git(dir, &["add", path]);
    }

    fn is_failed(base: &BaseWorkspace<'_>) -> bool {
        matches!(base.lockfile, LockfileState::Failed(_))
    }

    #[cfg(unix)]
    #[test]
    fn collect_skips_node_modules_and_marks_symlinks_and_submodules() {
        let fixture = Fixture::with(
            &[
                ("package.json", ROOT.as_bytes()),
                ("packages/a/package.json", br#"{"name":"a"}"#),
                ("packages/a/README.md", b"not a manifest"),
                ("node_modules/dep/package.json", br#"{"name":"dep"}"#),
                ("packages/a/node_modules/x/package.json", br#"{"name":"x"}"#),
            ],
            |dir| {
                add_symlinked_manifest(dir, "packages/link/package.json");
                add_gitlink(dir, "packages/sub");
            },
        );
        let manifests =
            TreeManifests::collect(&fixture.tree(), Path::new(""), Path::new("/ws")).unwrap();

        let mut kinds: Vec<_> = manifests
            .entries
            .iter()
            .map(|(path, entry)| {
                let kind = match entry {
                    TreeManifest::Blob(_) => "blob",
                    TreeManifest::Symlink => "symlink",
                };
                (path.to_str().unwrap(), kind)
            })
            .collect();
        kinds.sort_unstable();

        assert_eq!(
            kinds,
            [
                ("/ws/package.json", "blob"),
                ("/ws/packages/a/package.json", "blob"),
                ("/ws/packages/link/package.json", "symlink"),
            ]
        );
        assert_eq!(manifests.submodules, [PathBuf::from("/ws/packages/sub")]);
    }

    #[cfg(unix)]
    #[test]
    fn read_to_string_reports_missing_unsupported_and_non_utf8_manifests() {
        let fixture = Fixture::with(
            &[
                ("package.json", ROOT.as_bytes()),
                ("packages/a/package.json", br#"{"name":"a"}"#),
                ("packages/bad/package.json", &[0xff, 0xfe]),
            ],
            |dir| add_symlinked_manifest(dir, "packages/link/package.json"),
        );
        let manifests =
            TreeManifests::collect(&fixture.tree(), Path::new(""), Path::new("/ws")).unwrap();
        let kind = |path: &str| {
            manifests
                .read_to_string(Path::new(path))
                .unwrap_err()
                .kind()
        };

        assert_eq!(
            kind("/ws/packages/missing/package.json"),
            io::ErrorKind::NotFound
        );
        assert_eq!(kind("/ws/yarn.lock"), io::ErrorKind::NotFound);
        assert_eq!(
            kind("/ws/packages/bad/package.json"),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            kind("/ws/packages/link/package.json"),
            io::ErrorKind::Unsupported
        );
        assert_eq!(
            manifests
                .read_to_string(Path::new("/ws/packages/../packages/a/package.json"))
                .unwrap(),
            r#"{"name":"a"}"#
        );
    }

    #[test]
    fn unreadable_base_workspace_fails_the_base_side() {
        let a: &[u8] = br#"{"name":"a"}"#;
        for (case, files) in [
            (
                "missing root manifest",
                vec![("packages/a/package.json", a)],
            ),
            (
                "non-UTF-8 workspace manifest",
                vec![
                    ("package.json", ROOT.as_bytes()),
                    ("packages/a/package.json", &[0xff, 0xfe][..]),
                ],
            ),
            (
                "invalid workspace manifest",
                vec![
                    ("package.json", ROOT.as_bytes()),
                    ("packages/a/package.json", b"{ not json"),
                ],
            ),
        ] {
            let fixture = Fixture::new(&files);
            assert!(is_failed(&fixture.load(fixture.dir.path())), "{case}");
        }
    }

    /// Without a base yarn.lock the graph is still needed for its workspace
    /// edges, so a root manifest's workspace still has to read.
    #[test]
    fn unreadable_base_workspace_without_a_lockfile_fails_the_base_side() {
        for manifest in [&[0xff, 0xfe][..], b"{ not json"] {
            let fixture = Fixture::new(&[
                ("package.json", ROOT.as_bytes()),
                ("packages/a/package.json", manifest),
            ]);
            let base = fixture.load_with(fixture.dir.path(), LockfileState::Absent);
            assert!(is_failed(&base), "{manifest:?}");
        }
    }

    /// A base with no workspace (no root manifest, or one without
    /// `workspaces`) can't be compared, with or without a lockfile.
    #[test]
    fn base_without_a_workspace_fails_the_base_side() {
        let a: &[u8] = br#"{"name":"a"}"#;
        for files in [
            vec![("packages/a/package.json", a)],
            vec![
                ("package.json", br#"{"name":"root"}"#),
                ("packages/a/package.json", a),
            ],
        ] {
            let fixture = Fixture::new(&files);
            let base = fixture.load_with(fixture.dir.path(), LockfileState::Absent);
            assert!(is_failed(&base), "{files:?}");
        }
    }

    /// A failed lockfile already selects everything, so the base tree isn't
    /// read: even an unreadable workspace keeps the lockfile's own message.
    #[test]
    fn failed_lockfile_skips_reading_the_base_workspace() {
        let fixture = Fixture::new(&[("packages/a/package.json", b"{ not json")]);
        let base = fixture.load_with(
            fixture.dir.path(),
            LockfileState::Failed("bad lockfile".into()),
        );

        assert!(
            matches!(&base.lockfile, LockfileState::Failed(message) if message == "bad lockfile")
        );
    }

    #[test]
    fn absent_lockfile_still_builds_the_base_graph() {
        let fixture = Fixture::new(&[
            ("package.json", ROOT.as_bytes()),
            ("packages/a/package.json", br#"{"name":"a"}"#),
        ]);
        let base = fixture.load_with(fixture.dir.path(), LockfileState::Absent);

        assert!(matches!(base.lockfile, LockfileState::Absent));
        assert!(base.graph.node(&PackageName::from("a")).is_ok());
    }

    #[test]
    fn escape_control_chars_escapes_control_and_bidi_characters() {
        assert_eq!(
            escape_control_chars("packages/\u{1b}[31mred\n\u{7f}/é\u{202e}txt/package.json"),
            "packages/\\u{1b}[31mred\\n\\u{7f}/é\\u{202e}txt/package.json"
        );
    }

    #[test]
    fn escape_control_chars_escapes_every_bidi_control() {
        let bidi_controls = [
            '\u{061c}', // arabic letter mark
            '\u{200e}', // left-to-right mark
            '\u{200f}', // right-to-left mark
            '\u{202a}', // embeddings and overrides: lower bound
            '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', // upper bound
            '\u{2066}', // isolates: lower bound
            '\u{2067}', '\u{2068}', '\u{2069}', // upper bound
        ];
        for ch in bidi_controls {
            assert_eq!(
                escape_control_chars(&format!("a{ch}b")),
                format!("a\\u{{{:x}}}b", u32::from(ch)),
                "U+{:04X} must be escaped",
                u32::from(ch)
            );
        }
    }

    #[test]
    fn escape_control_chars_keeps_neighbours_of_bidi_ranges() {
        let neighbours = [
            '\u{061b}', // before U+061C
            '\u{061d}', // after U+061C
            '\u{200d}', // before U+200E (zero-width joiner)
            '\u{2010}', // after U+200F
            '\u{2029}', // before U+202A
            '\u{202f}', // after U+202E
            '\u{2065}', // before U+2066
            '\u{206a}', // after U+2069
        ];
        for ch in neighbours {
            let text = format!("a{ch}b");
            assert_eq!(
                escape_control_chars(&text),
                text,
                "U+{:04X} must not be escaped",
                u32::from(ch)
            );
        }
    }

    #[test]
    fn submodule_matched_by_workspace_glob_fails_the_base_side() {
        let files: &[(&str, &[u8])] = &[
            ("package.json", ROOT.as_bytes()),
            ("packages/a/package.json", br#"{"name":"a"}"#),
        ];
        let matched = Fixture::with(files, |dir| add_gitlink(dir, "packages/sub"));
        let unmatched = Fixture::with(files, |dir| add_gitlink(dir, "vendor/sub"));

        assert!(is_failed(&matched.load(matched.dir.path())));
        let base = unmatched.load(unmatched.dir.path());
        assert!(matches!(base.lockfile, LockfileState::Parsed(_)));
        assert!(base.graph.node(&PackageName::from("a")).is_ok());
    }

    #[test]
    fn submodule_a_nested_workspace_glob_could_reach_fails_the_base_side() {
        let files: &[(&str, &[u8])] = &[
            (
                "package.json",
                br#"{"name":"root","private":true,"workspaces":["packages/*","vendor/*/packages/*"]}"#,
            ),
            ("packages/a/package.json", br#"{"name":"a"}"#),
        ];
        let nested = Fixture::with(files, |dir| add_gitlink(dir, "vendor/lib"));
        let unreachable = Fixture::with(files, |dir| add_gitlink(dir, "tools/lib"));

        assert!(is_failed(&nested.load(nested.dir.path())));
        let base = unreachable.load(unreachable.dir.path());
        assert!(matches!(base.lockfile, LockfileState::Parsed(_)));
        assert!(base.graph.node(&PackageName::from("a")).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_manifest_matched_by_workspace_glob_fails_the_base_side() {
        let fixture = Fixture::with(
            &[
                ("package.json", ROOT.as_bytes()),
                ("packages/a/package.json", br#"{"name":"a"}"#),
            ],
            |dir| add_symlinked_manifest(dir, "packages/link/package.json"),
        );

        assert!(is_failed(&fixture.load(fixture.dir.path())));
    }

    #[test]
    fn workspace_root_with_dot_dot_still_applies_root_resolutions() {
        let fixture = Fixture::new(&[
            (
                "package.json",
                br#"{"name":"root","private":true,"workspaces":["packages/*"],"resolutions":{"left-pad":"workspace:packages/fork"}}"#,
            ),
            (
                "packages/a/package.json",
                br#"{"name":"a","dependencies":{"left-pad":"^1.0.0"}}"#,
            ),
            ("packages/fork/package.json", br#"{"name":"fork"}"#),
        ]);
        let root = fixture.dir.path().join("packages/../.");

        let base = fixture.load(&root);

        assert!(matches!(base.lockfile, LockfileState::Parsed(_)));
        let dependencies = base.graph.dependencies_of(&PackageName::from("a")).unwrap();
        assert!(
            dependencies
                .iter()
                .any(|package| package.name.as_str() == "fork"),
            "root resolutions were not applied: {dependencies:?}"
        );
    }
}
