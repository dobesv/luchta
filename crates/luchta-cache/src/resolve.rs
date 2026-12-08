use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::UNIX_EPOCH,
};

use gix::bstr::ByteSlice;
use globset::{GlobSet, GlobSetBuilder};
use luchta_types::{classify_pattern, InputSemantics};
use walkdir::WalkDir;

use crate::{CacheError, FileEntry, Result};

const COMBINED_OUTPUTS_HASH_DOMAIN: &[u8] = b"luchta-cache:combined-outputs:v1";
const COMBINED_INPUTS_HASH_DOMAIN: &[u8] = b"luchta-cache:combined-inputs:v1";
const COMBINED_CACHE_FILES_HASH_DOMAIN: &[u8] = b"luchta-cache:combined-cache-files:v1";

/// Run-scoped memo of directory listings, shared across every task in a single
/// `luchta run` so each package directory is walked once rather than once per
/// task.
///
/// # Snapshot semantics
///
/// Entries are keyed by `base_dir` and are deliberately **not** invalidated for
/// the lifetime of the cache. This encodes an intentional model: change
/// detection resolves a task's inputs against the state of the git-tracked
/// (non-ignored) files as observed at the start of the build. A build's own
/// task outputs are captured via the separate cache-record write path — which
/// re-resolves freshly, bypassing this cache (see `resolve_cache_inputs` /
/// `resolve_cache_outputs` in the CLI) — so producer/consumer output flow is
/// driven by dependency output hashes, not by re-listing a directory mid-run.
///
/// This read/write asymmetry now reaches further than a same-vs-changed
/// comparison: the shared-cache *key* itself is derived from a
/// `combined_inputs_hash` computed on each side independently.
/// `try_shared_cache_prepare` resolves against this cache (a listing snapshot
/// taken at the start of the run) to compute the key it looks up **before**
/// the task runs; `write_run_record` hashes the record's inputs (a fresh,
/// uncached resolve taken **after** the task runs, effectively the
/// pre-execution snapshot on the success path — see `check_input_stability`)
/// to compute the key it stores under. If a file the task declares as an
/// input appears, disappears, or changes between those two points in the
/// same run, the two keys disagree and the store the task just performed is
/// simply never found by that run's own prior lookup (which already
/// happened). This is pre-existing behavior (the same gap existed for the
/// old comparison-based check) and self-correcting on the very next run,
/// once both sides observe the same settled tree — but it is worth stating
/// explicitly now that the asymmetry can produce two different *keys*
/// instead of just two different comparison outcomes.
///
/// Because of this, a `ListingCache` MUST be created fresh per run and dropped
/// when the run ends. It must never be a process-lifetime `static`: reusing a
/// listing across separate runs (or across `watch` rebuild cycles) would hide
/// files created or removed between runs.
///
/// Cloning shares the underlying maps (`Arc`), so a single logical cache can be
/// handed to every per-task resolver.
#[derive(Debug, Clone, Default)]
pub struct ListingCache {
    input_candidates: Arc<Mutex<HashMap<PathBuf, Arc<Vec<PathBuf>>>>>,
    output_candidates: Arc<Mutex<HashMap<OutputCandidateCacheKey, Arc<Vec<PathBuf>>>>>,
    /// Maps a resolved `base_dir` to its discovered git worktree root, so
    /// `gix::discover` (which walks up the filesystem to find `.git`) runs once
    /// per distinct base_dir per run instead of once per task. Keyed by exact
    /// base_dir — NOT by prefix — so a nested repository/submodule inside a
    /// parent worktree is never served the parent's root.
    worktree_roots: Arc<Mutex<HashMap<PathBuf, PathBuf>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct OutputCandidateCacheKey {
    base_dir: PathBuf,
    /// `None` means "full package walk" (no extractable static prefix);
    /// `Some([])` means "walk nothing" (task declares no outputs). These are
    /// distinct listing modes and MUST hash to distinct keys — collapsing them
    /// would let an empty-output resolve poison the cache for a later full walk
    /// and skip all of that package's outputs.
    prefixes: Option<Vec<PathBuf>>,
}

impl OutputCandidateCacheKey {
    fn new(base_dir: &Path, prefixes: Option<&[PathBuf]>) -> Self {
        Self {
            base_dir: base_dir.to_path_buf(),
            prefixes: prefixes.map(<[PathBuf]>::to_vec),
        }
    }
}

impl ListingCache {
    fn get_input_candidates(&self, base_dir: &Path) -> Option<Arc<Vec<PathBuf>>> {
        self.input_candidates.lock().ok()?.get(base_dir).cloned()
    }

    fn insert_input_candidates(&self, base_dir: &Path, candidates: Arc<Vec<PathBuf>>) {
        if let Ok(mut cache) = self.input_candidates.lock() {
            cache.insert(base_dir.to_path_buf(), candidates);
        }
    }

    fn get_output_candidates(
        &self,
        base_dir: &Path,
        prefixes: Option<&[PathBuf]>,
    ) -> Option<Arc<Vec<PathBuf>>> {
        let key = OutputCandidateCacheKey::new(base_dir, prefixes);
        self.output_candidates.lock().ok()?.get(&key).cloned()
    }

    fn insert_output_candidates(
        &self,
        base_dir: &Path,
        prefixes: Option<&[PathBuf]>,
        candidates: Arc<Vec<PathBuf>>,
    ) {
        if let Ok(mut cache) = self.output_candidates.lock() {
            let key = OutputCandidateCacheKey::new(base_dir, prefixes);
            cache.insert(key, candidates);
        }
    }

    fn get_worktree_root(&self, base_dir: &Path) -> Option<PathBuf> {
        self.worktree_roots.lock().ok()?.get(base_dir).cloned()
    }

    fn insert_worktree_root(&self, base_dir: PathBuf, worktree_root: PathBuf) {
        if let Ok(mut roots) = self.worktree_roots.lock() {
            roots.entry(base_dir).or_insert(worktree_root);
        }
    }
}

/// Optional inputs that let resolution skip redundant work.
#[derive(Debug, Clone, Copy, Default)]
pub struct ResolveOptions<'a> {
    /// The matching entries from the task's prior run record. When a resolved
    /// file's path, size, and `mtime_ns` match its prior entry, the prior
    /// content hash is reused instead of re-hashing the file.
    pub prior_entries: &'a [FileEntry],
    /// Run-scoped directory-listing cache shared across tasks. `None` resolves
    /// against a fresh walk (used by one-shot callers such as `luchta why`).
    pub listing_cache: Option<&'a ListingCache>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolveRequest {
    pub base_dir: PathBuf,
    pub pattern: String,
    pub semantics: InputSemantics,
    /// True when the source pattern carried a leading `!`.
    ///
    /// Negations are global filters, not per-base includes: every negation in a
    /// task's pattern list is applied to the files resolved from *every* base
    /// dir (own package, repo root, each upstream package), matched against the
    /// path relative to that base. `pattern` holds the body with the `!`
    /// already stripped.
    pub negated: bool,
}

impl ResolveRequest {
    /// Builds a request from a raw pattern, splitting off a leading `!` and
    /// classifying the remaining body.
    pub fn new(base_dir: PathBuf, pattern: &str) -> Self {
        let (negated, body) = luchta_glob::split_negation(pattern);
        Self {
            base_dir,
            semantics: classify_pattern(body),
            pattern: body.to_string(),
            negated,
        }
    }
}

/// Compiled exclusion set shared by every base dir in one resolution.
struct Exclusions(Option<GlobSet>);

impl Exclusions {
    /// An empty exclusion set, for test helpers that resolve one pattern in
    /// isolation. Production paths always compile the task's real negations.
    #[cfg(test)]
    fn none() -> Self {
        Self(None)
    }

    fn compile<'a>(patterns: impl Iterator<Item = &'a str>) -> Result<Self> {
        let patterns = patterns.collect::<Vec<_>>();
        if patterns.is_empty() {
            return Ok(Self(None));
        }
        let mut builder = GlobSetBuilder::new();
        for pattern in patterns {
            builder.add(luchta_glob::build_path_glob(pattern).map_err(CacheError::InvalidGlob)?);
        }
        Ok(Self(Some(
            builder.build().map_err(CacheError::BuildGlobSet)?,
        )))
    }

    /// Tests a path expressed relative to its own base dir.
    fn excludes(&self, relative_path: &Path) -> bool {
        self.0
            .as_ref()
            .is_some_and(|set| set.is_match(relative_path))
    }
}

pub fn resolve_inputs(base_dir: &Path, patterns: &[String]) -> Result<Vec<FileEntry>> {
    resolve_inputs_with_options(base_dir, patterns, ResolveOptions::default())
}

/// Resolve input `patterns` under `base_dir`, honoring [`ResolveOptions`] for
/// prior-hash reuse and the run-scoped listing cache.
pub fn resolve_inputs_with_options(
    base_dir: &Path,
    patterns: &[String],
    options: ResolveOptions<'_>,
) -> Result<Vec<FileEntry>> {
    let requests = patterns
        .iter()
        .map(|pattern| ResolveRequest::new(base_dir.to_path_buf(), pattern))
        .collect::<Vec<_>>();
    resolve_inputs_with_semantics_and_options(&requests, options)
}

pub fn resolve_inputs_with_semantics(requests: &[ResolveRequest]) -> Result<Vec<FileEntry>> {
    resolve_inputs_with_semantics_and_options(requests, ResolveOptions::default())
}

/// Tests whether an absolute path would be selected by a set of already
/// expanded input requests, including their global exclusions.
///
/// Unlike normal resolution this does not require the path to exist. Shared
/// cache-file restoration uses it while files are still staged, so an absent
/// input/output glob cannot become overlapping only after the restore commits.
pub fn path_matches_resolve_requests(path: &Path, requests: &[ResolveRequest]) -> Result<bool> {
    PathRequestMatcher::compile(requests).map(|matcher| matcher.matches_path(path))
}

/// Compiled form of a task's expanded input [`ResolveRequest`]s, for callers
/// that test many paths against one task's inputs.
///
/// Semantics are identical to [`path_matches_resolve_requests`] — same
/// literal/wildcard handling, negations tested relative to each include's own
/// base — but the exclusion set and every include matcher are compiled once
/// instead of once per path.
pub struct PathRequestMatcher {
    /// One compiled non-negated request, anchored at its own base dir.
    includes: Vec<CompiledInclude>,
    /// Negated bodies, shared across every include base dir.
    exclusions: Exclusions,
}

enum CompiledInclude {
    Literal {
        base_dir: PathBuf,
        path: PathBuf,
    },
    Wildcard {
        base_dir: PathBuf,
        matcher: globset::GlobSet,
    },
}

