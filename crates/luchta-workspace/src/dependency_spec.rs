//! Maps dependency declarations to the workspace package they install.
//!
//! A manifest key usually names the package it installs, but Yarn also lets a
//! key differ from the installed package: `"upstream": "npm:@example/fork@1.0.0"`
//! installs `@example/fork` under the name `upstream`, and
//! `"fork": "workspace:packages/fork"` installs whichever workspace lives at
//! that path. With transparent workspaces (Yarn's default) both resolve to the
//! local workspace, so the package graph has to follow the specifier as well as
//! the key.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use luchta_types::{PackageName, ROOT_PACKAGE_NAME};

/// Returns the package name an `npm:` alias installs, such as `@example/fork`
/// for `npm:@example/fork@1.0.0` or `left-pad` for `npm:left-pad`.
///
/// Returns `None` for other protocols and for `npm:<range>`. A bare unscoped
/// word (`npm:left-pad`) comes back too, though Yarn may read it as a dist-tag;
/// [`explicit_npm_alias_target`] leaves those out.
pub fn npm_alias_target(spec: &str) -> Option<&str> {
    parse_npm_alias(spec).map(|alias| alias.name)
}

/// Returns the package an `npm:` alias installs when the specifier can only
/// be an alias: a scoped name (`npm:@scope/pkg`) or a name with a range
/// (`npm:pkg@^1`). Such a specifier installs that package whatever the key
/// says.
pub fn explicit_npm_alias_target(spec: &str) -> Option<&str> {
    parse_npm_alias(spec)
        .filter(|alias| alias.explicit)
        .map(|alias| alias.name)
}

/// Package name an `npm:` specifier aliases.
struct NpmAlias<'a> {
    name: &'a str,
    /// Whether the specifier can only be an alias (scoped or `name@range`),
    /// as opposed to a bare word Yarn may read as a dist-tag.
    explicit: bool,
}

/// Parses `npm:<name>[@range]`. A `name@range` pair is always a name, even
/// one that starts like a version (`npm:7zip-bin@^5`); only a lone word is
/// checked against range syntax, so `npm:^1.0.0` stays a plain range.
fn parse_npm_alias(spec: &str) -> Option<NpmAlias<'_>> {
    let rest = spec.strip_prefix("npm:")?;
    let (name, range) = split_descriptor(rest);
    if name.is_empty() {
        return None;
    }
    if range.is_some() || name.starts_with('@') {
        return Some(NpmAlias {
            name,
            explicit: true,
        });
    }
    (!looks_like_range(name)).then_some(NpmAlias {
        name,
        explicit: false,
    })
}

/// Splits `name@range` into its name and optional range. The search for `@`
/// starts after the first byte so a scoped name's leading `@` stays in the name.
pub(crate) fn split_descriptor(descriptor: &str) -> (&str, Option<&str>) {
    match descriptor.get(1..).and_then(|rest| rest.find('@')) {
        Some(offset) => (&descriptor[..=offset], Some(&descriptor[offset + 2..])),
        None => (descriptor, None),
    }
}

/// Lookup tables for the workspace packages a dependency may resolve to.
#[derive(Debug, Default)]
pub(crate) struct WorkspaceTargets {
    names: HashSet<PackageName>,
    paths: HashMap<PathBuf, PackageName>,
    root: Option<PathBuf>,
}

