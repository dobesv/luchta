//! Maps the input paths a worker reports from outside its package onto the
//! workspace.
//!
//! A worker knows its inputs as paths relative to the task's package. Some of
//! those leave the package (`../config/base.json`) or reach another workspace
//! through an install link (`node_modules/@org/tsconfig/base.json`), and input
//! patterns can't express either. This module rewrites such entries to the
//! `pkg#path` or `#path` form of the file they denote, and drops the ones
//! luchta doesn't track: files outside the workspace, under `node_modules` or
//! under `.yarn`.
//!
//! Only entries the worker added are touched. A `../` written in the user's
//! config keeps failing when the inputs are expanded.

use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use luchta_glob::unescape_literal;
use luchta_types::{classify_pattern, InputPattern, InputSemantics, PackageName};
use luchta_workspace::{normalize_path, PackageGraph};

/// Directories whose files the lockfile covers, so they're never inputs.
const INSTALL_DIRS: [&str; 2] = ["node_modules", ".yarn"];

const PARENT_DIR: &str = "..";

/// Characters that make a path segment a glob.
const GLOB_START: [char; 4] = ['*', '?', '[', '{'];

/// Characters a literal path needs escaped to keep its meaning in a pattern.
const GLOB_SPECIAL: [char; 7] = ['\\', '*', '?', '[', ']', '{', '}'];

/// A task's inputs after normalization.
#[derive(Debug, Default)]
pub(crate) struct NormalizedInputs {
    pub(crate) patterns: Vec<String>,
    /// The patterns mapped from a path to one file whose name has glob
    /// characters. Escaped, they still read as globs, so they're listed here.
    pub(crate) literals: Vec<String>,
}

impl NormalizedInputs {
    fn add_mapped(&mut self, input: MappedInput, reported: &[String]) {
        let MappedInput {
            pattern,
            is_escaped_literal,
        } = input;
        if is_escaped_literal && !self.literals.contains(&pattern) {
            self.literals.push(pattern.clone());
        }
        if !reported.contains(&pattern) && !self.patterns.contains(&pattern) {
            self.patterns.push(pattern);
        }
    }
}

/// Rewrites worker-added inputs for the tasks of one graph build.
pub(crate) struct WorkerInputNormalizer<'a> {
    package_graph: &'a PackageGraph,
    /// Built on first use: most workers add no outside paths, and building it
    /// resolves every package directory on disk.
    owners: OnceLock<Owners>,
}

impl<'a> WorkerInputNormalizer<'a> {
    pub(crate) fn new(package_graph: &'a PackageGraph) -> Self {
        Self {
            package_graph,
            owners: OnceLock::new(),
        }
    }

    /// Returns `reported`, the inputs a worker answered with for a task in
    /// `package`, with the outside paths it added mapped or dropped.
    ///
    /// Workers usually answer with `declared` plus their own entries.
    /// Everything that needs no mapping keeps its text and position, because
    /// the task's hash covers both.
    pub(crate) fn normalize(
        &self,
        package: &PackageName,
        declared: &[String],
        reported: Vec<String>,
    ) -> NormalizedInputs {
        let Some(workspace_root) = self.package_graph.workspace_root() else {
            return NormalizedInputs {
                patterns: reported,
                literals: Vec::new(),
            };
        };
        let mut inputs = NormalizedInputs::default();
        for input in &reported {
            if declared.contains(input) {
                inputs.patterns.push(input.clone());
                continue;
            }
            match classify(input) {
                Placement::Inside => inputs.patterns.push(input.clone()),
                Placement::EscapingExclusion => {}
                Placement::Outside => {
                    let owners = self
                        .owners
                        .get_or_init(|| Owners::new(self.package_graph, workspace_root));
                    if let Some(mapped) = owners.map_input(package, input) {
                        inputs.add_mapped(mapped, &reported);
                    }
                }
            }
        }
        inputs
    }
}

/// How a worker-added input relates to the task's package.
enum Placement {
    /// Already an input pattern, such as `src/**`, `#path` or `pkg#path`.
    Inside,
    /// A positive path that leaves the package or passes an install directory.
    Outside,
    /// An exclusion of files outside the package.
    EscapingExclusion,
}

fn classify(input: &str) -> Placement {
    if let Some(excluded) = input.strip_prefix('!') {
        return match first_segment(excluded) {
            PARENT_DIR => Placement::EscapingExclusion,
            _ => Placement::Inside,
        };
    }
    // Decided before parsing, because a `#` in a file name would make
    // `../a#b.json` parse as a package reference.
    let first = first_segment(input);
    if first == PARENT_DIR || INSTALL_DIRS.contains(&first) {
        return Placement::Outside;
    }
    match input.parse() {
        Ok(InputPattern::SamePackage(path)) if passes_install_dir(&path) => Placement::Outside,
        _ => Placement::Inside,
    }
}

fn first_segment(path: &str) -> &str {
    path.split('/').next().unwrap_or_default()
}

fn passes_install_dir(path: &str) -> bool {
    path.split('/')
        .any(|segment| INSTALL_DIRS.contains(&segment))
}

/// A directory inputs can be addressed from: a package or the workspace root.
struct Owner {
    /// `None` for the workspace root.
    package: Option<PackageName>,
    /// The directory as the workspace lists it.
    dir: PathBuf,
    /// The directory with links resolved, because the files looked up here
    /// have theirs resolved too.
    real_dir: PathBuf,
    /// The directory relative to the workspace root.
    workspace_path: String,
}

/// The input pattern for a path outside the package.
struct MappedInput {
    pattern: String,
    /// Whether it names one file but reads as a glob.
    is_escaped_literal: bool,
}

