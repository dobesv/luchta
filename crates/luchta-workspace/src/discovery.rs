//! Workspace discovery abstractions.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use luchta_glob::{build_path_glob, PathMatcher};
use serde::Deserialize;
use walkdir::WalkDir;

use crate::{
    manifest_identity::RecordedManifest, FileSystemManifests, ManifestSource, PackageNode,
    WorkspaceError,
};

/// Abstraction for loading workspace package metadata from a repository root.
pub trait WorkspaceDiscovery: Send + Sync + std::fmt::Debug {
    /// Discovers packages that participate in current workspace.
    fn discover(&self) -> Result<Vec<PackageNode>, WorkspaceError>;
}

/// Reads the `name` field from a `package.json` file at the given path.
///
/// The `path` argument must point directly to a `package.json` file.
/// Returns `Some(name)` if the file exists, parses as valid JSON, and has a
/// non-empty `name` field. Returns `None` on any error (file not found,
/// parse error, missing `name` field, or empty name).
pub fn find_package_name_at(path: &Path) -> Option<String> {
    read_package_json(&FileSystemManifests, path)
        .ok()
        .and_then(|pkg| pkg.name)
        .filter(|name| !name.is_empty())
}

/// Yarn workspace discovery backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YarnWorkspace {
    root: PathBuf,
}

impl YarnWorkspace {
    /// Creates Yarn workspace discovery backend rooted at provided path.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Returns configured workspace root.
    pub fn root(&self) -> &PathBuf {
        &self.root
    }

    /// Discovers packages like [`WorkspaceDiscovery::discover`], but reads
    /// manifests from `source` and takes the directories that hold a
    /// `package.json` from `manifest_dirs` instead of walking the
    /// filesystem. `manifest_dirs` are absolute paths under the root; the
    /// workspace globs, the `node_modules` exclusion and the root manifest
    /// apply as they do on disk. `--since` uses this to discover the
    /// workspace a base commit had from its git tree.
    ///
    /// `opaque_dirs` are directories whose contents `source` can't list, such
    /// as git submodules. Discovery fails when a workspace glob could match
    /// one of them or anything below it, because the packages there are
    /// unknown; opaque directories no glob can reach are ignored.
    pub fn discover_from(
        &self,
        source: &dyn ManifestSource,
        manifest_dirs: impl IntoIterator<Item = PathBuf>,
        opaque_dirs: impl IntoIterator<Item = PathBuf>,
    ) -> Result<Vec<PackageNode>, WorkspaceError> {
        let root = RootRead::read(source, &self.root)?;
        let globs = workspace_globs(&root.package)?;
        let matcher = build_globset(&globs)?;
        if let Some(dir) = opaque_dirs
            .into_iter()
            .find(|dir| self.could_hold_workspace_dir(dir, &globs, &matcher))
        {
            return Err(WorkspaceError::Discovery(format!(
                "{} could hold workspace packages, but its contents aren't available",
                dir.display()
            )));
        }
        let package_paths = manifest_dirs
            .into_iter()
            .filter(|dir| self.is_workspace_dir(dir, &matcher))
            .collect();
        self.package_nodes(root, package_paths, source)
    }

    /// Returns whether `dir`, a directory below the root, matches a
    /// workspace glob outside `node_modules`.
    fn is_workspace_dir(&self, dir: &Path, matcher: &PathMatcher) -> bool {
        dir.strip_prefix(&self.root).is_ok_and(|relative| {
            !relative.as_os_str().is_empty()
                && !is_node_modules(relative)
                && matcher.is_match(relative)
        })
    }

    /// Returns whether `dir`, or a directory below it, could match a
    /// workspace glob. Negated globs only count when they certainly exclude
    /// `dir` and everything below it, so this errs towards yes.
    fn could_hold_workspace_dir(
        &self,
        dir: &Path,
        globs: &[String],
        matcher: &PathMatcher,
    ) -> bool {
        self.is_workspace_dir(dir, matcher)
            || dir.strip_prefix(&self.root).is_ok_and(|relative| {
                !is_node_modules(relative)
                    && !negations_exclude_subtree(globs, relative)
                    && globs
                        .iter()
                        .filter(|glob| !luchta_glob::is_negated(glob))
                        .any(|glob| glob_could_match_below(glob, relative))
            })
    }