impl CompiledInclude {
    fn base_dir(&self) -> &Path {
        match self {
            Self::Literal { base_dir, .. } | Self::Wildcard { base_dir, .. } => base_dir,
        }
    }
}

impl PathRequestMatcher {
    /// Compiles `requests` into a reusable matcher. The requests must already
    /// be expanded (one entry per include/negation, per base dir) as produced
    /// by the engine's `expand_input_patterns`.
    pub fn compile(requests: &[ResolveRequest]) -> Result<Self> {
        let exclusions = Exclusions::compile(
            requests
                .iter()
                .filter(|request| request.negated)
                .map(|request| request.pattern.as_str()),
        )?;

        let includes = requests
            .iter()
            .filter(|request| !request.negated)
            .map(|request| {
                Ok(match request.semantics {
                    InputSemantics::Literal => CompiledInclude::Literal {
                        base_dir: request.base_dir.clone(),
                        path: PathBuf::from(luchta_glob::unescape_literal(&request.pattern)),
                    },
                    InputSemantics::Wildcard => CompiledInclude::Wildcard {
                        base_dir: request.base_dir.clone(),
                        matcher: luchta_glob::build_path_globset(&[request.pattern.as_str()])
                            .map_err(CacheError::InvalidGlob)?,
                    },
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(Self {
            includes,
            exclusions,
        })
    }

    /// Tests whether an absolute path would be selected by the compiled
    /// requests, including their global exclusions. Like normal resolution
    /// this does not require the path to exist.
    pub fn matches_path(&self, path: &Path) -> bool {
        self.includes.iter().any(|include| {
            let Ok(relative_path) = path.strip_prefix(include.base_dir()) else {
                return false;
            };
            !self.exclusions.excludes(relative_path)
                && match include {
                    CompiledInclude::Literal { path, .. } => relative_path == path,
                    CompiledInclude::Wildcard { matcher, .. } => matcher.is_match(relative_path),
                }
        })
    }

    /// Whether the compiled set contains at least one positive include.
    /// A request list of only negations can never match a path.
    pub fn has_includes(&self) -> bool {
        !self.includes.is_empty()
    }
}

/// Resolve pre-classified input [`ResolveRequest`]s, honoring [`ResolveOptions`].
///
/// Deduplicates candidate listings per `base_dir` within the call (and across
/// the run when a `listing_cache` is supplied), then merges and dedupes the
/// resulting entries.
pub fn resolve_inputs_with_semantics_and_options(
    requests: &[ResolveRequest],
    options: ResolveOptions<'_>,
) -> Result<Vec<FileEntry>> {
    if requests.is_empty() {
        return Ok(Vec::new());
    }
    let mut candidate_cache = HashMap::<PathBuf, Vec<PathBuf>>::new();
    let mut base_dir_prefix_cache = HashMap::<PathBuf, PathBuf>::new();
    let mut worktree_root_cache = HashMap::<PathBuf, PathBuf>::new();
    let mut merged_entries = Vec::new();
    let mut worktree_roots = Vec::new();
    let prior_by_path = prior_entries_by_path(options.prior_entries);
    let exclusions = Exclusions::compile(
        requests
            .iter()
            .filter(|request| request.negated)
            .map(|request| request.pattern.as_str()),
    )?;

    for request in requests.iter().filter(|request| !request.negated) {
        let base_dir_prefix = qualified_base_dir_prefix(
            &request.base_dir,
            &mut base_dir_prefix_cache,
            &mut worktree_root_cache,
            options.listing_cache,
        )?
        .clone();
        // The repo-relative prefix is exactly the tail of `base_dir` below the
        // worktree root, so stripping it yields the worktree root. Entry paths
        // are repo-relative, so this root is what they must be joined to when
        // reconstructing absolute paths for canonical dedup — no path probing.
        let worktree_root = strip_suffix_components(&request.base_dir, &base_dir_prefix);
        if !worktree_roots.contains(&worktree_root) {
            worktree_roots.push(worktree_root);
        }

        let base = ResolvedBase {
            dir: &request.base_dir,
            prefix: &base_dir_prefix,
        };
        merged_entries.extend(resolve_single_request(
            request,
            base,
            &mut candidate_cache,
            &StdFs,
            &prior_by_path,
            options,
            &exclusions,
        )?);
    }

    Ok(dedupe_and_sort_entries(merged_entries, &worktree_roots))
}

/// A resolved input base directory paired with the repo-relative prefix used to
/// qualify the paths of files discovered beneath it. Bundling the two keeps the
/// pair together as a single abstraction wherever inputs are turned into
/// `FileEntry` values.
#[derive(Clone, Copy)]
struct ResolvedBase<'a> {
    dir: &'a Path,
    prefix: &'a Path,
}

fn prior_entries_by_path(prior_entries: &[FileEntry]) -> HashMap<&str, &FileEntry> {
    prior_entries
        .iter()
        .map(|entry| (entry.path.as_str(), entry))
        .collect()
}

fn resolve_single_request(
    request: &ResolveRequest,
    base: ResolvedBase<'_>,
    candidate_cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
    options: ResolveOptions<'_>,
    exclusions: &Exclusions,
) -> Result<Vec<FileEntry>> {
    match request.semantics {
        InputSemantics::Literal => {
            resolve_literal_request(request, base, file_reader, prior_by_path, exclusions)
        }
        InputSemantics::Wildcard => resolve_wildcard_request(
            request,
            candidate_cache,
            base,
            file_reader,
            prior_by_path,
            options.listing_cache,
            exclusions,
        ),
    }
}

fn resolve_literal_request(
    request: &ResolveRequest,
    base: ResolvedBase<'_>,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
    exclusions: &Exclusions,
) -> Result<Vec<FileEntry>> {
    // Literals skip glob compilation, so any escape in the pattern has to be
    // resolved here or the backslash would end up in the looked-up filename.
    let path = PathBuf::from(luchta_glob::unescape_literal(&request.pattern));
    if exclusions.excludes(&path) {
        return Ok(Vec::new());
    }
    Ok(vec![file_entry_from_path(
        base,
        path,
        file_reader,
        prior_by_path,
    )?])
}

fn resolve_wildcard_request(
    request: &ResolveRequest,
    candidate_cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
    base: ResolvedBase<'_>,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
    listing_cache: Option<&ListingCache>,
    exclusions: &Exclusions,
) -> Result<Vec<FileEntry>> {
    let candidates = cached_input_candidates(&request.base_dir, candidate_cache, listing_cache)?;
    resolve_wildcard_with_candidates(
        base,
        &request.pattern,
        candidates,
        file_reader,
        prior_by_path,
        exclusions,
    )
}

fn cached_input_candidates(
    base_dir: &Path,
    candidate_cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
    listing_cache: Option<&ListingCache>,
) -> Result<Vec<PathBuf>> {
    if let Some(candidates) = candidate_cache.get(base_dir) {
        return Ok(candidates.clone());
    }

    if let Some(candidates) = listing_cache.and_then(|cache| cache.get_input_candidates(base_dir)) {
        let candidates = (*candidates).clone();
        candidate_cache.insert(base_dir.to_path_buf(), candidates.clone());
        return Ok(candidates);
    }

    let mut worktree_root_cache = HashMap::new();
    let base_prefix =
        worktree_relative_base_dir(base_dir, &mut worktree_root_cache, listing_cache)?;
    let candidates = git_tracked_input_lister(
        base_dir,
        base_prefix,
        &mut worktree_root_cache,
        listing_cache,
    )?
    .list(base_dir, None)?;
    if let Some(cache) = listing_cache {
        cache.insert_input_candidates(base_dir, Arc::new(candidates.clone()));
    }
    candidate_cache.insert(base_dir.to_path_buf(), candidates.clone());
    Ok(candidates)
}

/// Resolve a task's output files.
///
/// Output `FileEntry.path` values stay **package-relative** (an empty base-dir
/// prefix), unlike inputs which are qualified repo-relative. This split is
/// intentional: outputs are always confined to a single task's own package, so
/// they cannot collide across packages within one record the way cross-package
/// inputs can (see issue #138). Keeping outputs package-relative preserves the
/// existing snapshot/restore path semantics.
pub fn resolve_outputs(base_dir: &Path, patterns: &[String]) -> Result<Vec<FileEntry>> {
    resolve_outputs_with_options(base_dir, patterns, ResolveOptions::default())
}

/// [`resolve_outputs`] variant honoring [`ResolveOptions`] for prior-hash reuse
/// and the run-scoped listing cache.
pub fn resolve_outputs_with_options(
    base_dir: &Path,
    patterns: &[String],
    options: ResolveOptions<'_>,
) -> Result<Vec<FileEntry>> {
    let prefixes = prefix_union(patterns);
    resolve_with(
        base_dir,
        patterns,
        prefixes,
        &FilesystemLister,
        &StdFs,
        options,
    )
}

fn resolve_with_candidates(
    base_dir: &Path,
    patterns: &[String],
    candidates: Vec<PathBuf>,
    file_reader: &dyn FileReader,
    options: ResolveOptions<'_>,
) -> Result<Vec<FileEntry>> {
    if patterns.is_empty() {
        return Ok(Vec::new());
    }

    let (excluded, included): (Vec<&String>, Vec<&String>) = patterns
        .iter()
        .partition(|pattern| luchta_glob::is_negated(pattern));
    let exclusions = Exclusions::compile(
        excluded
            .iter()
            .map(|pattern| luchta_glob::split_negation(pattern).1),
    )?;

    let literal_paths = included
        .iter()
        .filter(|pattern| classify_pattern(pattern) == InputSemantics::Literal)
        .map(|pattern| PathBuf::from(luchta_glob::unescape_literal(pattern)))
        .collect::<Vec<_>>();

    let glob_patterns = included
        .iter()
        .filter(|pattern| classify_pattern(pattern) == InputSemantics::Wildcard)
        .map(|pattern| (*pattern).clone())
        .collect::<Vec<_>>();

    let mut resolved_paths = BTreeSet::new();
    resolved_paths.extend(literal_paths.iter().cloned());

    if !glob_patterns.is_empty() {
        let globset = build_globset(&glob_patterns)?;
        for candidate in candidates {
            if globset.is_match(candidate.as_path()) {
                resolved_paths.insert(candidate);
            }
        }
    }

    resolved_paths.retain(|path| !exclusions.excludes(path));

    let base = ResolvedBase {
        dir: base_dir,
        prefix: Path::new(""),
    };
    let prior_by_path = prior_entries_by_path(options.prior_entries);
    resolve_file_entries(
        base,
        resolved_paths.into_iter().collect(),
        file_reader,
        &prior_by_path,
    )
}

fn resolve_wildcard_with_candidates(
    base: ResolvedBase<'_>,
    pattern: &str,
    candidates: Vec<PathBuf>,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
    exclusions: &Exclusions,
) -> Result<Vec<FileEntry>> {
    let globset = build_globset(&[pattern.to_string()])?;
    let matched = candidates
        .into_iter()
        .filter(|candidate| {
            globset.is_match(candidate.as_path()) && !exclusions.excludes(candidate.as_path())
        })
        .collect::<Vec<_>>();
    resolve_file_entries(base, matched, file_reader, prior_by_path)
}

fn resolve_file_entries(
    base: ResolvedBase<'_>,
    paths: Vec<PathBuf>,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
) -> Result<Vec<FileEntry>> {
    paths
        .into_iter()
        .map(|path| file_entry_from_path(base, path, file_reader, prior_by_path))
        .collect()
}

fn dedupe_and_sort_entries(entries: Vec<FileEntry>, worktree_roots: &[PathBuf]) -> Vec<FileEntry> {
    let mut seen_present = HashSet::new();
    let mut seen_absent = HashSet::new();
    let mut deduped = Vec::new();

    for entry in entries {
        if entry.absent {
            if seen_absent.insert(entry.path.clone()) {
                deduped.push(entry);
            }
            continue;
        }

        let dedupe_key =
            canonical_dedupe_key(worktree_roots, &entry.path).unwrap_or_else(|| entry.path.clone());
        if seen_present.insert(dedupe_key) {
            deduped.push(entry);
        }
    }

    deduped.sort_by(|left, right| left.path.cmp(&right.path));
    deduped
}

/// Build a stable dedup key for a present entry by resolving its repo-relative
/// path against the known worktree root(s) and canonicalizing. Because entry
/// paths are repo-relative, joining to the worktree root yields the exact
/// absolute path with no ancestor probing, so two qualified paths pointing at
/// the same physical file collapse to one key.
///
/// In the common single-repo workspace there is exactly one worktree root, so
/// the join is unambiguous. If a batch ever spans multiple repositories, the
/// first root whose join canonicalizes wins; that is deterministic for a given
/// `worktree_roots` ordering and only matters in the unusual case of identical
/// repo-relative paths existing in more than one repo.
fn canonical_dedupe_key(worktree_roots: &[PathBuf], entry_path: &str) -> Option<String> {
    let entry_path = Path::new(entry_path);
    worktree_roots
        .iter()
        .map(|root| root.join(entry_path))
        .find_map(|path| fs::canonicalize(path).ok())
        .map(|path| normalize_path(&path))
}

/// Remove the trailing components of `path` that correspond to `suffix`,
/// yielding the directory `suffix` was relative to. When `suffix` is empty,
/// `path` is returned unchanged.
fn strip_suffix_components(path: &Path, suffix: &Path) -> PathBuf {
    let suffix_len = suffix.components().count();
    let mut result = path.to_path_buf();
    for _ in 0..suffix_len {
        if !result.pop() {
            break;
        }
    }
    result
}

/// Common framing for `combined_outputs_hash` and `combined_inputs_hash`:
/// sort by path, then hash a length-prefixed path, the absent flag, and the
/// content hash for each entry. `domain` is the only thing that may differ
/// between callers — keeping the framing in one place means the two hashes
/// can never drift apart field-for-field while still landing in genuinely
/// distinct hash spaces.
fn combined_entries_hash(domain: &[u8], entries: &[FileEntry]) -> [u8; 32] {
    let mut sorted = entries.to_vec();
    sorted.sort_by(|left, right| left.path.cmp(&right.path));

    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(&(sorted.len() as u64).to_le_bytes());

    for entry in sorted {
        let path = entry.path.as_bytes();
        hasher.update(&(path.len() as u64).to_le_bytes());
        hasher.update(path);
        hasher.update(&[u8::from(entry.absent)]);
        hasher.update(&entry.hash);
    }

    *hasher.finalize().as_bytes()
}

#[must_use]
pub fn combined_outputs_hash(entries: &[FileEntry]) -> [u8; 32] {
    combined_entries_hash(COMBINED_OUTPUTS_HASH_DOMAIN, entries)
}

/// Combines a task's resolved input entries into a single hash, so the shared
/// cache key can distinguish two source states that share the same task
/// definition, env, package deps, and dependency outputs but differ in file
/// content. Shares its framing with `combined_outputs_hash` (see
/// `combined_entries_hash`) but uses its own domain string — inputs and
/// outputs must never hash to the same value for the same entry list.
#[must_use]
pub fn combined_inputs_hash(entries: &[FileEntry]) -> [u8; 32] {
    combined_entries_hash(COMBINED_INPUTS_HASH_DOMAIN, entries)
}

/// Content address for one advisory cache-file state.
///
/// This deliberately uses a distinct domain from normal outputs: identical
/// paths and bytes in the two roles must not alias storage identities.
#[must_use]
pub fn combined_cache_files_hash(entries: &[FileEntry]) -> [u8; 32] {
    combined_entries_hash(COMBINED_CACHE_FILES_HASH_DOMAIN, entries)
}

fn resolve_with(
    base_dir: &Path,
    patterns: &[String],
    prefixes: Option<Vec<PathBuf>>,
    candidate_lister: &dyn CandidateLister,
    file_reader: &dyn FileReader,
    options: ResolveOptions<'_>,
) -> Result<Vec<FileEntry>> {
    let candidates = cached_output_candidates(
        base_dir,
        prefixes.as_deref(),
        candidate_lister,
        options.listing_cache,
    )?;
    resolve_with_candidates(base_dir, patterns, candidates, file_reader, options)
}

fn cached_output_candidates(
    base_dir: &Path,
    prefixes: Option<&[PathBuf]>,
    candidate_lister: &dyn CandidateLister,
    listing_cache: Option<&ListingCache>,
) -> Result<Vec<PathBuf>> {
    if let Some(candidates) =
        listing_cache.and_then(|cache| cache.get_output_candidates(base_dir, prefixes))
    {
        return Ok((*candidates).clone());
    }

    let candidates = candidate_lister.list(base_dir, prefixes)?;
    if let Some(cache) = listing_cache {
        cache.insert_output_candidates(base_dir, prefixes, Arc::new(candidates.clone()));
    }
    Ok(candidates)
}

fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(luchta_glob::build_path_glob(pattern).map_err(CacheError::InvalidGlob)?);
    }
    builder.build().map_err(CacheError::BuildGlobSet)
}

fn file_entry_from_path(
    base: ResolvedBase<'_>,
    relative_path: PathBuf,
    file_reader: &dyn FileReader,
    prior_by_path: &HashMap<&str, &FileEntry>,
) -> Result<FileEntry> {
    let absolute_path = base.dir.join(&relative_path);
    let qualified_path = qualify_relative_path(base.prefix, &relative_path);
    // Single stat: a missing path (including a broken symlink) yields NotFound,
    // which we treat as absent. Other IO errors propagate. This replaces the
    // former `exists()` + `metadata()` pair, which stat'd every present file twice.
    let metadata = match fs::metadata(&absolute_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FileEntry::absent(qualified_path));
        }
        Err(err) => return Err(err.into()),
    };
    let size = metadata.len();
    let mtime_ns = modified_time_ns(&metadata)?;
    let reused = prior_by_path
        .get(qualified_path.as_str())
        .filter(|entry| !entry.absent && entry.size == size && entry.mtime_ns == mtime_ns)
        .map(|entry| entry.hash);
    let hash = match reused {
        Some(h) => h,
        None => file_reader.blake3_file(&absolute_path)?,
    };
    Ok(FileEntry {
        path: qualified_path,
        size,
        mtime_ns,
        hash,
        absent: false,
    })
}

