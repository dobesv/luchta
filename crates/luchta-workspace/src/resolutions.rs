//! Root `resolutions` entries that redirect a dependency to a local workspace.
//!
//! Yarn applies root `resolutions` before resolving a descriptor, so a
//! workspace (or a third-party package it installs) can end up linked to a
//! local workspace without naming it anywhere in its own manifest:
//!
//! ```json
//! { "resolutions": { "other-pkg": "workspace:packages/fork" } }
//! ```
//!
//! Direct dependencies are matched against these redirects from manifests
//! alone. Redirects that apply to a third-party package's dependencies need
//! the resolved external graph, which `lockfile_redirects` walks.

use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher};
use luchta_lockfiles::Lockfile;
use luchta_types::PackageName;

mod lockfile_facts;
mod root_manifest;

pub use lockfile_facts::CurrentLockfile;
use root_manifest::{Dialect, RootManifest};

use crate::{
    dependency_spec::{normalize_path, split_descriptor, WorkspaceTargets},
    yarn_classic, ManifestSource,
};

/// One root `resolutions` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Redirect {
    /// Package whose dependency is overridden (`parent/name` form).
    parent: Option<ParentSelector>,
    /// Overridden dependency name.
    name: String,
    /// Declared range the override is limited to (`name@range` form).
    range: Option<String>,
    /// Replacement specifier as written in the manifest.
    replacement: String,
    /// Workspace the replacement names, going by manifests alone.
    named_target: Option<PackageName>,
    /// Workspace the replacement resolves to, or `None` when it replaces the
    /// dependency with an outside package. Differs from `named_target` when
    /// the lockfile shows an `npm:` alias came from the registry.
    target: Option<PackageName>,
}

/// The `parent[@reference]` half of a `parent/name` pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParentSelector {
    name: String,
    /// Yarn compares this with the parent's resolved locator, so
    /// `ext@1.0.0/leaf` applies under `ext@npm:1.0.0` only, and a semver range
    /// such as `ext@^1/leaf` matches no installed version at all.
    reference: Option<String>,
    /// Yarn 1 minimatches the pattern against the request path, so `name`
    /// is a glob there (`**/app*/leaf`); Berry compares it literally.
    glob: Option<ParentGlob>,
}

/// A Yarn 1 parent segment compiled as a glob, matched against as many
/// trailing segments of the parent's name as it has.
#[derive(Debug, Clone)]
struct ParentGlob {
    matcher: GlobMatcher,
    segments: usize,
}

impl PartialEq for ParentGlob {
    fn eq(&self, other: &Self) -> bool {
        self.matcher.glob() == other.matcher.glob()
    }
}

impl Eq for ParentGlob {}

impl ParentGlob {
    /// Compiles `pattern` with minimatch's defaults that matter for package
    /// names: `*` and `?` stop at `/`, braces expand. `None` for a pattern
    /// globset can't read, which then compares literally.
    fn new(pattern: &str) -> Option<Self> {
        let glob = GlobBuilder::new(pattern)
            .literal_separator(true)
            .build()
            .ok()?;
        Some(Self {
            matcher: glob.compile_matcher(),
            segments: pattern.split('/').count(),
        })
    }

    /// `**/<glob>/name` matches when the request path's segments just
    /// before `name` match the glob. Those are the parent's own name, so
    /// `**/ext/leaf` also applies under `@s/ext`. A glob longer than the
    /// parent's name would reach into its ancestors, which aren't tracked
    /// here, so it doesn't match.
    fn matches(&self, parent_name: &str) -> bool {
        let segments: Vec<&str> = parent_name.split('/').collect();
        segments
            .len()
            .checked_sub(self.segments)
            .is_some_and(|start| self.matcher.is_match(segments[start..].join("/")))
    }
}

/// Package whose dependency a redirect is checked against: its name and the
/// reference it resolved to (`npm:1.0.0`, `workspace:packages/app`), when
/// known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Parent<'a> {
    pub(crate) name: &'a str,
    pub(crate) reference: Option<&'a str>,
}

impl<'a> Parent<'a> {
    /// Splits a `name@reference` locator such as `ext@npm:1.0.0`.
    pub(crate) fn from_locator(locator: &'a str) -> Self {
        let (name, reference) = split_descriptor(locator);
        Self { name, reference }
    }
}