/// Every directory of the workspace that inputs can be addressed from, deepest
/// first.
struct Owners(Vec<Owner>);

impl Owners {
    fn new(package_graph: &PackageGraph, workspace_root: &Path) -> Self {
        let root = Owner::new(None, workspace_root.to_owned(), String::new());
        // A package at the root is left out: it shares its directory with
        // `root`, whose `#path` form works whether or not the root has a name.
        let packages = package_graph
            .as_graph()
            .node_weights()
            .filter_map(|package| {
                let dir = normalize_path(&package.path);
                let workspace_path = relative_path(&dir, workspace_root)?;
                (!workspace_path.is_empty())
                    .then(|| Owner::new(Some(package.name.clone()), dir, workspace_path))
            });
        let mut owners: Vec<Owner> = std::iter::once(root).chain(packages).collect();
        // The path settles the order of two packages linked to one directory.
        owners.sort_by(|a, b| {
            let depth = |owner: &Owner| owner.real_dir.components().count();
            depth(b)
                .cmp(&depth(a))
                .then_with(|| a.workspace_path.cmp(&b.workspace_path))
        });
        Self(owners)
    }

    /// Maps `input`, relative to `package`, to the pattern that names the same
    /// files. Returns `None` for files luchta doesn't track.
    fn map_input(&self, package: &PackageName, input: &str) -> Option<MappedInput> {
        let (directory, glob) = split_at_glob(input);
        let own = self.owner_of(package)?;
        // `..` goes up from the directory as listed, like a JavaScript tool
        // resolving the path would, even if the package is a link.
        let listed_path = normalize_path(&own.dir.join(unescape_literal(directory)));
        let real_path = canonicalize_existing(&listed_path);
        let (owner, path) = self.0.iter().find_map(|owner| {
            relative_path(&real_path, &owner.real_dir).map(|path| (owner, path))
        })?;

        let path = join_pattern(&escape_glob(&path), glob);
        // Checked below the root only: the workspace itself may be checked out
        // inside a `node_modules` directory.
        if passes_install_dir(&owner.workspace_path) || passes_install_dir(&path) {
            return None;
        }
        Some(MappedInput {
            pattern: owner.pattern(&path, owner.real_dir == own.real_dir),
            is_escaped_literal: glob.is_empty()
                && classify_pattern(&path) == InputSemantics::Wildcard,
        })
    }

    /// The directory of a task's package. Tasks of the root use `//root` or the
    /// root manifest's name, neither of which an owner carries.
    fn owner_of(&self, package: &PackageName) -> Option<&Owner> {
        self.0
            .iter()
            .find(|owner| owner.package.as_ref() == Some(package))
            .or_else(|| self.0.iter().find(|owner| owner.package.is_none()))
    }
}

impl Owner {
    fn new(package: Option<PackageName>, dir: PathBuf, workspace_path: String) -> Self {
        Self {
            package,
            real_dir: canonicalize_existing(&dir),
            dir,
            workspace_path,
        }
    }

    /// Spells `path`, relative to this directory, as an input pattern.
    fn pattern(&self, path: &str, is_own_package: bool) -> String {
        // Watch mode matches new files in a package against its bare patterns
        // only, so a file of the task's own package goes without a prefix
        // unless its name would be read as one.
        let reads_as_prefix = path.contains('#') || path.starts_with(['!', '^']);
        if is_own_package && !reads_as_prefix {
            return path.to_owned();
        }
        let package = self.package.as_ref().map_or("", PackageName::as_str);
        format!("{package}#{path}")
    }
}

/// Splits a pattern before the first segment that contains a glob character
/// that isn't escaped.
fn split_at_glob(pattern: &str) -> (&str, &str) {
    let mut escaped = false;
    let glob_start = pattern.find(|ch| {
        let starts_glob = !escaped && GLOB_START.contains(&ch);
        escaped = !escaped && ch == '\\';
        starts_glob
    });
    let Some(glob_start) = glob_start else {
        return (pattern, "");
    };
    let segment_start = pattern[..glob_start]
        .rfind('/')
        .map_or(0, |slash| slash + 1);
    pattern.split_at(segment_start)
}

/// Joins a literal path and the glob below it. A literal that names the base
/// directory itself is `.`, since an empty pattern is invalid.
fn join_pattern(literal: &str, glob: &str) -> String {
    match (literal, glob) {
        ("", "") => ".".to_owned(),
        ("", glob) => glob.to_owned(),
        (literal, "") => literal.to_owned(),
        (literal, glob) => format!("{literal}/{glob}"),
    }
}

/// Resolves links in `path`, which has no `..`, like `fs::canonicalize`. The
/// part that doesn't exist or can't be read stays as written, so a config or
/// directory created later maps to the same pattern.
fn canonicalize_existing(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        path.components()
            .fold(PathBuf::new(), |mut resolved, component| {
                resolved.push(component);
                resolved.canonicalize().unwrap_or(resolved)
            })
    })
}

/// Returns `path` relative to `base` with `/` separators, or `None` when it's
/// outside. `base` itself is the empty path.
fn relative_path(path: &Path, base: &Path) -> Option<String> {
    let relative = path.strip_prefix(base).ok()?;
    let segments: Vec<_> = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect();
    Some(segments.join("/"))
}

fn escape_glob(path: &str) -> String {
    path.chars()
        .flat_map(|ch| {
            let escape = GLOB_SPECIAL.contains(&ch).then_some('\\');
            escape.into_iter().chain([ch])
        })
        .collect()
}

#[cfg(test)]
mod tests;