fn qualified_base_dir_prefix<'a>(
    base_dir: &Path,
    base_dir_prefix_cache: &'a mut HashMap<PathBuf, PathBuf>,
    worktree_root_cache: &mut HashMap<PathBuf, PathBuf>,
    listing_cache: Option<&ListingCache>,
) -> Result<&'a PathBuf> {
    use std::collections::hash_map::Entry;

    match base_dir_prefix_cache.entry(base_dir.to_path_buf()) {
        Entry::Occupied(entry) => Ok(entry.into_mut()),
        Entry::Vacant(entry) => {
            let prefix = worktree_relative_base_dir(base_dir, worktree_root_cache, listing_cache)?;
            Ok(entry.insert(prefix))
        }
    }
}

fn qualify_relative_path(base_dir_prefix: &Path, relative_path: &Path) -> String {
    let qualified = if base_dir_prefix.as_os_str().is_empty() {
        relative_path.to_path_buf()
    } else {
        base_dir_prefix.join(relative_path)
    };
    normalize_path(&qualified)
}

fn worktree_relative_base_dir(
    base_dir: &Path,
    worktree_root_cache: &mut HashMap<PathBuf, PathBuf>,
    listing_cache: Option<&ListingCache>,
) -> Result<PathBuf> {
    let work_dir = cached_worktree_root(base_dir, worktree_root_cache, listing_cache)?;
    let relative = base_dir
        .strip_prefix(&work_dir)
        .map_err(|err| CacheError::StripBaseDir(err.to_string()))?;
    Ok(relative.to_path_buf())
}

fn cached_worktree_root(
    base_dir: &Path,
    worktree_root_cache: &mut HashMap<PathBuf, PathBuf>,
    listing_cache: Option<&ListingCache>,
) -> Result<PathBuf> {
    // Exact base_dir match only. Prefix sharing would be wrong across a nested
    // repository/submodule boundary (a descendant dir belongs to the inner
    // worktree, not the cached parent), so each distinct base_dir keeps its own
    // discovered root.
    if let Some(root) = worktree_root_cache.get(base_dir) {
        return Ok(root.clone());
    }
    if let Some(root) = listing_cache.and_then(|cache| cache.get_worktree_root(base_dir)) {
        worktree_root_cache.insert(base_dir.to_path_buf(), root.clone());
        return Ok(root);
    }

    let repo = {
        gix::discover(base_dir).map_err(|err| {
            CacheError::Git(format!(
                "failed to open git repo at {}: {err}",
                base_dir.display()
            ))
        })?
    };
    let worktree_root = repo.workdir().ok_or_else(|| {
        CacheError::Git(format!(
            "repository at {} has no worktree for input resolution",
            base_dir.display()
        ))
    })?;
    let worktree_root = worktree_root.to_path_buf();
    worktree_root_cache.insert(base_dir.to_path_buf(), worktree_root.clone());
    if let Some(cache) = listing_cache {
        cache.insert_worktree_root(base_dir.to_path_buf(), worktree_root.clone());
    }
    Ok(worktree_root)
}