/// What the first matching `resolutions` entry does to a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Override<'a> {
    /// The dependency installs this workspace.
    Workspace(&'a PackageName),
    /// The directory is a workspace, but Yarn installs it under a portal
    /// locator whose dependency resolutions can differ from the workspace's.
    WorkspacePortal(&'a PackageName, &'a str),
    /// The dependency installs this replacement specifier instead, which
    /// resolves outside the workspace.
    External(&'a str),
}

/// Root `resolutions` entries in manifest order.
///
/// Every entry is kept, including ones that replace a dependency with an
/// outside package: Yarn applies the first entry that matches, so those
/// still shadow later, broader entries that point at a workspace.
#[derive(Debug, Default, Clone)]
pub(crate) struct Redirects {
    redirects: Vec<Redirect>,
    /// Workspace root, for the `workspace:<path>` reference of a workspace
    /// parent.
    root: Option<PathBuf>,
    /// The root manifest's `name`, which parent-scoped entries use to target
    /// the root when it isn't a graph node.
    root_name: Option<String>,
    /// The root manifest's `packageManager`.
    package_manager: Option<String>,
    /// The Yarn whose rules the entries were parsed by.
    dialect: Dialect,
    /// Whether the caller supplied the lockfile, so that its parsed format
    /// was consulted for `dialect` rather than the start of `yarn.lock`.
    lockfile_supplied: bool,
}

/// The ident Berry gives a root manifest without a `name`:
/// `root-workspace-` plus the first six hex digits of the SHA-512 of its
/// relative cwd, which for the root is always `.` (`Workspace.ts`).
const UNNAMED_ROOT_IDENT: &str = "root-workspace-0b6124";

impl Redirects {
    /// Reads every root manifest `resolutions` entry in declaration order,
    /// recording for each the workspace in `targets` it redirects to, or
    /// `None` when it replaces the dependency with an outside package.
    ///
    /// Entries with unparsable patterns or non-string values are skipped, as
    /// Yarn Berry does: it warns (YN0057) and installs without them, so the
    /// graph still matches what was installed. `root_manifest` is the root
    /// `package.json`'s text. A missing or unreadable manifest yields no
    /// entries: discovery already reports a broken root manifest. `lockfile`
    /// is one the caller supplied in place of the root `yarn.lock`; its format
    /// picks the Yarn dialect when `packageManager` doesn't. Without one, the
    /// start of `yarn.lock` is read from `source`.
    pub(crate) fn read(
        targets: &WorkspaceTargets,
        root_manifest: Option<&str>,
        lockfile: Option<&dyn Lockfile>,
        source: &dyn ManifestSource,
    ) -> Self {
        let Some(root) = targets.root() else {
            return Self::default();
        };
        let manifest = root_manifest
            .and_then(|contents| serde_json::from_str::<RootManifest>(contents).ok())
            .unwrap_or_default();
        let dialect = Dialect::detect(
            root,
            manifest.package_manager.as_deref(),
            lockfile.map(|lockfile| lockfile.format()),
            source,
        );
        let mut redirects = Self::from_entries(
            targets,
            root,
            dialect,
            manifest
                .resolutions
                .0
                .iter()
                .map(|(pattern, value)| (pattern.as_str(), value.as_str())),
        );
        redirects.root_name = manifest.name;
        redirects.package_manager = manifest.package_manager;
        redirects.lockfile_supplied = lockfile.is_some();
        redirects
    }

    fn from_entries<'a>(
        targets: &WorkspaceTargets,
        root: &Path,
        dialect: Dialect,
        entries: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Self {
        let redirects = entries
            .into_iter()
            .filter_map(|(pattern, replacement)| {
                // Yarn 1 drops values it can't resolve (`latest`,
                // `workspace:`) with a warning; the dependency installs as
                // declared.
                if dialect == Dialect::Classic
                    && !yarn_classic::accepts_resolution_value(replacement)
                {
                    return None;
                }
                let (parent, name, range) = parse_pattern(pattern, dialect)?;
                let target = targets.replacement_target(root, &name, replacement);
                Some(Redirect {
                    parent,
                    name,
                    range,
                    replacement: replacement.to_string(),
                    named_target: target.clone(),
                    target,
                })
            })
            .collect();
        Self {
            redirects,
            root: Some(root.to_path_buf()),
            root_name: None,
            package_manager: None,
            lockfile_supplied: false,
            dialect,
        }
    }

    /// Returns whether any entry redirects to a workspace. Without one the
    /// lockfile has nothing to add.
    pub(crate) fn has_workspace_targets(&self) -> bool {
        self.redirects
            .iter()
            .any(|redirect| redirect.target.is_some())
    }

    /// Returns what the first entry, in manifest order, that overrides
    /// dependency `name@range` declared by `parent` does to it, or `None`
    /// when no entry applies.
    pub(crate) fn target_for(
        &self,
        parent: Parent<'_>,
        name: &str,
        range: &str,
    ) -> Option<Override<'_>> {
        self.redirects
            .iter()
            .find(|redirect| redirect.matches(parent, name, range))
            .map(|redirect| match &redirect.target {
                Some(target) if redirect.replacement.starts_with("portal:") => {
                    Override::WorkspacePortal(target, &redirect.replacement)
                }
                Some(target) => Override::Workspace(target),
                None => Override::External(&redirect.replacement),
            })
    }

    /// The ident Yarn gives the root workspace: its manifest `name`, or
    /// Berry's generated `root-workspace-0b6124` without one.
    pub(crate) fn root_ident(&self) -> &str {
        self.root_name.as_deref().unwrap_or(UNNAMED_ROOT_IDENT)
    }

    /// Whether `path` is the workspace root these redirects were read from.
    pub(crate) fn root_is(&self, path: &Path) -> bool {
        self.root
            .as_deref()
            .is_some_and(|root| normalize_path(root) == normalize_path(path))
    }

    /// Like [`Redirects::target_for`] for a dependency the workspace at
    /// `path` declares in its manifest. Yarn identifies a workspace parent by
    /// its `workspace:<path>` locator.
    pub(crate) fn target_for_workspace(
        &self,
        workspace_name: &str,
        path: &Path,
        name: &str,
        range: &str,
    ) -> Option<Override<'_>> {
        let reference = self
            .root
            .as_deref()
            .map(|root| format!("workspace:{}", workspace_relative_path(root, path)));
        let parent = Parent {
            name: workspace_name,
            reference: reference.as_deref(),
        };
        self.target_for(parent, name, range)
    }
}