    /// The root package (when it has a `name`) followed by the package in
    /// each of `package_paths`, read from `source`.
    fn package_nodes(
        &self,
        root: RootRead,
        package_paths: BTreeSet<PathBuf>,
        source: &dyn ManifestSource,
    ) -> Result<Vec<PackageNode>, WorkspaceError> {
        // Include root package when it has a `name` field so `#task`
        // references resolve even when the root package.json lacks scripts.
        let RootRead { package, record } = root;
        let root = package
            .name
            .is_some()
            .then(|| package_node_from_package_json(package, self.root.clone()));
        root.into_iter()
            .chain(package_paths.into_iter().map(|package_path| {
                let package_json = read_package_json(source, &package_path.join("package.json"))?;
                package_node_from_package_json(package_json, package_path)
            }))
            .map(|node| Ok(node?.with_discovered_from(Arc::clone(&record))))
            .collect()
    }
}

/// The root manifest as discovery read it.
struct RootRead {
    package: PackageJson,
    /// Kept with the packages, so that the graph built from them can tell
    /// whether the root changed before it was read again.
    record: Arc<RecordedManifest>,
}

impl RootRead {
    fn read(source: &dyn ManifestSource, root: &Path) -> Result<Self, WorkspaceError> {
        let path = root.join("package.json");
        let contents = read_manifest(source, &path)?;
        Ok(Self {
            package: parse_package_json(&contents, &path)?,
            record: Arc::new(RecordedManifest::for_discovery(&contents)),
        })
    }
}

#[derive(Debug, Deserialize)]
struct PackageJson {
    name: Option<String>,
    #[serde(default)]
    workspaces: Option<WorkspacesField>,
    #[serde(default)]
    scripts: HashMap<String, String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum WorkspacesField {
    Array(Vec<String>),
    Object { packages: Vec<String> },
}

impl WorkspacesField {
    fn packages(self) -> Vec<String> {
        match self {
            Self::Array(packages) => packages,
            Self::Object { packages } => packages,
        }
    }
}

impl YarnWorkspace {
    /// Walks the workspace tree collecting directories that match a workspace
    /// glob and contain a `package.json`.
    fn collect_package_paths(
        &self,
        matcher: &PathMatcher,
    ) -> Result<BTreeSet<PathBuf>, WorkspaceError> {
        let mut package_paths = BTreeSet::new();

        for entry in WalkDir::new(&self.root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| !is_node_modules(entry.path()))
        {
            let entry = entry.map_err(|error| WorkspaceError::Discovery(error.to_string()))?;
            if let Some(path) = self.matched_package_dir(&entry, matcher)? {
                package_paths.insert(path);
            }
        }

        Ok(package_paths)
    }