impl WorkspaceTargets {
    /// Indexes workspaces by name and normalized path. `root` anchors
    /// `workspace:<path>` specifiers, which Yarn reads relative to the project
    /// root.
    pub(crate) fn new<'a>(
        packages: impl IntoIterator<Item = (&'a PackageName, &'a Path)>,
        root: Option<&Path>,
    ) -> Self {
        let mut targets = Self {
            root: root.map(normalize_path),
            ..Self::default()
        };
        for (name, path) in packages {
            targets.names.insert(name.clone());
            targets.paths.insert(normalize_path(path), name.clone());
        }
        targets
    }

    /// Also resolves paths that name the workspace root when it isn't among
    /// the packages because its manifest has no `name`. It comes back as
    /// [`ROOT_PACKAGE_NAME`], which isn't a graph node, so graph construction
    /// must not use these targets for edges.
    pub(crate) fn with_unnamed_root(mut self) -> Self {
        if let Some(root) = &self.root {
            self.paths
                .entry(root.clone())
                .or_insert_with(|| ROOT_PACKAGE_NAME.into());
        }
        self
    }

    /// Returns the workspace in the directory `path`. That is
    /// [`ROOT_PACKAGE_NAME`] for a root without a `name`.
    pub(crate) fn name_at(&self, path: &Path) -> Option<&PackageName> {
        self.paths.get(&normalize_path(path))
    }

    /// Returns the workspace root used for root-relative paths, if known.
    pub(crate) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Returns the workspace a dependency declared in the package at
    /// `base_dir` installs.
    ///
    /// An explicit alias (`npm:<name>[@range]`, `workspace:<name>`,
    /// `workspace:<path>` or `portal:<path>`) decides on its own, so `"@example/a":
    /// "npm:lodash@4"` installs lodash and adds no edge even when
    /// `@example/a` is a workspace. Any other specifier, including
    /// `workspace:*` and plain ranges, installs the package the key names.
    pub(crate) fn dependency_target(
        &self,
        base_dir: &Path,
        key: &str,
        spec: &str,
    ) -> Option<PackageName> {
        match self.classify(base_dir, spec) {
            SpecTarget::Alias(target) => target,
            SpecTarget::Key => self.known_name(key),
        }
    }

    /// Returns the workspace an aliasing specifier (`npm:<name>[@range]`,
    /// `workspace:<path>`, `portal:<path>` or pnpm's `workspace:<name>@<range>`) points at.
    pub(crate) fn alias_target(&self, base_dir: &Path, spec: &str) -> Option<PackageName> {
        match self.classify(base_dir, spec) {
            SpecTarget::Alias(target) => target,
            SpecTarget::Key => None,
        }
    }

    /// Returns the workspace a root `resolutions` replacement for `name`
    /// installs. `workspace:*`-style ranges read as if `name` declared them;
    /// any other non-alias replacement (a version, `file:`, `patch:`) is
    /// treated as an outside package.
    pub(crate) fn replacement_target(
        &self,
        root: &Path,
        name: &str,
        replacement: &str,
    ) -> Option<PackageName> {
        if replacement.starts_with("workspace:") {
            self.dependency_target(root, name, replacement)
        } else {
            self.alias_target(root, replacement)
        }
    }

    /// Decides whether `spec` names its own target package or leaves that to
    /// the dependency key.
    fn classify(&self, base_dir: &Path, spec: &str) -> SpecTarget {
        if spec.starts_with("npm:") {
            return self.classify_npm(spec);
        }
        if let Some(relative) = spec.strip_prefix("portal:") {
            // Yarn binds portals to the declaring locator. Unlike workspace
            // paths, member portals must never fall back to the project root.
            return SpecTarget::Alias(self.portal_target(base_dir, relative));
        }
        let Some(rest) = spec
            .strip_prefix("workspace:")
            .filter(|rest| !rest.is_empty())
        else {
            return SpecTarget::Key;
        };
        // Look the text up as a workspace name or path before deciding it is
        // a range, so `7zip-bin` or a `1/fork` directory still resolve.
        let (name, _range) = split_descriptor(rest);
        match self
            .known_name(name)
            .or_else(|| self.path_target(base_dir, rest))
        {
            Some(target) => SpecTarget::Alias(Some(target)),
            None if looks_like_range(rest) => SpecTarget::Key,
            None => SpecTarget::Alias(None),
        }
    }

    /// Yarn splits `source#selector::bindings` before decoding the selector.
    /// Encoded delimiters belong to the pathname, not to the range grammar.
    fn portal_target(&self, base_dir: &Path, range: &str) -> Option<PackageName> {
        let (path, bindings) = range
            .split_once("::")
            .map_or((range, None), |(path, bindings)| (path, Some(bindings)));
        let selector = path.split_once('#').map_or(path, |(_, selector)| selector);
        let selector = percent_encoding::percent_decode_str(selector)
            .decode_utf8()
            .ok()?;
        let base = if Path::new(selector.as_ref()).is_absolute() {
            base_dir.to_path_buf()
        } else if let Some(bindings) = bindings {
            self.portal_binding_base(base_dir, bindings)?
        } else {
            base_dir.to_path_buf()
        };
        self.paths
            .get(&normalize_path(&base.join(selector.as_ref())))
            .cloned()
    }

    /// Pre-bound descriptors aren't rebound by Yarn. Only workspace locators
    /// have a local anchor we can establish without fetching another package.
    fn portal_binding_base(&self, base_dir: &Path, bindings: &str) -> Option<PathBuf> {
        let mut locator = None;
        for binding in bindings.split('&') {
            let (key, value) = binding.split_once('=').unwrap_or((binding, ""));
            let key = key.replace('+', " ");
            if percent_encoding::percent_decode_str(&key).decode_utf8_lossy() == "locator" {
                if locator.is_some() {
                    return None;
                }
                let value = value.replace('+', " ");
                locator = Some(
                    percent_encoding::percent_decode_str(&value)
                        .decode_utf8()
                        .ok()?
                        .into_owned(),
                );
            }
        }
        let locator = locator?;
        let (_, reference) = split_descriptor(&locator);
        let relative = reference?.strip_prefix("workspace:")?;
        let root = self.root()?;
        let base = normalize_path(&root.join(relative));
        (base == root || base == normalize_path(base_dir) || self.paths.contains_key(&base))
            .then_some(base)
    }

    /// `npm:<range>` and `npm:<tag>` keep the key's package; `npm:<name>@<range>`
    /// and `npm:@scope/name` name a different one. A bare unscoped word is a
    /// dist-tag to Yarn, unless it names a workspace.
    fn classify_npm(&self, spec: &str) -> SpecTarget {
        let Some(alias) = parse_npm_alias(spec) else {
            return SpecTarget::Key;
        };
        match self.known_name(alias.name) {
            Some(target) => SpecTarget::Alias(Some(target)),
            None if alias.explicit => SpecTarget::Alias(None),
            None => SpecTarget::Key,
        }
    }

    fn known_name(&self, name: &str) -> Option<PackageName> {
        let name = PackageName::from(name);
        self.names.contains(&name).then_some(name)
    }

    /// Looks `relative` up against the project root first, then against the
    /// declaring package's directory for `./` and `../` forms.
    fn path_target(&self, base_dir: &Path, relative: &str) -> Option<PackageName> {
        self.root
            .iter()
            .map(PathBuf::as_path)
            .chain(std::iter::once(base_dir))
            .find_map(|base| self.paths.get(&normalize_path(&base.join(relative))))
            .cloned()
    }
}