impl Redirect {
    fn matches(&self, parent: Parent<'_>, name: &str, range: &str) -> bool {
        self.name == name
            && self
                .parent
                .as_ref()
                .is_none_or(|wanted| wanted.matches(parent))
            && self
                .range
                .as_deref()
                .is_none_or(|wanted| ranges_match(wanted, range))
    }
}

impl ParentSelector {
    fn matches(&self, parent: Parent<'_>) -> bool {
        let name_matches = match &self.glob {
            Some(glob) => glob.matches(parent.name),
            None => self.name == parent.name,
        };
        name_matches
            && self.reference.as_deref().is_none_or(|wanted| {
                parent
                    .reference
                    .is_some_and(|actual| ranges_match(wanted, actual))
            })
    }
}

/// Compares two ranges or references as Yarn does: exactly after
/// normalizing, so `^1` doesn't match `1.0.0`. Normalizing adds `npm:` to
/// bare semver ranges and tags, which lockfiles keep and manifests and
/// `resolutions` patterns don't.
pub(crate) fn ranges_match(pattern_range: &str, declared_range: &str) -> bool {
    pattern_range.strip_prefix("npm:").unwrap_or(pattern_range)
        == declared_range
            .strip_prefix("npm:")
            .unwrap_or(declared_range)
}

/// Parsed `[**/][parent[@reference]/]name[@range]` pattern.
type Pattern = (Option<ParentSelector>, String, Option<String>);