    /// Returns the package directory for `entry` when it is a workspace-matched
    /// directory containing a `package.json`, otherwise `None`.
    fn matched_package_dir(
        &self,
        entry: &walkdir::DirEntry,
        matcher: &PathMatcher,
    ) -> Result<Option<PathBuf>, WorkspaceError> {
        if !entry.file_type().is_dir() {
            return Ok(None);
        }

        let path = entry.path();
        if path == self.root {
            return Ok(None);
        }

        let relative_path = path
            .strip_prefix(&self.root)
            .map_err(|error| WorkspaceError::Discovery(error.to_string()))?;

        if !matcher.is_match(relative_path) {
            return Ok(None);
        }

        if path.join("package.json").is_file() {
            Ok(Some(path.to_path_buf()))
        } else {
            Ok(None)
        }
    }
}

impl WorkspaceDiscovery for YarnWorkspace {
    fn discover(&self) -> Result<Vec<PackageNode>, WorkspaceError> {
        let root = RootRead::read(&FileSystemManifests, &self.root)?;
        let matcher = workspace_matcher(&root.package)?;
        let package_paths = self.collect_package_paths(&matcher)?;
        self.package_nodes(root, package_paths, &FileSystemManifests)
    }
}

/// Compiles the root manifest's `workspaces` globs.
fn workspace_matcher(root_package: &PackageJson) -> Result<PathMatcher, WorkspaceError> {
    build_globset(&workspace_globs(root_package)?)
}

/// The root manifest's `workspaces` globs.
fn workspace_globs(root_package: &PackageJson) -> Result<Vec<String>, WorkspaceError> {
    Ok(root_package
        .workspaces
        .as_ref()
        .ok_or_else(|| {
            WorkspaceError::Discovery("root package.json missing workspaces field".into())
        })?
        .clone()
        .packages())
}

/// Returns whether the negated globs among `globs` exclude every path strictly
/// below `dir`, a path relative to the workspace root.
///
/// Only a negation ending in `/**` excludes a whole subtree: `!vendor/**`
/// covers everything strictly below `vendor`. That's enough when its prefix
/// matches `dir` itself, since the caller checks `dir` against the full
/// matcher separately. Anything else, including a negation that doesn't
/// compile on its own, doesn't count.
///
/// This relies on [`PathMatcher`] letting negations win over includes
/// whatever their order (see `path_matcher_negation_wins_regardless_of_order`
/// in `luchta-glob`); if that ever changes, so must this.
fn negations_exclude_subtree(globs: &[String], dir: &Path) -> bool {
    let negated: Vec<_> = globs
        .iter()
        .filter_map(|glob| match luchta_glob::split_negation(glob) {
            (true, body) => Some(body),
            (false, _) => None,
        })
        .collect();
    negated.iter().any(|body| {
        if *body == "**" {
            return true;
        }
        let Some(matcher) = body
            .strip_suffix("/**")
            .and_then(|prefix| build_path_glob(prefix).ok())
            .map(|glob| glob.compile_matcher())
        else {
            return false;
        };
        dir.ancestors()
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
            .any(|ancestor| matcher.is_match(ancestor))
    })
}

/// Returns whether `glob` could match a path strictly below `dir`, a path
/// relative to the workspace root. Each of `dir`'s components must match
/// the glob's component at the same depth, and the glob must go deeper; a
/// `**` component can match anything below.
///
/// The answer errs towards yes when the glob can't be compared one
/// component at a time: a brace group holding a `/` (such as
/// `{apps/*,vendor/*/pkgs/*}`) spans components, a character class is
/// treated as if it might (splitting on `/` would cut a class like `[/]`
/// in two), and a component that doesn't compile on its own can't be
/// judged.
fn glob_could_match_below(glob: &str, dir: &Path) -> bool {
    let spans_components = has_brace_group_with_separator(glob) || has_char_class(glob);
    spans_components || components_could_match_below(glob, dir, glob_component_matches)
}

/// Returns whether `glob` has an unescaped `[`, which opens a character
/// class.
fn has_char_class(glob: &str) -> bool {
    let mut chars = glob.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '[' => return true,
            _ => {}
        }
    }
    false
}

/// The component-by-component walk behind [`glob_could_match_below`].
/// `component_matches` says whether one glob component matches one path
/// component, or `None` when it can't tell.
fn components_could_match_below(
    glob: &str,
    dir: &Path,
    component_matches: impl Fn(&str, &OsStr) -> Option<bool>,
) -> bool {
    let mut glob_parts = glob.split('/');
    for dir_part in dir.components() {
        let Some(glob_part) = glob_parts.next() else {
            return false;
        };
        if glob_part == "**" {
            return true;
        }
        match component_matches(glob_part, dir_part.as_os_str()) {
            Some(true) => {}
            Some(false) => return false,
            None => return true,
        }
    }
    glob_parts.next().is_some()
}

/// Whether glob component `part` matches path component `name`, or `None`
/// when `part` doesn't compile on its own.
fn glob_component_matches(part: &str, name: &OsStr) -> Option<bool> {
    build_path_glob(part)
        .ok()
        .map(|glob| glob.compile_matcher().is_match(name))
}