/// What a dependency specifier says about the package it installs.
enum SpecTarget {
    /// The specifier names its own package: the workspace it resolves to, or
    /// `None` for a package outside the workspace.
    Alias(Option<PackageName>),
    /// The specifier is a range or protocol for the package the key names.
    Key,
}

/// Returns whether `text` is a semver range or Yarn's `workspace:` shorthands
/// (`*`, `^`, `~`) rather than a package name or path. Text starting with `v`
/// is checked by [`is_v_version_range`], so names like `v8-compile-cache`
/// stay names.
fn looks_like_range(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        None => true,
        Some(first) if first.is_ascii_digit() || "^~<>=*".contains(first) => true,
        Some('v') => is_v_version_range(chars.as_str()),
        Some(_) => false,
    }
}

/// Returns whether `rest` (the text after a leading `v`) continues a semver
/// range: a version core such as `1`, `1.2.x` or `1.0.0`, then nothing, a
/// space or comparator (`v1.0.0 || v2.0.0`), or a prerelease/build suffix on
/// a full `major.minor.patch` core (`v1.0.0-alpha.1`, `v1.0.0+build`). The
/// last rule keeps `v8-compile-cache`, whose core is just `8`, a name.
fn is_v_version_range(rest: &str) -> bool {
    /// `major.minor.patch`: the only core a prerelease or build suffix follows.
    const FULL_VERSION_PARTS: usize = 3;

    let core_len = rest
        .find(|c: char| !(c.is_ascii_digit() || ".xX*".contains(c)))
        .unwrap_or(rest.len());
    let (core, tail) = rest.split_at(core_len);
    if !core.starts_with(|c: char| c.is_ascii_digit()) {
        return false;
    }
    match tail.chars().next() {
        None => true,
        Some('-' | '+') => core.split('.').count() == FULL_VERSION_PARTS,
        Some(next) => next.is_whitespace() || "|<>=^~".contains(next),
    }
}