/// Parses `[**/][parent[@reference]/]name[@range]` into parent, name and
/// range. Deeper paths (`a/b/c`) are rejected, as Yarn Berry rejects them.
/// A leading `**/` is accepted for Yarn 1, which reads `**/name` as `name`
/// at any depth; Yarn Berry ignores such entries (YN0057), so they must not
/// shadow later ones there. In the Classic dialect this parser drops any
/// pattern with a range or parent reference, which Yarn 1 never matches, and
/// `parent/name` without `**/`, which Yarn 1 never matches for a workspace
/// parent (it can only under root manifest dependencies, which the graph
/// doesn't walk for Yarn 1).
fn parse_pattern(pattern: &str, dialect: Dialect) -> Option<Pattern> {
    let (pattern, glob) = match (pattern.strip_prefix("**/"), dialect) {
        (Some(_), Dialect::Berry) => return None,
        (stripped, _) => (stripped.unwrap_or(pattern), stripped.is_some()),
    };
    let (first, rest) = take_descriptor(pattern)?;
    let (parent, descriptor) = match rest {
        None => (None, first),
        Some(rest) => {
            let (second, tail) = take_descriptor(rest)?;
            if tail.is_some() {
                return None;
            }
            let (name, reference) = split_descriptor(first);
            let parent = ParentSelector {
                name: name.to_string(),
                reference: reference.map(str::to_string),
                glob: (dialect == Dialect::Classic)
                    .then(|| ParentGlob::new(name))
                    .flatten(),
            };
            (Some(parent), second)
        }
    };
    let (name, range) = split_descriptor(descriptor);
    // Yarn 1 keys an entry by its last path segment as written, so
    // `leaf@^1` is a package literally named `leaf@^1` and never matches
    // (`ResolutionMap.parsePatternInfo`). Its parent segments are matched
    // against package names, which carry no range either. It minimatches
    // `parent/name` against the whole request path, which for a workspace
    // dependency starts with the virtual `workspace-aggregator-<uuid>`, so
    // only `**/parent/name` reaches one (checked with 1.22.22). The rest
    // match only under root manifest dependencies, which the graph never
    // walks for Yarn 1.
    if dialect == Dialect::Classic
        && (range.is_some()
            || parent
                .as_ref()
                .is_some_and(|p| !glob || p.reference.is_some()))
    {
        return None;
    }
    Some((parent, name.to_string(), range.map(str::to_string)))
}

/// Takes one descriptor off the front of a pattern, returning it and whatever
/// follows the `/` that ends it. A scoped name spans one `/` of its own.
fn take_descriptor(pattern: &str) -> Option<(&str, Option<&str>)> {
    let skip = if pattern.starts_with('@') {
        pattern.find('/')? + 1
    } else {
        0
    };
    match pattern[skip..].find('/') {
        Some(offset) => {
            let end = skip + offset;
            Some((&pattern[..end], Some(&pattern[end + 1..])))
        }
        None => Some((pattern, None)),
    }
}