/// Returns whether `glob` has a `{...}` group containing a `/`, skipping
/// backslash-escaped characters.
fn has_brace_group_with_separator(glob: &str) -> bool {
    let mut depth = 0usize;
    let mut chars = glob.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                chars.next();
            }
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '/' if depth > 0 => return true,
            _ => {}
        }
    }
    false
}

fn read_package_json(
    source: &dyn ManifestSource,
    path: &Path,
) -> Result<PackageJson, WorkspaceError> {
    parse_package_json(&read_manifest(source, path)?, path)
}

fn read_manifest(source: &dyn ManifestSource, path: &Path) -> Result<String, WorkspaceError> {
    source.read_to_string(path).map_err(|error| {
        WorkspaceError::Discovery(format!("failed to read {}: {error}", path.display()))
    })
}

fn parse_package_json(contents: &str, path: &Path) -> Result<PackageJson, WorkspaceError> {
    serde_json::from_str(contents).map_err(|error| {
        WorkspaceError::Discovery(format!("failed to parse {}: {error}", path.display()))
    })
}

fn build_globset(patterns: &[String]) -> Result<PathMatcher, WorkspaceError> {
    PathMatcher::new(patterns)
        .map_err(|error| WorkspaceError::Discovery(format!("invalid workspace glob: {error}")))
}

fn package_node_from_package_json(
    package_json: PackageJson,
    package_path: PathBuf,
) -> Result<PackageNode, WorkspaceError> {
    let name = package_json
        .name
        .ok_or_else(|| {
            WorkspaceError::Discovery(format!(
                "package.json at {} missing name field",
                package_path.display()
            ))
        })?
        .into();

    let scripts: HashSet<String> = package_json.scripts.into_keys().collect();

    Ok(PackageNode::new(name, package_path).with_scripts(scripts))
}