fn modified_time_ns(metadata: &fs::Metadata) -> Result<i128> {
    let modified = metadata.modified()?;
    let duration = modified
        .duration_since(UNIX_EPOCH)
        .map_err(|err| CacheError::InvalidMtime(err.to_string()))?;
    Ok(i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos()))
}

fn normalize_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

trait CandidateLister {
    fn list(&self, base_dir: &Path, prefixes: Option<&[PathBuf]>) -> Result<Vec<PathBuf>>;
}

/// Lists candidate input files under a package directory, honoring git's
/// ignore rules. The worktree root is resolved once per run (memoized in the
/// `ListingCache`) so `list` never re-runs `gix::discover`; it opens the repo
/// directly from that root and applies the ignore stack lazily while walking
/// only the package subtree (not the whole worktree).
struct GitTrackedInputLister {
    base_prefix: PathBuf,
    worktree_root: PathBuf,
}

impl GitTrackedInputLister {
    fn new(base_prefix: PathBuf, worktree_root: PathBuf) -> Self {
        Self {
            base_prefix,
            worktree_root,
        }
    }

    fn to_package_relative_path(&self, repo_relative_path: &Path) -> Option<PathBuf> {
        if self.base_prefix.as_os_str().is_empty() {
            return Some(repo_relative_path.to_path_buf());
        }
        repo_relative_path
            .strip_prefix(&self.base_prefix)
            .ok()
            .map(Path::to_path_buf)
    }

    fn worktree_relative_path<'a>(&self, path: &'a Path) -> Result<&'a Path> {
        path.strip_prefix(&self.worktree_root)
            .map_err(|err| CacheError::StripBaseDir(err.to_string()))
    }
}

impl CandidateLister for GitTrackedInputLister {
    fn list(&self, base_dir: &Path, _prefixes: Option<&[PathBuf]>) -> Result<Vec<PathBuf>> {
        // Open the repo from the already-resolved worktree root (no discovery
        // walk) and build the ignore stack once for this walk. gix's repository
        // and attribute stack are neither `Send` nor `'static`, so they cannot
        // live in the shared run cache; keeping them local to the walk is the
        // cheap, correct choice now that root discovery is memoized.
        let repo = gix::open(&self.worktree_root).map_err(|err| {
            CacheError::Git(format!(
                "failed to open git repo at {}: {err}",
                self.worktree_root.display()
            ))
        })?;
        let worktree = repo.worktree().ok_or_else(|| {
            CacheError::Git(format!(
                "repository at {} has no worktree for input resolution",
                self.worktree_root.display()
            ))
        })?;
        let git_dir = repo.git_dir();
        let mut excludes = {
            worktree.excludes(None).map_err(|err| {
                CacheError::Git(format!(
                    "failed to initialize git ignore stack at {}: {err}",
                    self.worktree_root.display()
                ))
            })?
        };

        let mut paths = BTreeSet::new();
        let mut walker = WalkDir::new(base_dir).into_iter();
        while let Some(entry) = walker.next() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) if is_skippable_walkdir_error(&error) => {
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let path = entry.path();

            if path == git_dir || path.starts_with(git_dir) {
                if entry.file_type().is_dir() {
                    walker.skip_current_dir();
                }
                continue;
            }

            if path != base_dir {
                let worktree_relative_path = self.worktree_relative_path(path)?;
                let repo_relative_path = normalize_path(worktree_relative_path);
                let is_excluded = excludes
                    .at_entry(repo_relative_path.as_bytes().as_bstr(), None)
                    .map_err(|err| CacheError::Git(err.to_string()))?
                    .is_excluded();
                if is_excluded {
                    if entry.file_type().is_dir() {
                        walker.skip_current_dir();
                    }
                    continue;
                }
            }

            if !entry.file_type().is_file() {
                continue;
            }

            let worktree_relative_path = self.worktree_relative_path(path)?;
            let Some(package_relative_path) = self.to_package_relative_path(worktree_relative_path)
            else {
                continue;
            };
            paths.insert(package_relative_path);
        }

        Ok(paths.into_iter().collect())
    }
}

fn git_tracked_input_lister(
    base_dir: &Path,
    base_prefix: PathBuf,
    worktree_root_cache: &mut HashMap<PathBuf, PathBuf>,
    listing_cache: Option<&ListingCache>,
) -> Result<GitTrackedInputLister> {
    let worktree_root = cached_worktree_root(base_dir, worktree_root_cache, listing_cache)?;
    Ok(GitTrackedInputLister::new(base_prefix, worktree_root))
}

fn is_skippable_walkdir_error(error: &walkdir::Error) -> bool {
    is_skippable_walkdir_io_error(error.depth(), error.io_error())
}

fn is_skippable_walkdir_io_error(depth: usize, error: Option<&std::io::Error>) -> bool {
    depth > 0 && error.is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound)
}

struct FilesystemLister;

impl CandidateLister for FilesystemLister {
    fn list(&self, base_dir: &Path, prefixes: Option<&[PathBuf]>) -> Result<Vec<PathBuf>> {
        let Some(prefixes) = prefixes else {
            return walk_output_candidates(base_dir);
        };
        if prefixes.is_empty() {
            return Ok(Vec::new());
        }

        let mut paths = BTreeSet::new();
        for prefix in prefixes {
            let walk_root = base_dir.join(prefix);
            if !walk_root.exists() {
                continue;
            }
            for entry in WalkDir::new(&walk_root) {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if is_skippable_walkdir_error(&error) => {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let relative = entry
                    .path()
                    .strip_prefix(base_dir)
                    .map_err(|err| CacheError::StripBaseDir(err.to_string()))?;
                paths.insert(relative.to_path_buf());
            }
        }
        Ok(paths.into_iter().collect())
    }
}

fn walk_output_candidates(base_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in WalkDir::new(base_dir) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if is_skippable_walkdir_error(&error) => {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(base_dir)
            .map_err(|err| CacheError::StripBaseDir(err.to_string()))?;
        paths.push(relative.to_path_buf());
    }
    paths.sort();
    Ok(paths)
}

fn prefix_union(patterns: &[String]) -> Option<Vec<PathBuf>> {
    if patterns.is_empty() {
        return Some(Vec::new());
    }

    // Negations only ever shrink the result set, so they must not contribute
    // walk roots — a `!dist/**` prefix would widen the walk for no reason, and
    // worse, an exclusion-only pattern list would produce a prefix set that
    // misses the directories the includes actually need.
    let mut prefixes = Vec::new();
    for pattern in patterns
        .iter()
        .filter(|pattern| !luchta_glob::is_negated(pattern))
    {
        let prefix = static_prefix(pattern)?;
        prefixes.push(prefix);
    }
    prefixes.sort_by(|left, right| compare_paths(left, right));
    prefixes.dedup();
    Some(prefixes)
}

fn static_prefix(pattern: &str) -> Option<PathBuf> {
    let mut prefix = PathBuf::new();

    for segment in pattern.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return None;
        }
        if segment.chars().any(is_glob_metachar) {
            return if prefix.as_os_str().is_empty() {
                None
            } else {
                Some(prefix)
            };
        }
        prefix.push(segment);
    }

    Some(prefix)
}

fn is_glob_metachar(ch: char) -> bool {
    matches!(ch, '*' | '?' | '[' | '{' | ']' | '}')
}

fn compare_paths(left: &Path, right: &Path) -> Ordering {
    left.as_os_str().cmp(right.as_os_str())
}

trait FileReader {
    fn blake3_file(&self, path: &Path) -> Result<[u8; 32]>;
}

struct StdFs;

impl FileReader for StdFs {
    fn blake3_file(&self, path: &Path) -> Result<[u8; 32]> {
        crate::blake3_file(path)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        fs,
        path::{Path, PathBuf},
        sync::{
            atomic::{AtomicU64, Ordering},
            Arc, Mutex,
        },
        time::{SystemTime, UNIX_EPOCH},
    };

    use tempfile::TempDir;

    use luchta_types::{classify_pattern, InputSemantics};

    use super::{
        cached_worktree_root, combined_inputs_hash, combined_outputs_hash, dedupe_and_sort_entries,
        file_entry_from_path, is_skippable_walkdir_error, is_skippable_walkdir_io_error,
        path_matches_resolve_requests, prefix_union, prior_entries_by_path,
        qualified_base_dir_prefix, resolve_file_entries, resolve_inputs,
        resolve_inputs_with_options, resolve_inputs_with_semantics, resolve_literal_request,
        resolve_outputs, resolve_outputs_with_options, resolve_wildcard_with_candidates,
        resolve_with, resolve_with_candidates, strip_suffix_components, walk_output_candidates,
        CandidateLister, Exclusions, FileReader, FilesystemLister, ListingCache,
        PathRequestMatcher, ResolveOptions, ResolveRequest, ResolvedBase, StdFs,
    };
    use crate::FileEntry;
    use crate::Result;

    #[test]
    fn output_walks_error_when_root_is_missing() {
        let temp = TempDir::new().unwrap();
        let missing = temp.path().join("missing");
        assert!(walk_output_candidates(&missing).is_err());
        assert!(FilesystemLister
            .list(temp.path(), Some(&[PathBuf::from("missing")]))
            .is_ok());
    }