/// Returns `path` relative to `root` with `/` separators, as Yarn writes
/// workspace locators (`.` for the root itself).
pub(crate) fn workspace_relative_path(root: &Path, path: &Path) -> String {
    let normalized = normalize_path(path);
    let relative = normalized.strip_prefix(root).unwrap_or(&normalized);
    let joined = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_pattern, Dialect, Parent, ParentGlob, ParentSelector, Pattern};

    fn parsed(pattern: &str) -> Pattern {
        parse_pattern(pattern, Dialect::Berry).expect("pattern parses")
    }

    fn parent(name: &str, reference: Option<&str>) -> Option<ParentSelector> {
        Some(ParentSelector {
            name: name.into(),
            reference: reference.map(Into::into),
            glob: None,
        })
    }

    fn classic_parent(name: &str) -> Option<ParentSelector> {
        Some(ParentSelector {
            name: name.into(),
            reference: None,
            glob: ParentGlob::new(name),
        })
    }

    #[test]
    fn parses_resolution_patterns() {
        assert_eq!(parsed("other"), (None, "other".into(), None));
        assert_eq!(
            parse_pattern("**/other", Dialect::Classic),
            Some((None, "other".into(), None))
        );
        assert_eq!(
            parsed("@scope/other@^1.0.0"),
            (None, "@scope/other".into(), Some("^1.0.0".into()))
        );
        assert_eq!(
            parsed("ext/other"),
            (parent("ext", None), "other".into(), None)
        );
        assert_eq!(
            parsed("@s/ext@1.0.0/@t/other@2"),
            (
                parent("@s/ext", Some("1.0.0")),
                "@t/other".into(),
                Some("2".into())
            )
        );
        assert_eq!(parse_pattern("a/b/c", Dialect::Classic), None);
    }

    /// Yarn 1 reads `leaf@^1` as a package literally named so, which no
    /// dependency matches; only bare names apply there.
    #[test]
    fn classic_ignores_range_selectors() {
        for pattern in ["leaf@^1", "**/leaf@^1", "ext@1.0.0/leaf", "ext/leaf@^1"] {
            assert_eq!(parse_pattern(pattern, Dialect::Classic), None, "{pattern}");
        }
        assert_eq!(
            parse_pattern("**/ext/leaf", Dialect::Classic),
            Some((classic_parent("ext"), "leaf".into(), None))
        );
        assert_eq!(
            parse_pattern("leaf@^1", Dialect::Berry),
            Some((None, "leaf".into(), Some("^1".into())))
        );
    }

    /// Yarn 1 matches `parent/name` against the full request path, which for
    /// a workspace starts with its virtual aggregator package, so only the
    /// `**/` form applies. Berry matches `parent/name` wherever the parent is.
    #[test]
    fn classic_ignores_parent_selectors_without_glob() {
        assert_eq!(parse_pattern("ext/leaf", Dialect::Classic), None);
        assert_eq!(parse_pattern("@s/ext/@t/leaf", Dialect::Classic), None);
        assert_eq!(
            parse_pattern("**/@s/ext/@t/leaf", Dialect::Classic),
            Some((classic_parent("@s/ext"), "@t/leaf".into(), None))
        );
        assert_eq!(
            parse_pattern("ext/leaf", Dialect::Berry),
            Some((parent("ext", None), "leaf".into(), None))
        );
    }

    /// Yarn Berry drops `**/` entries with YN0057, so a later plain entry for
    /// the same name applies; Yarn 1 keeps them.
    #[test]
    fn berry_rejects_glob_patterns() {
        assert_eq!(parse_pattern("**/other", Dialect::Berry), None);
        assert_eq!(
            parse_pattern("other", Dialect::Berry),
            Some((None, "other".into(), None))
        );
    }

    /// Yarn 1 minimatches `**/<parent>/name` against the request path, so
    /// the parent segment is a glob (checked with 1.22.22: `**/app*/has-flag`,
    /// `**/a?p/has-flag` and `**/{app,x}/has-flag` all apply under `app`).
    #[test]
    fn classic_parent_segment_is_a_glob() {
        let selector = |pattern: &str| {
            parse_pattern(pattern, Dialect::Classic)
                .and_then(|(parent, _, _)| parent)
                .expect("parent selector")
        };
        let app = Parent::from_locator("app@workspace:packages/app");
        for pattern in [
            "**/app*/leaf",
            "**/a?p/leaf",
            "**/{app,x}/leaf",
            "**/*/leaf",
            "**/app/leaf",
        ] {
            assert!(selector(pattern).matches(app), "{pattern}");
        }
        assert!(!selector("**/lib*/leaf").matches(app));
        // `**` absorbs the scope, so a one-segment glob sees the last part.
        let scoped = Parent::from_locator("@s/ext@npm:1.0.0");
        assert!(selector("**/@s/*/leaf").matches(scoped));
        assert!(selector("**/ext/leaf").matches(scoped));
        assert!(!selector("**/@s/*/leaf").matches(app));
        // Berry compares the parent literally.
        let berry = parse_pattern("app*/leaf", Dialect::Berry)
            .and_then(|(parent, _, _)| parent)
            .expect("parent selector");
        assert!(!berry.matches(app));
        // Without `**/` the aggregator prefix keeps a workspace from matching.
        assert_eq!(parse_pattern("app*/leaf", Dialect::Classic), None);
        assert_eq!(parse_pattern("app/leaf", Dialect::Classic), None);
    }

    #[test]
    fn parent_reference_must_equal_resolved_reference() {
        let selector = |reference| parent("ext", reference).expect("selector");
        let ext_1 = Parent::from_locator("ext@npm:1.0.0");
        assert_eq!(ext_1.name, "ext");
        assert_eq!(ext_1.reference, Some("npm:1.0.0"));

        assert!(selector(None).matches(ext_1));
        assert!(selector(Some("1.0.0")).matches(ext_1));
        assert!(selector(Some("npm:1.0.0")).matches(ext_1));
        assert!(!selector(Some("2.0.0")).matches(ext_1));
        // Yarn compares references exactly: a range matches no locator.
        assert!(!selector(Some("^1")).matches(ext_1));
        assert!(!selector(Some("1.0.0")).matches(Parent {
            name: "ext",
            reference: None,
        }));
        assert!(!selector(None).matches(Parent::from_locator("other@npm:1.0.0")));
    }
}