/// Resolves `.` and `..` lexically so equal locations compare equal without
/// touching the filesystem. A `..` that would climb above a relative path's
/// start is kept; one above the filesystem root is dropped, as the OS does.
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match normalized.components().next_back() {
                Some(Component::Normal(_)) => {
                    normalized.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => normalized.push(".."),
            },
            other => normalized.push(other),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use luchta_types::PackageName;

    use super::{
        explicit_npm_alias_target, looks_like_range, normalize_path, npm_alias_target,
        split_descriptor, WorkspaceTargets,
    };

    #[test]
    fn npm_alias_target_extracts_scoped_and_unscoped_names() {
        assert_eq!(
            npm_alias_target("npm:@example/fork@1.0.0"),
            Some("@example/fork")
        );
        assert_eq!(npm_alias_target("npm:@example/fork"), Some("@example/fork"));
        assert_eq!(npm_alias_target("npm:fork@^2"), Some("fork"));
        assert_eq!(npm_alias_target("npm:fork"), Some("fork"));
        assert_eq!(npm_alias_target("^1.0.0"), None);
        assert_eq!(npm_alias_target("npm:^1.0.0"), None);
        assert_eq!(npm_alias_target(""), None);
        assert_eq!(npm_alias_target("workspace:*"), None);
    }

    #[test]
    fn looks_like_range_arms() {
        for range in [
            "",
            "*",
            "^",
            "~",
            "^1.0.0",
            ">=2",
            "1.0.0",
            "v1",
            "v1.2.x",
            "v1.0.0-alpha.1",
            "v1.0.0+build",
            "v1.0.0 || v2.0.0",
            "v1 - v2",
            "v1.0.0||v2.0.0",
            "v1>=2",
        ] {
            assert!(looks_like_range(range), "{range}");
        }
        for name in [
            "v",
            "vue",
            "v8-compile-cache",
            "v8+fork",
            "v1/fork",
            "vx",
            "fork",
            "@a/b",
        ] {
            assert!(!looks_like_range(name), "{name}");
        }
    }

    #[test]
    fn names_that_start_like_versions_are_aliases_when_ranged() {
        assert_eq!(
            explicit_npm_alias_target("npm:v8-compile-cache@^2.0.0"),
            Some("v8-compile-cache")
        );
        assert_eq!(
            explicit_npm_alias_target("npm:7zip-bin@^5.0.0"),
            Some("7zip-bin")
        );
        assert_eq!(
            npm_alias_target("npm:v8-compile-cache"),
            Some("v8-compile-cache")
        );
        // Without a range a digit-led word reads as a version, like Yarn.
        assert_eq!(npm_alias_target("npm:7zip-bin"), None);
        assert_eq!(npm_alias_target("npm:v1.2.3"), None);
        assert_eq!(npm_alias_target("npm:"), None);
    }

    #[test]
    fn explicit_npm_alias_target_requires_scope_or_range() {
        assert_eq!(
            explicit_npm_alias_target("npm:@example/fork"),
            Some("@example/fork")
        );
        assert_eq!(explicit_npm_alias_target("npm:fork@^2"), Some("fork"));
        assert_eq!(explicit_npm_alias_target("npm:fork"), None);
        assert_eq!(explicit_npm_alias_target("npm:^1.0.0"), None);
        assert_eq!(explicit_npm_alias_target("^1.0.0"), None);
    }

    #[test]
    fn split_descriptor_keeps_scope_marker_in_name() {
        assert_eq!(split_descriptor("@a/b@^1"), ("@a/b", Some("^1")));
        assert_eq!(split_descriptor("@a/b"), ("@a/b", None));
        assert_eq!(split_descriptor("b@npm:1"), ("b", Some("npm:1")));
    }

    #[test]
    fn alias_target_resolves_workspace_paths_and_names() {
        let fork = PackageName::from("@example/fork");
        let fork_path = Path::new("/repo/packages/fork");
        let targets = WorkspaceTargets::new([(&fork, fork_path)], Some(Path::new("/repo")));
        let app_dir = Path::new("/repo/packages/app");

        for spec in [
            "workspace:packages/fork",
            "workspace:./packages/fork",
            "workspace:../fork",
            "workspace:@example/fork@*",
            "npm:@example/fork@1.0.0",
        ] {
            assert_eq!(
                targets.alias_target(app_dir, spec),
                Some(fork.clone()),
                "{spec}"
            );
        }
        for spec in [
            "workspace:*",
            "workspace:^",
            "npm:^1.0.0",
            "npm:@example/other@1",
        ] {
            assert_eq!(targets.alias_target(app_dir, spec), None, "{spec}");
        }
    }

    #[test]
    fn portal_paths_use_only_the_declaring_directory() {
        let targets = two_workspaces();
        let root = Path::new("/repo");
        let app_dir = Path::new("/repo/packages/app");
        let fork = Some(PackageName::from("@example/fork"));
        for spec in [
            "portal:../fork",
            "portal:../a/../fork/",
            "portal:/repo/packages/fork",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "alias", spec),
                fork,
                "{spec}"
            );
        }
        for spec in [
            "portal:./packages/fork",
            "portal:packages/fork",
            "portal:@example/fork",
            "portal:../../vendor/fork",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/a", spec),
                None,
                "{spec}"
            );
        }
        for spec in [
            "portal:./packages/fork",
            "portal:packages/fork",
            "portal:./packages/fork/",
        ] {
            assert_eq!(
                targets.replacement_target(root, "alias", spec),
                fork,
                "{spec}"
            );
        }
    }

    #[test]
    fn portal_selectors_are_decoded_once_before_path_lookup() {
        let fork = PackageName::from("fork");
        let percent = PackageName::from("percent");
        let app = PackageName::from("app");
        let targets = WorkspaceTargets::new(
            [
                (&fork, Path::new("/repo/packages/fork dir")),
                (&percent, Path::new("/repo/packages/fork%20dir")),
                (&app, Path::new("/repo/packages/app")),
            ],
            Some(Path::new("/repo")),
        );
        let app_dir = Path::new("/repo/packages/app");
        assert_eq!(
            targets.dependency_target(app_dir, "fork", "portal:../fork%20dir"),
            Some(fork.clone())
        );
        assert_eq!(
            targets.dependency_target(app_dir, "alias", "portal:../fork%2520dir"),
            Some(percent)
        );
        assert_eq!(
            targets.replacement_target(Path::new("/repo"), "alias", "portal:./packages/fork%20dir"),
            Some(fork)
        );
        assert_eq!(
            targets.dependency_target(app_dir, "fork", "portal:./packages/fork%20dir"),
            None
        );
        assert_eq!(
            targets.dependency_target(app_dir, "alias", "portal:"),
            Some(app)
        );
    }

    #[test]
    fn portal_range_grammar_is_split_before_decoding() {
        let targets = two_workspaces();
        let app_dir = Path::new("/repo/packages/app");
        let fork = Some(PackageName::from("@example/fork"));
        for spec in [
            "portal:ignored#../fork",
            "portal:#../fork",
            "portal:ignored#../fork::locator=app%40workspace%3Apackages%2Fapp",
            "portal:ignored#./packages/fork::locator=root%40workspace%3A.",
            "portal:../fork::unused=foo#bar::baz&%6cocator=%40example%2Fa%40workspace%3Apackages%2Fa",
            "portal:/repo/packages/fork::locator=external%40npm%3A1.0.0",
            "portal:.::locator=%40example%2Ffork%40workspace%3Apackages%2Ffork",
            "portal:ignored#::locator=%40example%2Ffork%40workspace%3Apackages%2Ffork",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/fork", spec),
                fork,
                "{spec}"
            );
        }
        for spec in [
            "portal:../fork::locator=external%40npm%3A1.0.0",
            "portal:../fork::locator=root%40workspace%3A.",
            "portal:../fork::locator=app%40workspace%3Apackages%2Fapp&locator=other%40npm%3A1",
            "portal:../fork::other=value",
            // A # in bindings cannot start a path selector or erase the anchor.
            "portal:../fork::locator=app%40workspace%3Apackages%2Fapp#ignored",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/fork", spec),
                None,
                "{spec}"
            );
        }
        assert_eq!(
            targets.replacement_target(
                Path::new("/repo"),
                "alias",
                "portal:ignored#./packages/fork"
            ),
            fork
        );
    }

    #[test]
    fn portal_encoded_delimiters_remain_literal_path_characters() {
        let fork = PackageName::from("fork");
        let targets = WorkspaceTargets::new(
            [(&fork, Path::new("/repo/packages/fork#part::dir"))],
            Some(Path::new("/repo")),
        );
        for spec in [
            "portal:../fork%23part%3A%3Adir",
            "portal:unused#../fork%23part%3a%3adir",
            "portal:unused#../fork#part%3A%3Adir::locator=app%40workspace%3Apackages%2Fapp",
        ] {
            assert_eq!(
                targets.dependency_target(Path::new("/repo/packages/app"), "alias", spec),
                Some(fork.clone()),
                "{spec}"
            );
        }
    }

    fn two_workspaces() -> WorkspaceTargets {
        let a = PackageName::from("@example/a");
        let fork = PackageName::from("@example/fork");
        WorkspaceTargets::new(
            [
                (&a, Path::new("/repo/packages/a")),
                (&fork, Path::new("/repo/packages/fork")),
            ],
            Some(Path::new("/repo")),
        )
    }

    #[test]
    fn explicit_alias_target_wins_over_workspace_named_key() {
        let targets = two_workspaces();
        let app_dir = Path::new("/repo/packages/app");
        let fork = Some(PackageName::from("@example/fork"));

        for spec in [
            "npm:@example/fork@1",
            "npm:@example/fork",
            "workspace:packages/fork",
            "workspace:@example/fork@*",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/a", spec),
                fork,
                "{spec}"
            );
        }
        // An alias to an outside package installs that package, not the
        // workspace the key happens to name.
        for spec in ["npm:lodash@4", "npm:@other/pkg", "workspace:packages/none"] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/a", spec),
                None,
                "{spec}"
            );
        }
    }

    #[test]
    fn non_alias_specifiers_fall_back_to_the_key() {
        let targets = two_workspaces();
        let app_dir = Path::new("/repo/packages/app");
        let a = Some(PackageName::from("@example/a"));

        for spec in [
            "^1.0.0",
            "1.0.0",
            "workspace:*",
            "workspace:^",
            "workspace:~",
            "workspace:^1.0.0",
            "npm:^1.0.0",
            "npm:1.0.0",
            "npm:latest",
            "file:../a",
        ] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/a", spec),
                a,
                "{spec}"
            );
        }
        assert_eq!(targets.dependency_target(app_dir, "lodash", "^4"), None);
    }

    #[test]
    fn normalize_path_keeps_leading_parent_dirs() {
        assert_eq!(normalize_path(Path::new("../fork")), Path::new("../fork"));
        assert_eq!(normalize_path(Path::new("a/../../b")), Path::new("../b"));
        assert_eq!(normalize_path(Path::new("./a/./b/..")), Path::new("a"));
        assert_eq!(normalize_path(Path::new("/../a")), Path::new("/a"));
        assert_eq!(
            normalize_path(Path::new("/repo/packages/app/../fork")),
            Path::new("/repo/packages/fork")
        );
    }

    #[test]
    fn version_like_names_and_paths_resolve_to_workspaces() {
        let v8 = PackageName::from("v8-compile-cache");
        let zip = PackageName::from("7zip-bin");
        let fork = PackageName::from("@example/fork");
        let targets = WorkspaceTargets::new(
            [
                (&v8, Path::new("/repo/packages/v8")),
                (&zip, Path::new("/repo/packages/zip")),
                (&fork, Path::new("/repo/v1/fork")),
            ],
            Some(Path::new("/repo")),
        );
        let app_dir = Path::new("/repo/packages/app");

        assert_eq!(
            targets.dependency_target(app_dir, "cache", "npm:v8-compile-cache@^2.0.0"),
            Some(v8)
        );
        assert_eq!(
            targets.dependency_target(app_dir, "zip", "npm:7zip-bin@^5.0.0"),
            Some(zip)
        );
        assert_eq!(
            targets.dependency_target(app_dir, "forked", "workspace:v1/fork"),
            Some(fork.clone())
        );
        // An external alias under a workspace-named key installs the outside
        // package, even when its name starts with a digit.
        assert_eq!(
            targets.dependency_target(app_dir, "@example/fork", "npm:7zip-bin-ext@^5.0.0"),
            None
        );
        // `v`-prefixed versions and empty suffixes still mean the key.
        for spec in ["npm:v1.2.3", "workspace:v2", "npm:", "workspace:"] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/fork", spec),
                Some(fork.clone()),
                "{spec}"
            );
        }
    }

    #[test]
    fn replacement_target_reads_workspace_ranges_as_the_key() {
        let targets = two_workspaces();
        let root = Path::new("/repo");
        let a = Some(PackageName::from("@example/a"));

        assert_eq!(
            targets.replacement_target(root, "@example/a", "workspace:*"),
            a
        );
        assert_eq!(
            targets.replacement_target(root, "@example/a", "workspace:^1.0.0"),
            a
        );
        // A plain version replaces the dependency with a registry package.
        assert_eq!(
            targets.replacement_target(root, "@example/a", "1.0.0"),
            None
        );
        assert_eq!(
            targets.replacement_target(root, "@example/a", "npm:^1.0.0"),
            None
        );
        assert_eq!(
            targets.replacement_target(root, "@example/a", "npm:@example/fork@1"),
            Some(PackageName::from("@example/fork"))
        );
    }

    /// Fails if `classify` checks range syntax before the workspace lookup,
    /// or stops ignoring an empty `workspace:` suffix.
    #[test]
    fn workspace_specifier_lookup_runs_before_range_check() {
        let zip = PackageName::from("7zip-bin");
        let one_fork = PackageName::from("@example/one-fork");
        let app = PackageName::from("@example/app");
        let fork = PackageName::from("@example/fork");
        let app_dir = Path::new("/repo/packages/app");
        // The declaring package is registered too, so a `workspace:` path
        // that resolved to `base_dir` itself would link it.
        let targets = WorkspaceTargets::new(
            [
                (&zip, Path::new("/repo/packages/zip")),
                (&one_fork, Path::new("/repo/1/fork")),
                (&app, app_dir),
                (&fork, Path::new("/repo/packages/fork")),
            ],
            Some(Path::new("/repo")),
        );

        assert_eq!(
            targets.dependency_target(app_dir, "zip", "workspace:7zip-bin"),
            Some(zip)
        );
        assert_eq!(
            targets.dependency_target(app_dir, "forked", "workspace:1/fork"),
            Some(one_fork)
        );
        assert_eq!(
            targets.dependency_target(app_dir, "@example/fork", "workspace:"),
            Some(fork.clone())
        );
        for spec in ["workspace:v1.0.0-alpha.1", "workspace:v1.0.0 || v2.0.0"] {
            assert_eq!(
                targets.dependency_target(app_dir, "@example/fork", spec),
                Some(fork.clone()),
                "{spec}"
            );
        }
    }
}