    #[test]
    fn walkdir_not_found_is_skippable_only_below_root() {
        let temp = TempDir::new().unwrap();
        let missing_root = temp.path().join("gone");
        let root_error = walkdir::WalkDir::new(&missing_root)
            .into_iter()
            .next()
            .unwrap()
            .unwrap_err();
        assert!(!is_skippable_walkdir_error(&root_error));
        let not_found = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(is_skippable_walkdir_io_error(1, Some(&not_found)));
        assert!(!is_skippable_walkdir_io_error(0, Some(&not_found)));
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!is_skippable_walkdir_io_error(1, Some(&denied)));
    }

    #[test]
    fn listing_cache_reuses_walks_within_run_and_fresh_cache_rewalks() {
        let repo = TestRepo::new();
        repo.write_file("src/one.ts", "one\n");
        repo.write_file("src/two.ts", "two\n");
        repo.git_add_and_commit_all();

        let requests = [repo.request("src/**/*.ts", InputSemantics::Wildcard)];
        let first_cache = ListingCache::default();
        let counting = CountingCandidateLister::new(vec![
            Path::new("src/one.ts").to_path_buf(),
            Path::new("src/two.ts").to_path_buf(),
        ]);
        let options = ResolveOptions {
            prior_entries: &[],
            listing_cache: Some(&first_cache),
        };

        let first =
            resolve_inputs_with_semantics_with_lister(&requests, &counting, options).unwrap();
        let second =
            resolve_inputs_with_semantics_with_lister(&requests, &counting, options).unwrap();

        assert_eq!(first, second);
        assert_eq!(counting.calls(), 1);

        let second_cache = ListingCache::default();
        let second_lister = CountingCandidateLister::new(vec![
            Path::new("src/one.ts").to_path_buf(),
            Path::new("src/two.ts").to_path_buf(),
        ]);
        let second_options = ResolveOptions {
            prior_entries: &[],
            listing_cache: Some(&second_cache),
        };
        let _ =
            resolve_inputs_with_semantics_with_lister(&requests, &second_lister, second_options)
                .unwrap();
        assert_eq!(second_lister.calls(), 1);
    }

    #[test]
    fn listing_cache_reuses_worktree_root_across_base_dirs_in_same_repo() {
        let repo = TestRepo::new();
        repo.write_file(
            "pkg-a/src/a.ts",
            "a
",
        );
        repo.write_file(
            "pkg-b/src/b.ts",
            "b
",
        );
        repo.git_add_and_commit_all();

        let cache = ListingCache::default();
        let mut worktree_root_cache = HashMap::new();

        let pkg_a_root = cached_worktree_root(
            &repo.path().join("pkg-a"),
            &mut worktree_root_cache,
            Some(&cache),
        )
        .unwrap();
        let pkg_b_root = cached_worktree_root(
            &repo.path().join("pkg-b"),
            &mut worktree_root_cache,
            Some(&cache),
        )
        .unwrap();

        assert_eq!(pkg_a_root, repo.path());
        assert_eq!(pkg_b_root, repo.path());
        // Two distinct base_dirs, both mapping to the one repo's worktree root.
        let roots = cache.worktree_roots.lock().unwrap();
        assert_eq!(roots.len(), 2);
        assert!(roots.values().all(|root| root == repo.path()));
    }

    #[test]
    fn listing_cache_keeps_distinct_worktree_roots_for_distinct_repos() {
        let repo_a = TestRepo::new();
        repo_a.write_file(
            "pkg-a/src/a.ts",
            "a
",
        );
        repo_a.git_add_and_commit_all();

        let repo_b = TestRepo::new();
        repo_b.write_file(
            "pkg-b/src/b.ts",
            "b
",
        );
        repo_b.git_add_and_commit_all();

        let cache = ListingCache::default();
        let mut worktree_root_cache = HashMap::new();

        let root_a = cached_worktree_root(
            &repo_a.path().join("pkg-a"),
            &mut worktree_root_cache,
            Some(&cache),
        )
        .unwrap();
        let root_b = cached_worktree_root(
            &repo_b.path().join("pkg-b"),
            &mut worktree_root_cache,
            Some(&cache),
        )
        .unwrap();

        assert_eq!(root_a, repo_a.path());
        assert_eq!(root_b, repo_b.path());
        assert_ne!(root_a, root_b);
        assert_eq!(cache.worktree_roots.lock().unwrap().len(), 2);
    }

    #[test]
    fn cached_worktree_root_prefers_nested_repo_over_parent() {
        // A nested repository (e.g. a submodule) inside a parent worktree must
        // resolve to its OWN worktree root, even when the parent's root was
        // cached first. Guards the deepest-ancestor selection against a
        // shallower prefix match shadowing the inner worktree.
        let parent = TestRepo::new();
        parent.write_file("pkg/src/a.ts", "a\n");
        parent.git_add_and_commit_all();

        // Initialize an independent repo nested under the parent worktree.
        let nested_root = parent.path().join("vendor/nested");
        fs::create_dir_all(&nested_root).unwrap();
        git(&nested_root, ["init"]);
        git(&nested_root, ["config", "user.name", "Luchta Tests"]);
        git(&nested_root, ["config", "user.email", "luchta@example.com"]);

        let cache = ListingCache::default();
        let mut worktree_root_cache = HashMap::new();

        // Look up a parent-repo package first so the parent root is cached.
        let parent_pkg_root = cached_worktree_root(
            &parent.path().join("pkg"),
            &mut worktree_root_cache,
            Some(&cache),
        )
        .unwrap();
        assert_eq!(parent_pkg_root, parent.path());

        // A directory inside the nested repo must resolve to the nested root,
        // not the (shallower, already-cached) parent root.
        let nested_pkg = nested_root.join("pkg");
        fs::create_dir_all(&nested_pkg).unwrap();
        let nested_pkg_root =
            cached_worktree_root(&nested_pkg, &mut worktree_root_cache, Some(&cache)).unwrap();
        assert_eq!(
            nested_pkg_root, nested_root,
            "nested repo dir must resolve to the nested worktree root"
        );
        assert_ne!(nested_pkg_root, parent.path());
    }

    #[test]
    fn resolve_input_hashes_reuse_prior_hash_when_metadata_matches() {
        let repo = TestRepo::new();
        repo.write_file("src/app.ts", "console.log('same');\n");
        repo.git_add_and_commit_all();

        let initial = resolve_inputs(repo.path(), &["src/app.ts".to_string()]).unwrap();
        let prior = vec![FileEntry {
            path: "src/app.ts".to_string(),
            hash: [9; 32],
            ..initial[0].clone()
        }];
        let resolved = resolve_inputs_with_options(
            repo.path(),
            &["src/app.ts".to_string()],
            ResolveOptions {
                prior_entries: &prior,
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(resolved[0].hash, [9; 32]);
        assert_eq!(resolved[0].size, prior[0].size);
        assert_eq!(resolved[0].mtime_ns, prior[0].mtime_ns);
    }

    #[test]
    fn resolve_input_hashes_rehash_when_metadata_changes() {
        let repo = TestRepo::new();
        repo.write_file("src/app.ts", "console.log('same');\n");
        repo.git_add_and_commit_all();

        let initial = resolve_inputs(repo.path(), &["src/app.ts".to_string()]).unwrap();
        let mut prior = initial[0].clone();
        prior.hash = [9; 32];
        prior.size = prior.size.saturating_add(1);

        let resolved = resolve_inputs_with_options(
            repo.path(),
            &["src/app.ts".to_string()],
            ResolveOptions {
                prior_entries: &[prior],
                ..Default::default()
            },
        )
        .unwrap();

        assert_ne!(resolved[0].hash, [9; 32]);
    }

    #[test]
    fn resolve_file_entries_matches_direct_order_and_values() {
        let repo = TestRepo::new();
        repo.write_file("dist/a.js", "a\n");
        repo.write_file("dist/c.js", "c\n");
        repo.write_file("dist/nested/b.js", "b\n");
        let reader = CountingReader::new();
        let base = ResolvedBase {
            dir: repo.path(),
            prefix: Path::new(""),
        };
        let paths = vec![
            Path::new("dist/a.js").to_path_buf(),
            Path::new("dist/c.js").to_path_buf(),
            Path::new("dist/nested/b.js").to_path_buf(),
        ];
        let prior = Vec::new();
        let prior_by_path = prior_entries_by_path(&prior);

        let batched = resolve_file_entries(base, paths.clone(), &reader, &prior_by_path).unwrap();
        let direct = paths
            .into_iter()
            .map(|path| file_entry_from_path(base, path, &reader, &prior_by_path).unwrap())
            .collect::<Vec<_>>();

        assert_eq!(batched, direct);
    }

    #[test]
    fn resolve_input_hashes_rehash_when_only_mtime_changes() {
        // A file whose size is unchanged but mtime_ns differs from the prior
        // record MUST be re-hashed, not served from the prior hash. Guards the
        // stat fast-path against a same-size in-place edit.
        let repo = TestRepo::new();
        repo.write_file("src/app.ts", "console.log('same');\n");
        repo.git_add_and_commit_all();

        let initial = resolve_inputs(repo.path(), &["src/app.ts".to_string()]).unwrap();
        let mut prior = initial[0].clone();
        prior.hash = [9; 32];
        // Same size, different mtime: only the timestamp diverges from disk.
        prior.mtime_ns = prior.mtime_ns.wrapping_add(1);

        let resolved = resolve_inputs_with_options(
            repo.path(),
            &["src/app.ts".to_string()],
            ResolveOptions {
                prior_entries: &[prior.clone()],
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(resolved[0].size, prior.size, "size unchanged on disk");
        assert_ne!(
            resolved[0].hash, [9; 32],
            "mtime mismatch must force a real re-hash, not reuse the prior hash"
        );
    }

    #[test]
    fn listing_cache_reuses_output_walks_within_run_and_isolates_from_inputs() {
        // The output-listing cache must (a) walk each base dir only once per run
        // and (b) not collide with the input-listing cache keyed by the same dir.
        let repo = TestRepo::new();
        repo.write_file("dist/a.js", "a\n");
        repo.write_file("dist/b.js", "b\n");

        let cache = ListingCache::default();

        // Two output resolves against the same base dir and prefix union share one walk.
        let first = resolve_outputs_with_options(
            repo.path(),
            &["dist/**/*.js".to_string()],
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();
        let second = resolve_outputs_with_options(
            repo.path(),
            &["dist/**/*.js".to_string()],
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();

        assert_eq!(first, second);
        assert_eq!(first.len(), 2, "both dist files resolved");

        // The output cache is populated for this base dir + prefix key; the input
        // cache is not (input and output listings are stored in separate maps).
        assert!(
            cache
                .get_output_candidates(repo.path(), Some(&[PathBuf::from("dist")]))
                .is_some(),
            "output listing cached after resolve_outputs"
        );
        assert!(
            cache.get_input_candidates(repo.path()).is_none(),
            "resolve_outputs must not populate the input-listing cache"
        );
    }

    #[test]
    fn outputs_empty_walks_nothing() {
        let repo = TestRepo::new();
        repo.write_file("dist/a.js", "a\n");
        let lister = CountingCandidateLister::new(vec![PathBuf::from("dist/a.js")]);

        let entries = resolve_with(
            repo.path(),
            &[],
            Some(Vec::new()),
            &lister,
            &StdFs,
            ResolveOptions::default(),
        )
        .unwrap();

        assert!(entries.is_empty());
        assert_eq!(lister.calls(), 1);
        assert_eq!(lister.recorded_prefixes(), vec![Some(Vec::new())]);
    }

    #[test]
    fn empty_outputs_listing_does_not_poison_full_walk_for_same_base_dir() {
        // Regression: `Some([])` (task declares no outputs → walk nothing) and
        // `None` (leading-glob pattern → full walk) share a base_dir but are
        // DIFFERENT listing modes. They must not collide in the run-scoped
        // ListingCache; otherwise an empty-output resolve would cache an empty
        // candidate list that a later full walk reuses, silently dropping every
        // output for that package (false cache hit).
        let repo = TestRepo::new();
        repo.write_file("dist/a.js", "a\n");
        let cache = ListingCache::default();

        // Task A: no declared outputs → Some([]) → walk nothing.
        let empty_lister = CountingCandidateLister::new(vec![PathBuf::from("dist/a.js")]);
        let empty = resolve_with(
            repo.path(),
            &[],
            Some(Vec::new()),
            &empty_lister,
            &StdFs,
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();
        assert!(empty.is_empty());

        // Task B: leading-glob output → None → full walk. Must perform a real
        // walk (not reuse Task A's empty cached list) and find dist/a.js.
        let glob_lister = CountingCandidateLister::new(vec![PathBuf::from("dist/a.js")]);
        let patterns = vec!["**/*.js".to_string()];
        let resolved = resolve_with(
            repo.path(),
            &patterns,
            prefix_union(&patterns),
            &glob_lister,
            &StdFs,
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();

        assert_eq!(
            glob_lister.calls(),
            1,
            "full walk must not reuse empty cache"
        );
        assert_eq!(glob_lister.recorded_prefixes(), vec![None]);
        assert_eq!(resolved.len(), 1, "full walk finds dist/a.js");
    }

    #[test]
    fn output_resolve_scopes_walk_to_single_prefix() {
        let repo = TestRepo::new();
        let lister = CountingCandidateLister::new(vec![PathBuf::from("dist/a.js")]);
        let patterns = vec!["dist/**".to_string()];

        let _ = resolve_with(
            repo.path(),
            &patterns,
            prefix_union(&patterns),
            &lister,
            &StdFs,
            ResolveOptions::default(),
        )
        .unwrap();

        assert_eq!(
            lister.recorded_prefixes(),
            vec![Some(vec![PathBuf::from("dist")])]
        );
    }

    #[test]
    fn output_resolve_uses_multi_prefix_union() {
        let repo = TestRepo::new();
        let lister = CountingCandidateLister::new(vec![
            PathBuf::from("dist/types/a.d.ts"),
            PathBuf::from("dist/schema.json"),
        ]);
        let patterns = vec!["dist/types/**".to_string(), "dist/schema.json".to_string()];

        let _ = resolve_with(
            repo.path(),
            &patterns,
            prefix_union(&patterns),
            &lister,
            &StdFs,
            ResolveOptions::default(),
        )
        .unwrap();

        assert_eq!(
            lister.recorded_prefixes(),
            vec![Some(vec![
                PathBuf::from("dist/schema.json"),
                PathBuf::from("dist/types"),
            ])]
        );
    }

    #[test]
    fn output_resolve_falls_back_to_full_walk_for_leading_glob() {
        let repo = TestRepo::new();
        let lister = CountingCandidateLister::new(vec![PathBuf::from("dist/types/a.d.ts")]);
        let patterns = vec!["**/*.d.ts".to_string()];

        let _ = resolve_with(
            repo.path(),
            &patterns,
            prefix_union(&patterns),
            &lister,
            &StdFs,
            ResolveOptions::default(),
        )
        .unwrap();

        assert_eq!(lister.recorded_prefixes(), vec![None]);
    }

    #[test]
    fn output_listing_cache_keeps_distinct_prefix_keys() {
        let repo = TestRepo::new();
        repo.write_file("dist/a.js", "a\n");
        repo.write_file("coverage/out.txt", "cov\n");
        let cache = ListingCache::default();
        let dist_lister = CountingCandidateLister::new(vec![PathBuf::from("dist/a.js")]);
        let coverage_lister = CountingCandidateLister::new(vec![PathBuf::from("coverage/out.txt")]);
        let dist_patterns = vec!["dist/**".to_string()];
        let coverage_patterns = vec!["coverage/**".to_string()];

        let dist_entries = resolve_with(
            repo.path(),
            &dist_patterns,
            prefix_union(&dist_patterns),
            &dist_lister,
            &StdFs,
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();
        let coverage_entries = resolve_with(
            repo.path(),
            &coverage_patterns,
            prefix_union(&coverage_patterns),
            &coverage_lister,
            &StdFs,
            ResolveOptions {
                prior_entries: &[],
                listing_cache: Some(&cache),
            },
        )
        .unwrap();

        assert_eq!(dist_lister.calls(), 1);
        assert_eq!(coverage_lister.calls(), 1);
        assert_eq!(
            dist_entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["dist/a.js"]
        );
        assert_eq!(
            coverage_entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["coverage/out.txt"]
        );
    }

    #[test]
    fn output_resolve_matches_full_walk_for_prefixed_patterns() {
        let repo = TestRepo::new();
        repo.write_file("dist/types/a.d.ts", "a\n");
        repo.write_file("dist/schema.json", "{}\n");
        repo.write_file("dist/other.js", "other\n");
        repo.write_file("src/ignore.ts", "ignore\n");
        let patterns = vec!["dist/types/**".to_string(), "dist/schema.json".to_string()];

        let prefixed = resolve_outputs(repo.path(), &patterns).unwrap();
        let full_candidates = walk_output_candidates(repo.path()).unwrap();
        let full = resolve_with_candidates(
            repo.path(),
            &patterns,
            full_candidates,
            &StdFs,
            ResolveOptions::default(),
        )
        .unwrap();

        assert_eq!(prefixed, full);
    }

    #[cfg(unix)]
    #[test]
    fn output_symlinked_dir_behaves_like_before() {
        use std::os::unix::fs::symlink;

        let repo = TestRepo::new();
        fs::create_dir_all(repo.path().join("real-dist")).unwrap();
        fs::write(repo.path().join("real-dist/out.js"), "out\n").unwrap();
        symlink("real-dist", repo.path().join("dist")).unwrap();

        let patterns = vec!["dist/**".to_string()];
        let prefixed = resolve_outputs(repo.path(), &patterns).unwrap();
        let prefixed_candidates = FilesystemLister
            .list(repo.path(), Some(&[PathBuf::from("dist")]))
            .unwrap();

        assert_eq!(prefixed_candidates, vec![PathBuf::from("dist/out.js")]);
        assert_eq!(
            prefixed
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["dist/out.js"]
        );
    }

    fn resolve_inputs_with_semantics_with_lister(
        requests: &[ResolveRequest],
        candidate_lister: &dyn CandidateLister,
        options: ResolveOptions<'_>,
    ) -> Result<Vec<FileEntry>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let mut candidate_cache = HashMap::<PathBuf, Vec<PathBuf>>::new();
        let mut base_dir_prefix_cache = HashMap::<PathBuf, PathBuf>::new();
        let mut worktree_root_cache = HashMap::<PathBuf, PathBuf>::new();
        let mut merged_entries = Vec::new();
        let mut worktree_roots = Vec::new();
        let prior_by_path = prior_entries_by_path(options.prior_entries);

        for request in requests {
            let base_dir_prefix = qualified_base_dir_prefix(
                &request.base_dir,
                &mut base_dir_prefix_cache,
                &mut worktree_root_cache,
                options.listing_cache,
            )?
            .clone();
            let worktree_root = strip_suffix_components(&request.base_dir, &base_dir_prefix);
            if !worktree_roots.contains(&worktree_root) {
                worktree_roots.push(worktree_root);
            }

            let base = ResolvedBase {
                dir: &request.base_dir,
                prefix: &base_dir_prefix,
            };
            merged_entries.extend(resolve_single_request_for_tests(
                request,
                base,
                &mut candidate_cache,
                &StdFs,
                &prior_by_path,
                options,
                candidate_lister,
            )?);
        }

        Ok(dedupe_and_sort_entries(merged_entries, &worktree_roots))
    }

    fn resolve_single_request_for_tests(
        request: &ResolveRequest,
        base: ResolvedBase<'_>,
        candidate_cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
        file_reader: &dyn FileReader,
        prior_by_path: &HashMap<&str, &FileEntry>,
        options: ResolveOptions<'_>,
        candidate_lister: &dyn CandidateLister,
    ) -> Result<Vec<FileEntry>> {
        match request.semantics {
            InputSemantics::Literal => resolve_literal_request(
                request,
                base,
                file_reader,
                prior_by_path,
                &Exclusions::none(),
            ),
            InputSemantics::Wildcard => {
                let candidates = cached_input_candidates_for_tests(
                    &request.base_dir,
                    candidate_cache,
                    options.listing_cache,
                    candidate_lister,
                )?;
                resolve_wildcard_with_candidates(
                    base,
                    &request.pattern,
                    candidates,
                    file_reader,
                    prior_by_path,
                    &Exclusions::none(),
                )
            }
        }
    }

    fn cached_input_candidates_for_tests(
        base_dir: &Path,
        candidate_cache: &mut HashMap<PathBuf, Vec<PathBuf>>,
        listing_cache: Option<&ListingCache>,
        candidate_lister: &dyn CandidateLister,
    ) -> Result<Vec<PathBuf>> {
        if let Some(candidates) = candidate_cache.get(base_dir) {
            return Ok(candidates.clone());
        }
        if let Some(candidates) =
            listing_cache.and_then(|cache| cache.get_input_candidates(base_dir))
        {
            let candidates = (*candidates).clone();
            candidate_cache.insert(base_dir.to_path_buf(), candidates.clone());
            return Ok(candidates);
        }
        let candidates = candidate_lister.list(base_dir, None)?;
        if let Some(cache) = listing_cache {
            cache.insert_input_candidates(base_dir, Arc::new(candidates.clone()));
        }
        candidate_cache.insert(base_dir.to_path_buf(), candidates.clone());
        Ok(candidates)
    }

    struct CountingCandidateLister {
        calls: Arc<AtomicU64>,
        calls_by_prefixes: Arc<Mutex<Vec<Option<Vec<PathBuf>>>>>,
        candidates: Vec<PathBuf>,
    }

    impl CountingCandidateLister {
        fn new(candidates: Vec<PathBuf>) -> Self {
            Self {
                calls: Arc::new(AtomicU64::new(0)),
                calls_by_prefixes: Arc::new(Mutex::new(Vec::new())),
                candidates,
            }
        }

        fn calls(&self) -> u64 {
            self.calls.load(Ordering::Relaxed)
        }

        fn recorded_prefixes(&self) -> Vec<Option<Vec<PathBuf>>> {
            self.calls_by_prefixes.lock().unwrap().clone()
        }
    }

    impl CandidateLister for CountingCandidateLister {
        fn list(&self, _base_dir: &Path, prefixes: Option<&[PathBuf]>) -> Result<Vec<PathBuf>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            self.calls_by_prefixes
                .lock()
                .unwrap()
                .push(prefixes.map(|values| values.to_vec()));
            Ok(self.candidates.clone())
        }
    }

    #[derive(Default)]
    struct CountingReader {
        calls: Arc<AtomicU64>,
    }

    impl CountingReader {
        fn new() -> Self {
            Self::default()
        }
    }

    impl FileReader for CountingReader {
        fn blake3_file(&self, path: &Path) -> crate::Result<[u8; 32]> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            crate::blake3_file(path)
        }
    }

    #[test]
    fn literal_missing_vs_literal_present_produce_different_entries_and_hashes() {
        let repo = TestRepo::new();
        let patterns = vec!["dist/output.js".to_string()];

        let missing = resolve_outputs(repo.path(), &patterns).unwrap();
        repo.write_file("dist/output.js", "console.log('hi');");
        let present = resolve_outputs(repo.path(), &patterns).unwrap();

        assert_eq!(missing, vec![FileEntry::absent("dist/output.js")]);
        assert_eq!(present.len(), 1);
        assert!(!present[0].absent);
        assert_ne!(missing, present);
        assert_ne!(
            combined_outputs_hash(&missing),
            combined_outputs_hash(&present)
        );
    }

    #[test]
    fn adding_untracked_non_ignored_matching_input_file_changes_resolved_set() {
        let repo = TestRepo::new();
        repo.write_file("src/one.ts", "export const one = 1;\n");
        repo.git_add_and_commit_all();

        let patterns = vec!["src/**/*.ts".to_string()];
        let before = resolve_inputs(repo.path(), &patterns).unwrap();

        repo.write_file("src/two.ts", "export const two = 2;\n");
        let after = resolve_inputs(repo.path(), &patterns).unwrap();

        assert_eq!(
            before
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/one.ts"]
        );
        assert_eq!(
            after
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/one.ts", "src/two.ts"]
        );
        assert_ne!(before, after);
    }

    #[test]
    fn gitignored_file_excluded_from_inputs_but_included_in_outputs() {
        let repo = TestRepo::new();
        repo.write_file(".gitignore", "ignored/\n");
        repo.write_file("ignored/out.txt", "ignored");
        repo.write_file("tracked/in.txt", "tracked");
        repo.git_add_and_commit_all();

        let patterns = vec!["**/*.txt".to_string()];
        let inputs = resolve_inputs(repo.path(), &patterns).unwrap();
        let outputs = resolve_outputs(repo.path(), &patterns).unwrap();

        assert_eq!(
            inputs
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["tracked/in.txt"]
        );
        assert_eq!(
            outputs
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["ignored/out.txt", "tracked/in.txt"]
        );
    }

    #[test]
    fn new_gitignored_matching_input_file_is_excluded() {
        let repo = TestRepo::new();
        repo.write_file(".gitignore", "ignored/\n");
        repo.write_file("src/one.ts", "export const one = 1;\n");
        repo.git_add_and_commit_all();

        let patterns = vec!["**/*.ts".to_string()];
        let before = resolve_inputs(repo.path(), &patterns).unwrap();

        repo.write_file("ignored/two.ts", "export const two = 2;\n");
        let after = resolve_inputs(repo.path(), &patterns).unwrap();

        assert_eq!(
            before
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/one.ts"]
        );
        assert_eq!(after, before);
    }

    #[test]
    fn ordering_is_deterministic_regardless_of_pattern_order() {
        let repo = TestRepo::new();
        repo.write_file("b.txt", "b");
        repo.write_file("a.txt", "a");
        repo.git_add_and_commit_all();

        let first =
            resolve_inputs(repo.path(), &["b.txt".to_string(), "a.txt".to_string()]).unwrap();
        let second =
            resolve_inputs(repo.path(), &["a.txt".to_string(), "b.txt".to_string()]).unwrap();

        let expected = vec!["a.txt", "b.txt"];
        assert_eq!(
            first
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(
            second
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(first, second);
    }

    /// Seeds a committed repo with `files` and returns the input entry paths
    /// that `patterns` resolve to.
    fn resolved_input_paths(files: &[(&str, &str)], patterns: &[&str]) -> Vec<String> {
        let repo = TestRepo::new();
        for (path, contents) in files {
            repo.write_file(path, contents);
        }
        repo.git_add_and_commit_all();

        let patterns = patterns
            .iter()
            .map(|p| (*p).to_string())
            .collect::<Vec<_>>();
        entry_paths(resolve_inputs(repo.path(), &patterns).unwrap())
    }

    /// Same as [`resolved_input_paths`] but for outputs, which are read off
    /// disk and so need no commit.
    fn resolved_output_paths(files: &[(&str, &str)], patterns: &[&str]) -> Vec<String> {
        let repo = TestRepo::new();
        for (path, contents) in files {
            repo.write_file(path, contents);
        }

        let patterns = patterns
            .iter()
            .map(|p| (*p).to_string())
            .collect::<Vec<_>>();
        entry_paths(resolve_outputs(repo.path(), &patterns).unwrap())
    }

    fn entry_paths(entries: Vec<FileEntry>) -> Vec<String> {
        entries.into_iter().map(|entry| entry.path).collect()
    }

    #[test]
    fn single_star_does_not_cross_directory_separator() {
        let resolved = resolved_input_paths(
            &[("src/one.txt", "one\n"), ("src/nested/two.txt", "two\n")],
            &["src/*.txt"],
        );

        assert_eq!(
            resolved,
            vec!["src/one.txt"],
            "`*` must match within one directory level, like .gitignore and Turborepo"
        );
    }

    #[test]
    fn double_star_still_crosses_directory_separators() {
        let resolved = resolved_input_paths(
            &[("src/one.txt", "one\n"), ("src/nested/two.txt", "two\n")],
            &["src/**/*.txt"],
        );

        assert_eq!(resolved, vec!["src/nested/two.txt", "src/one.txt"]);
    }

    #[test]
    fn negated_pattern_excludes_matching_inputs() {
        let resolved = resolved_input_paths(
            &[("src/a.ts", "a\n"), ("src/a.test.ts", "t\n")],
            &["src/*.ts", "!src/*.test.ts"],
        );

        assert_eq!(resolved, vec!["src/a.ts"]);
    }

    #[test]
    fn negated_pattern_excludes_a_literal_input() {
        let resolved = resolved_input_paths(
            &[("src/a.ts", "a\n"), ("src/secret.ts", "s\n")],
            &["src/*.ts", "src/secret.ts", "!src/secret.ts"],
        );

        assert_eq!(
            resolved,
            vec!["src/a.ts"],
            "a negation must also drop a path that was declared literally"
        );
    }

    #[test]
    fn one_negation_filters_every_base_dir() {
        let repo = TestRepo::new();
        repo.write_file("packages/app/src/a.ts", "a\n");
        repo.write_file("packages/app/src/a.test.ts", "t\n");
        repo.write_file("shared/src/b.ts", "b\n");
        repo.write_file("shared/src/b.test.ts", "t\n");
        repo.git_add_and_commit_all();

        let requests = vec![
            repo.request_from("packages/app", "src/*.ts", InputSemantics::Wildcard),
            repo.request_from("shared", "src/*.ts", InputSemantics::Wildcard),
            repo.negation("src/*.test.ts"),
        ];

        let resolved = resolve_inputs_with_semantics(&requests).unwrap();

        assert_eq!(
            resolved
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["packages/app/src/a.ts", "shared/src/b.ts"],
            "a single negation applies to files resolved from every base dir, \
             matched relative to each base"
        );
    }

    #[test]
    fn negated_pattern_excludes_matching_outputs() {
        let resolved = resolved_output_paths(
            &[("dist/app.js", "j\n"), ("dist/app.js.map", "m\n")],
            &["dist/*", "!dist/*.map"],
        );

        assert_eq!(resolved, vec!["dist/app.js"]);
    }

    #[test]
    fn escaped_bang_is_a_literal_filename_not_a_negation() {
        let resolved = resolved_input_paths(&[("!important.txt", "x\n")], &[r"\!important.txt"]);

        assert_eq!(resolved, vec!["!important.txt"]);
    }

    #[test]
    fn glob_resolution_is_stable_across_repeated_calls() {
        let repo = TestRepo::new();
        repo.write_file("src/one.txt", "one\n");
        repo.write_file("src/nested/two.txt", "two\n");
        repo.git_add_and_commit_all();

        let patterns = vec!["src/**/*.txt".to_string()];
        let first = resolve_inputs(repo.path(), &patterns).unwrap();
        let second = resolve_inputs(repo.path(), &patterns).unwrap();

        assert_eq!(
            first
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["src/nested/two.txt", "src/one.txt"]
        );
        assert_eq!(first, second);
    }

    #[test]
    fn glob_resolution_from_package_dir_uses_package_relative_paths() {
        let repo = TestRepo::new();
        repo.write_file("packages/app/src/seed.txt", "seed\n");
        repo.git_add_and_commit_all();

        let patterns = vec!["src/**/*.txt".to_string()];
        let resolved = resolve_inputs(&repo.path().join("packages/app"), &patterns).unwrap();

        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].path, "packages/app/src/seed.txt");
    }

    #[test]
    fn resolve_outputs_remain_package_relative_in_subdirectory() {
        // Outputs intentionally stay package-relative (unlike inputs, which are
        // qualified repo-relative for #138). Resolving from a package subdir
        // must yield `dist/app.js`, not `pkg-a/dist/app.js`.
        let repo = TestRepo::new();
        repo.write_file("pkg-a/dist/app.js", "built\n");
        repo.git_add_and_commit_all();

        let entries =
            resolve_outputs(&repo.path().join("pkg-a"), &["dist/app.js".to_string()]).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "dist/app.js");
    }

    #[test]
    fn empty_pattern_set_and_absent_entry_have_distinct_hashes() {
        let repo = TestRepo::new();
        let empty = resolve_outputs(repo.path(), &[]).unwrap();
        let absent = vec![FileEntry::absent("dist/output.js")];

        assert!(empty.is_empty());
        assert_ne!(
            combined_outputs_hash(&empty),
            combined_outputs_hash(&absent)
        );
    }

    #[test]
    fn classify_pattern_detects_wildcards() {
        assert_eq!(classify_pattern("src/main.ts"), InputSemantics::Literal);
        for pattern in ["src/*.ts", "src/?.ts", "src/[ab].ts", "src/{a,b}.ts"] {
            assert_eq!(classify_pattern(pattern), InputSemantics::Wildcard);
        }
    }

    #[test]
    fn path_request_matcher_has_includes_reports_positive_includes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();

        // Only negations: no positive include, so nothing can ever match.
        let negation_only = vec![ResolveRequest::new(root.clone(), "!src/**")];
        let matcher = PathRequestMatcher::compile(&negation_only).unwrap();
        assert!(!matcher.has_includes());
        assert!(!matcher.matches_path(&root.join("src/a.ts")));

        // A positive include alongside the negation.
        let with_include = vec![
            ResolveRequest::new(root.clone(), "!src/**/*.test.ts"),
            ResolveRequest::new(root, "src/**"),
        ];
        assert!(PathRequestMatcher::compile(&with_include)
            .unwrap()
            .has_includes());
    }

    #[test]
    fn path_matching_requests_handles_absent_paths_bases_and_exclusions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let package = root.join("packages/app");
        let requests = vec![
            ResolveRequest::new(package.clone(), "cache/**/*.bin"),
            ResolveRequest::new(package.clone(), "!cache/tmp/**"),
            ResolveRequest::new(root.clone(), "root.txt"),
        ];

        for (path, expected) in [
            (package.join("cache/state.bin"), true),
            (package.join("cache/tmp/state.bin"), false),
            (root.join("root.txt"), true),
            (root.join("unrelated.txt"), false),
        ] {
            assert_eq!(
                path_matches_resolve_requests(&path, &requests).unwrap(),
                expected,
                "unexpected match result for {}",
                path.display()
            );
        }
    }

    #[test]
    fn resolve_inputs_with_semantics_literal_missing_returns_absent_entry() {
        let repo = TestRepo::new();
        repo.write_file("present.txt", "present\n");
        repo.git_add_and_commit_all();

        let entries =
            resolve_inputs_with_semantics(&[repo.request("missing.txt", InputSemantics::Literal)])
                .unwrap();

        assert_eq!(entries, vec![FileEntry::absent("missing.txt")]);
    }

    #[test]
    fn resolve_inputs_with_semantics_wildcard_zero_match_returns_empty() {
        let repo = TestRepo::new();
        repo.write_file("present.txt", "present\n");
        repo.git_add_and_commit_all();

        let entries =
            resolve_inputs_with_semantics(&[repo.request("src/**/*.ts", InputSemantics::Wildcard)])
                .unwrap();

        assert!(entries.is_empty());
    }

    #[test]
    fn resolve_inputs_with_semantics_wildcard_literal_looking_missing_returns_empty() {
        let repo = TestRepo::new();
        repo.write_file("present.txt", "present\n");
        repo.git_add_and_commit_all();

        let entries =
            resolve_inputs_with_semantics(&[repo.request("cfg", InputSemantics::Wildcard)])
                .unwrap();

        assert!(entries.is_empty());
    }

    #[test]
    fn resolve_inputs_with_semantics_dedupes_same_canonical_file() {
        let repo = TestRepo::new();
        repo.write_file("shared/file.txt", "shared\n");
        repo.write_file("pkg-a/anchor.txt", "anchor\n");
        repo.write_file("pkg-b/anchor.txt", "anchor\n");
        repo.git_add_and_commit_all();

        let entries = resolve_inputs_with_semantics(&[
            repo.request_from("pkg-a", "../shared/file.txt", InputSemantics::Literal),
            repo.request_from("pkg-b", "../shared/file.txt", InputSemantics::Literal),
        ])
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "pkg-a/../shared/file.txt");
        assert!(!entries[0].absent);
    }

    #[test]
    fn resolve_inputs_with_semantics_sorts_by_relative_path() {
        let repo = TestRepo::new();
        repo.write_file("a.txt", "a\n");
        repo.write_file("b.txt", "b\n");
        repo.git_add_and_commit_all();

        let entries = resolve_inputs_with_semantics(&[
            repo.request("b.txt", InputSemantics::Literal),
            repo.request("a.txt", InputSemantics::Literal),
        ])
        .unwrap();

        assert_eq!(
            entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["a.txt", "b.txt"]
        );
    }

    #[test]
    fn resolve_inputs_with_semantics_handles_multiple_base_dirs() {
        let repo = TestRepo::new();
        repo.write_file("pkg-a/src/a.txt", "a\n");
        repo.write_file("pkg-b/src/b.txt", "b\n");
        repo.git_add_and_commit_all();

        let entries = resolve_inputs_with_semantics(&[
            repo.request_from("pkg-a", "src/*.txt", InputSemantics::Wildcard),
            repo.request_from("pkg-b", "src/*.txt", InputSemantics::Wildcard),
        ])
        .unwrap();

        assert_eq!(
            entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(),
            vec!["pkg-a/src/a.txt", "pkg-b/src/b.txt"]
        );
    }

    #[test]
    fn resolve_inputs_with_semantics_distinguishes_same_relative_path_across_packages() {
        let repo = TestRepo::new();
        repo.write_file("pkg-a/src/schema.graphql", "type Query { a: String }\n");
        repo.write_file(
            "pkg-b/src/schema.graphql",
            "type Query { field: String, other: Int }\n",
        );
        repo.git_add_and_commit_all();

        let entries = resolve_inputs_with_semantics(&[
            repo.request_from("pkg-a", "src/schema.graphql", InputSemantics::Literal),
            repo.request_from("pkg-b", "src/schema.graphql", InputSemantics::Literal),
        ])
        .unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.path.as_str())
                .collect::<Vec<_>>(),
            vec!["pkg-a/src/schema.graphql", "pkg-b/src/schema.graphql"]
        );
        assert_ne!(entries[0].path, entries[1].path);
    }

    #[test]
    fn resolve_inputs_with_semantics_dedup_unaffected_by_shadow_directory() {
        // Guards against a dedup heuristic that reconstructs a file's absolute
        // path by probing ancestors: a nested directory mirroring the package
        // name (`pkg-a/pkg-a/...`) must not be mistaken for the real input.
        // Dedup keys off the worktree root join, so the shadow path is ignored.
        let repo = TestRepo::new();
        repo.write_file("pkg-a/src/schema.graphql", "real\n");
        repo.write_file("pkg-a/pkg-a/src/schema.graphql", "shadow\n");
        repo.git_add_and_commit_all();

        let entries = resolve_inputs_with_semantics(&[repo.request_from(
            "pkg-a",
            "src/schema.graphql",
            InputSemantics::Literal,
        )])
        .unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, "pkg-a/src/schema.graphql");
        assert!(!entries[0].absent);
    }

    fn entry(path: &str, hash: [u8; 32]) -> FileEntry {
        FileEntry {
            path: path.to_string(),
            size: 1,
            mtime_ns: 0,
            hash,
            absent: false,
        }
    }

    #[test]
    fn combined_inputs_hash_changes_when_any_input_content_changes() {
        let base = vec![entry("src/a.ts", [1; 32]), entry("src/b.ts", [2; 32])];
        let changed = vec![entry("src/a.ts", [1; 32]), entry("src/b.ts", [9; 32])];
        assert_ne!(combined_inputs_hash(&base), combined_inputs_hash(&changed));
    }

    #[test]
    fn combined_inputs_hash_is_order_stable() {
        let a = vec![entry("src/a.ts", [1; 32]), entry("src/b.ts", [2; 32])];
        let b = vec![entry("src/b.ts", [2; 32]), entry("src/a.ts", [1; 32])];
        assert_eq!(combined_inputs_hash(&a), combined_inputs_hash(&b));
    }

    #[test]
    fn combined_inputs_hash_differs_from_combined_outputs_hash_for_same_entries() {
        // Domain separation: identical FileEntry lists must not collide across
        // the inputs/outputs hash domains.
        let entries = vec![entry("src/a.ts", [1; 32])];
        assert_ne!(
            combined_inputs_hash(&entries),
            combined_outputs_hash(&entries)
        );
    }

    struct TestRepo {
        root: TempDir,
    }

    impl TestRepo {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            git(root.path(), ["init"]);
            git(root.path(), ["config", "user.name", "Luchta Tests"]);
            git(root.path(), ["config", "user.email", "luchta@example.com"]);
            Self { root }
        }

        fn path(&self) -> &Path {
            self.root.path()
        }

        fn write_file(&self, relative: &str, contents: &str) {
            let path = self.path().join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, contents).unwrap();
        }

        fn git_add(&self, paths: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) {
            let status = std::process::Command::new("git")
                .arg("add")
                .args(paths)
                .current_dir(self.path())
                .status()
                .unwrap();
            assert!(status.success());
        }

        fn git_add_and_commit_all(&self) {
            static COUNTER: AtomicU64 = AtomicU64::new(1);
            self.git_add(["."]);
            let message = format!(
                "commit-{}-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            );
            git(self.path(), ["commit", "-m", &message]);
        }

        /// Create a ResolveRequest rooted at the repo with the given pattern.
        fn request(&self, pattern: &str, semantics: InputSemantics) -> ResolveRequest {
            self.request_at(self.path().to_path_buf(), pattern, semantics)
        }

        /// Create a ResolveRequest from a subdirectory within the repo.
        fn request_from(
            &self,
            subdir: &str,
            pattern: &str,
            semantics: InputSemantics,
        ) -> ResolveRequest {
            self.request_at(self.path().join(subdir), pattern, semantics)
        }

        /// Create a global negation request (its base dir is irrelevant).
        fn negation(&self, pattern: &str) -> ResolveRequest {
            ResolveRequest {
                negated: true,
                ..self.request(pattern, InputSemantics::Wildcard)
            }
        }

        fn request_at(
            &self,
            base_dir: PathBuf,
            pattern: &str,
            semantics: InputSemantics,
        ) -> ResolveRequest {
            ResolveRequest {
                base_dir,
                pattern: pattern.to_string(),
                semantics,
                negated: false,
            }
        }
    }

    fn git(repo: &Path, args: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo)
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[cfg(test)]
mod output_prefix_tests {
    use super::{prefix_union, static_prefix};
    use std::path::PathBuf;