fn is_node_modules(path: &Path) -> bool {
    path.components().any(|component| match component {
        Component::Normal(name) => name == "node_modules",
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use tempfile::tempdir;

    use super::{WorkspaceDiscovery, YarnWorkspace};
    use crate::manifest_source::MemoryManifests;

    #[test]
    fn discovers_workspace_packages_from_array_glob() {
        let temp_dir = tempdir().expect("create temp dir");
        write_json(
            temp_dir.path().join("package.json"),
            r#"{
                "name": "root",
                "private": true,
                "workspaces": ["packages/*"]
            }"#,
        );
        write_package(
            temp_dir.path().join("packages/app/package.json"),
            "@repo/app",
        );
        write_package(
            temp_dir.path().join("packages/utils/package.json"),
            "@repo/utils",
        );
        write_package(
            temp_dir.path().join("packages/web/package.json"),
            "@repo/web",
        );

        let workspace = YarnWorkspace::new(temp_dir.path());
        let mut packages = workspace.discover().expect("discover packages");
        packages.sort_by(|left, right| left.name.as_str().cmp(right.name.as_str()));

        let discovered: Vec<_> = packages
            .into_iter()
            .map(|package| package.name.to_string())
            .collect();

        assert_eq!(
            discovered,
            vec!["@repo/app", "@repo/utils", "@repo/web", "root"]
        );
    }

    /// Discover packages and return sorted names.
    fn discover_sorted(temp_dir: &tempfile::TempDir) -> Vec<String> {
        let workspace = YarnWorkspace::new(temp_dir.path());
        let mut packages = workspace.discover().expect("discover packages");
        packages.sort_by(|left, right| left.name.as_str().cmp(right.name.as_str()));
        packages
            .into_iter()
            .map(|package| package.name.to_string())
            .collect()
    }

    /// Builds a workspace whose root declares `workspaces: <globs>`, writes each
    /// `(package.json path, name)` pair, and returns the discovered names sorted.
    fn discover_with_globs(globs: &str, packages: &[(&str, &str)]) -> Vec<String> {
        let temp_dir = tempdir().expect("create temp dir");
        write_json(
            temp_dir.path().join("package.json"),
            &format!(r#"{{"name": "root", "private": true, "workspaces": {globs}}}"#),
        );
        for (path, name) in packages {
            write_package(temp_dir.path().join(path), name);
        }
        discover_sorted(&temp_dir)
    }

    #[test]
    fn workspace_globs_select_only_matching_packages() {
        // `packages/*` matches one directory level, so a package nested inside
        // another package is not a workspace — the same rule yarn applies.
        let nested = discover_with_globs(
            r#"["packages/*"]"#,
            &[
                ("packages/app/package.json", "@repo/app"),
                ("packages/app/fixtures/inner/package.json", "@fixture/inner"),
            ],
        );
        assert_eq!(nested, vec!["@repo/app", "root"], "nested package");

        let negated = discover_with_globs(
            r#"["packages/*", "!packages/examples"]"#,
            &[
                ("packages/app/package.json", "@repo/app"),
                ("packages/examples/package.json", "@repo/examples"),
            ],
        );
        assert_eq!(negated, vec!["@repo/app", "root"], "negated glob");

        let node_modules = discover_with_globs(
            r#"["packages/*", "node_modules/*"]"#,
            &[
                ("packages/real/package.json", "@repo/real"),
                ("node_modules/stray/package.json", "stray"),
            ],
        );
        assert_eq!(node_modules, vec!["@repo/real", "root"], "node_modules");
    }

    /// Discovers a workspace whose single `@repo/app` package has the given
    /// `package.json`, returning that package node's declared scripts.
    fn app_scripts(app_json: &str) -> std::collections::HashSet<String> {
        let temp_dir = tempdir().expect("create temp dir");
        write_json(
            temp_dir.path().join("package.json"),
            r#"{
                "name": "root",
                "private": true,
                "workspaces": ["packages/*"]
            }"#,
        );
        write_json(temp_dir.path().join("packages/app/package.json"), app_json);

        YarnWorkspace::new(temp_dir.path())
            .discover()
            .expect("discover packages")
            .into_iter()
            .find(|package| package.name.as_str() == "@repo/app")
            .expect("app package discovered")
            .scripts
    }

    #[test]
    fn loads_declared_scripts_into_package_node() {
        let scripts = app_scripts(
            r#"{
                "name": "@repo/app",
                "scripts": { "build": "tsc", "test": "vitest" }
            }"#,
        );

        assert!(scripts.contains("build"));
        assert!(scripts.contains("test"));
        assert!(!scripts.contains("lint"));
    }

    #[test]
    fn package_without_scripts_field_has_empty_scripts() {
        let scripts = app_scripts(r#"{ "name": "@repo/app" }"#);
        assert!(scripts.is_empty());
    }

    /// Set up a workspace with the given root `package.json` content and a
    /// single child package `@repo/app`, then return sorted discovered names.
    fn discover_with_root(root_json: &str) -> Vec<String> {
        let temp_dir = tempdir().expect("create temp dir");
        write_json(temp_dir.path().join("package.json"), root_json);
        write_package(
            temp_dir.path().join("packages/app/package.json"),
            "@repo/app",
        );
        discover_sorted(&temp_dir)
    }

    #[test]
    fn includes_root_package_when_scripts_present() {
        assert_eq!(
            discover_with_root(
                r#"{
                    "name": "root", "private": true,
                    "scripts": { "build": "echo root" },
                    "workspaces": { "packages": ["packages/*"] }
                }"#,
            ),
            vec!["@repo/app", "root"]
        );
    }

    #[test]
    fn includes_root_package_even_when_scripts_missing() {
        assert_eq!(
            discover_with_root(
                r#"{
                    "name": "root", "private": true,
                    "workspaces": { "packages": ["packages/*"] }
                }"#,
            ),
            vec!["@repo/app", "root"]
        );
    }

    #[test]
    fn excludes_nameless_root_package() {
        assert_eq!(
            discover_with_root(
                r#"{
                    "private": true,
                    "workspaces": { "packages": ["packages/*"] }
                }"#,
            ),
            vec!["@repo/app"]
        );
    }

    #[test]
    fn discover_from_keeps_only_workspace_dirs_under_the_root() {
        // Only the root and `packages/app` have manifests in the source, so
        // reading any filtered-out directory would fail discovery.
        let source = MemoryManifests::new([
            (
                "/ws/package.json",
                r#"{"name":"root","workspaces":["packages/*"]}"#,
            ),
            ("/ws/packages/app/package.json", r#"{"name":"app"}"#),
        ]);
        let dirs = [
            "/ws",
            "/ws/packages/app",
            "/ws/tools/cli",
            "/ws/packages/app/nested",
            "/ws/packages/node_modules",
            "/ws/node_modules/packages/dep",
            "/elsewhere/packages/app",
        ]
        .map(PathBuf::from);

        let packages = YarnWorkspace::new("/ws")
            .discover_from(&source, dirs, [])
            .expect("discover from source");
        let found: Vec<_> = packages
            .iter()
            .map(|package| (package.name.as_str(), package.path.as_path()))
            .collect();

        assert_eq!(
            found,
            [
                ("root", Path::new("/ws")),
                ("app", Path::new("/ws/packages/app"))
            ]
        );
    }

    #[test]
    fn discover_from_errors_when_a_matched_manifest_is_missing() {
        let source = MemoryManifests::new([(
            "/ws/package.json",
            r#"{"name":"root","workspaces":["packages/*"]}"#,
        )]);

        let error = YarnWorkspace::new("/ws")
            .discover_from(&source, [PathBuf::from("/ws/packages/app")], [])
            .unwrap_err();

        assert!(error.to_string().contains("/ws/packages/app/package.json"));
    }

    #[test]
    fn discover_from_fails_on_an_opaque_dir_a_workspace_glob_can_reach() {
        let source = MemoryManifests::new([
            (
                "/ws/package.json",
                r#"{"name":"root","workspaces":["packages/*","vendor/*/packages/*","tools/**","!vendor/skip/packages/*"]}"#,
            ),
            ("/ws/packages/app/package.json", r#"{"name":"app"}"#),
        ]);
        let discover = |opaque: &str| {
            YarnWorkspace::new("/ws").discover_from(
                &source,
                [PathBuf::from("/ws/packages/app")],
                [PathBuf::from(opaque)],
            )
        };

        for reachable in [
            "/ws/packages/sub",
            "/ws/vendor/lib",
            "/ws/vendor/lib/packages",
            "/ws/vendor",
            "/ws/tools/a/b",
        ] {
            let error = discover(reachable).unwrap_err();
            assert!(
                error.to_string().contains(reachable),
                "{reachable}: {error}"
            );
        }
        for unreachable in [
            "/ws/other",
            "/ws/packages/app/nested",
            "/ws/vendor/lib/src",
            "/ws/vendor/lib/packages/x/deep",
            "/ws/node_modules/vendor",
            "/ws/tools/node_modules",
            "/ws/!vendor/skip",
            "/elsewhere/vendor/lib",
        ] {
            assert_eq!(discover(unreachable).unwrap().len(), 2, "{unreachable}");
        }
    }

    /// Globs whose reach can't be read off a fixed number of components:
    /// `**` anywhere, and a brace group spanning a `/`.
    #[test]
    fn discover_from_fails_on_opaque_dirs_under_double_star_and_brace_globs() {
        for (glob, opaque) in [
            ("vendor/**/packages/*", "/ws/vendor/lib"),
            ("vendor/**/packages/*", "/ws/vendor/lib/a/b/c"),
            ("**/packages/*", "/ws/vendor/lib/a/b"),
            ("{apps/*,vendor/*/pkgs/*}", "/ws/vendor/lib"),
        ] {
            let root = format!(r#"{{"name":"root","workspaces":["{glob}"]}}"#);
            let source = MemoryManifests::new([("/ws/package.json", root.as_str())]);
            let result =
                YarnWorkspace::new("/ws").discover_from(&source, [], [PathBuf::from(opaque)]);
            assert!(result.is_err(), "{glob} should reach {opaque}");
        }
    }

    #[test]
    fn glob_component_that_does_not_compile_could_match_below() {
        // `[a` is an unclosed class; later components would otherwise rule
        // `x/y` out.
        assert!(super::glob_could_match_below("[a/b/*", Path::new("x/y")));
        assert!(!super::glob_could_match_below("a/b/*", Path::new("x/y")));
    }

    /// A character class could be cut in two by splitting the glob on `/`,
    /// so any glob with one counts as reaching every opaque directory.
    #[test]
    fn discover_from_fails_on_opaque_dirs_under_char_class_globs() {
        for glob in ["packages[/]x/*", "vendor/[a-z]*/packages/*", "[!.]*/*"] {
            let root = format!(r#"{{"name":"root","workspaces":["{glob}"]}}"#);
            let source = MemoryManifests::new([("/ws/package.json", root.as_str())]);
            let result = YarnWorkspace::new("/ws").discover_from(
                &source,
                [],
                [PathBuf::from("/ws/other/lib")],
            );
            let error = result.expect_err("a char class glob should fail closed");
            assert!(
                error.to_string().contains("/ws/other/lib"),
                "{glob}: {error}"
            );
        }
    }

    #[test]
    fn char_class_is_detected() {
        for (glob, has_class) in [
            ("packages/[a-z]*", true),
            ("[!.]*", true),
            (r"packages/\[a\]", false),
            ("packages/*", false),
        ] {
            assert_eq!(super::has_char_class(glob), has_class, "{glob}");
        }
    }

    /// An opaque directory is skipped only when negations cover it and
    /// everything below it.
    #[test]
    fn negations_that_exclude_a_whole_subtree_skip_opaque_dirs() {
        let discover = |globs: &str, opaque: &str| {
            let root = format!(r#"{{"name":"root","workspaces":[{globs}]}}"#);
            let source = MemoryManifests::new([("/ws/package.json", root.as_str())]);
            YarnWorkspace::new("/ws").discover_from(&source, [], [PathBuf::from(opaque)])
        };

        for (globs, opaque) in [
            (r#""vendor/*/packages/*","!vendor/**""#, "/ws/vendor/lib"),
            // `vendor` itself isn't a workspace candidate, and `!vendor/**`
            // covers everything below it.
            (r#""vendor/*/packages/*","!vendor/**""#, "/ws/vendor"),
            (
                r#""vendor/*/packages/*","!vendor/*/**""#,
                "/ws/vendor/lib/packages",
            ),
            (
                r#""packages/**","!packages/sub","!packages/sub/**""#,
                "/ws/packages/sub",
            ),
            (
                r#""!packages/sub/**","packages/*","!packages/sub""#,
                "/ws/packages/sub",
            ),
            (r#""packages/*","!**""#, "/ws/packages/sub"),
        ] {
            assert!(
                discover(globs, opaque).is_ok(),
                "[{globs}] should exclude {opaque}"
            );
        }
        for (globs, opaque) in [
            // `packages/sub` itself is still a workspace candidate.
            (r#""packages/*","!packages/sub/**""#, "/ws/packages/sub"),
            // Excluding `packages/sub` doesn't exclude what's below it.
            (r#""packages/**","!packages/sub""#, "/ws/packages/sub"),
            // Only some of `vendor/lib`'s contents are excluded.
            (r#""vendor/**","!vendor/lib/a/**""#, "/ws/vendor/lib"),
            (
                r#""vendor/*/packages/*","!vendor/other/**""#,
                "/ws/vendor/lib",
            ),
        ] {
            assert!(
                discover(globs, opaque).is_err(),
                "[{globs}] should not exclude {opaque}"
            );
        }
    }

    #[test]
    fn brace_group_with_separator_is_detected() {
        for (glob, spans) in [
            ("{apps/*,vendor/*/pkgs/*}", true),
            ("packages/{a,b/c}", true),
            ("packages/{a,b}/*", false),
            (r"packages/\{a/b\}", false),
            ("vendor/*/packages/*", false),
        ] {
            assert_eq!(super::has_brace_group_with_separator(glob), spans, "{glob}");
        }
    }

    fn write_package(path: impl AsRef<Path>, name: &str) {
        write_json(
            path,
            &format!(
                r#"{{
                    "name": "{name}",
                    "scripts": {{ "build": "echo build" }}
                }}"#
            ),
        );
    }

    fn write_json(path: impl AsRef<Path>, contents: &str) {
        let path = path.as_ref();
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dir");
        fs::write(path, contents).expect("write json");
    }
}