    #[test]
    fn static_prefix_extracts_longest_non_glob_prefix() {
        assert_eq!(static_prefix("dist/**"), Some(PathBuf::from("dist")));
        assert_eq!(
            static_prefix("dist/types/**/*.d.ts"),
            Some(PathBuf::from("dist/types"))
        );
        assert_eq!(
            static_prefix("dist/schema.json"),
            Some(PathBuf::from("dist/schema.json"))
        );
        assert_eq!(static_prefix("**/*.d.ts"), None);
        assert_eq!(static_prefix("{dist,build}/**"), None);
        assert_eq!(static_prefix("dist/../foo"), None);
        assert_eq!(static_prefix("./dist/**"), Some(PathBuf::from("dist")));
        assert_eq!(static_prefix("../dist/**"), None);
    }

    #[test]
    fn prefix_union_dedupes_and_sorts_prefixes() {
        let patterns = vec![
            "dist/types/**".to_string(),
            "dist/schema.json".to_string(),
            "dist/types/*.d.ts".to_string(),
        ];

        assert_eq!(
            prefix_union(&patterns),
            Some(vec![
                PathBuf::from("dist/schema.json"),
                PathBuf::from("dist/types"),
            ])
        );
    }

    #[test]
    fn prefix_union_falls_back_when_any_pattern_needs_full_walk() {
        let patterns = vec!["dist/**".to_string(), "**/*.d.ts".to_string()];

        assert_eq!(prefix_union(&patterns), None);
    }
}
