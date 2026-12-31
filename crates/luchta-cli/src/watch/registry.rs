use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use globset::GlobSet;
use luchta_cache::{blake3_file, FileEntry, TaskRunRecord};
use luchta_types::{PackageName, TaskId};
use luchta_workspace::PackageNode;
use miette::Result;

use crate::run::build_globset;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InputFingerprint {
    pub mtime_ns: i128,
    pub size: u64,
    pub hash: [u8; 32],
}

#[derive(Debug, Clone)]
pub(crate) struct TaskWatchState {
    pub package: PackageName,
    pub package_dir: PathBuf,
    pub input_globset: GlobSet,
    /// Output globs for this task. Used to exclude a task's own produced/restored
    /// outputs from triggering rebuilds (notably for the undeclared-input
    /// fallback), so restoring cache outputs can never re-trigger a build (#161).
    pub output_globset: GlobSet,
    /// `None` for a file that doesn't exist. Only kept for inputs outside the
    /// package: the input globs find one that appears inside it.
    pub inputs: HashMap<PathBuf, Option<InputFingerprint>>,
}

impl TaskWatchState {
    pub(crate) fn new(
        package: PackageName,
        package_dir: PathBuf,
        input_patterns: &[String],
        output_patterns: &[String],
        input_entries: &[FileEntry],
    ) -> Result<Self> {
        let worktree_root = worktree_root(&package_dir);
        let mut inputs = HashMap::new();
        for entry in input_entries {
            let fingerprint = (!entry.absent).then_some(InputFingerprint {
                mtime_ns: entry.mtime_ns,
                size: entry.size,
                hash: entry.hash,
            });
            let recorded = worktree_root.unwrap_or(&package_dir).join(&entry.path);
            if let Some(target) = symlink_target(&recorded) {
                inputs.insert(target, fingerprint.clone());
            }
            let path = watched_input_path(&package_dir, worktree_root, &entry.path);
            if !entry.absent || !path.starts_with(&package_dir) {
                inputs.insert(path, fingerprint);
            }
        }
        Ok(Self {
            package,
            package_dir,
            input_globset: build_globset(input_patterns)?,
            output_globset: build_globset(output_patterns)?,
            inputs,
        })
    }
}

/// The root of the git worktree that holds `package_dir`. A linked worktree or
/// submodule has a `.git` file; an empty `.git` directory isn't a repository.
fn worktree_root(package_dir: &Path) -> Option<&Path> {
    package_dir.ancestors().find(|dir| {
        let git = dir.join(".git");
        git.is_file() || git.join("HEAD").is_file()
    })
}

/// Where the watcher reports the input recorded as `entry_path`, which is
/// relative to the git worktree.
///
/// Only inputs outside the package (`^package.json`, `#tsconfig.json`) need
/// this. The input patterns find the package's own files, and so also a file
/// that is saved again without a change, which reruns a failed task.
fn watched_input_path(
    package_dir: &Path,
    worktree_root: Option<&Path>,
    entry_path: &str,
) -> PathBuf {
    worktree_root
        .map(|root| root.join(entry_path))
        .filter(|path| !path.starts_with(package_dir))
        .unwrap_or_else(|| package_dir.join(entry_path))
}

/// The file behind an input that is a symlink. The watcher reports an edit under
/// that path, not under the link's.
fn symlink_target(input: &Path) -> Option<PathBuf> {
    let is_symlink = input
        .symlink_metadata()
        .is_ok_and(|metadata| metadata.is_symlink());
    is_symlink.then(|| input.canonicalize().ok()).flatten()
}

pub(crate) type TaskWatchRegistry = Arc<Mutex<HashMap<TaskId, TaskWatchState>>>;

pub(crate) fn empty_task_watch_registry() -> TaskWatchRegistry {
    Arc::new(Mutex::new(HashMap::new()))
}

pub(crate) fn retain_task_watch_registry_task_ids(
    registry: &TaskWatchRegistry,
    live_task_ids: &HashSet<TaskId>,
) {
    registry
        .lock()
        .expect("task watch registry mutex poisoned")
        .retain(|task_id, _| live_task_ids.contains(task_id));
}

/// Register a task's inputs from `record`, resolving the package directory from
/// the workspace `packages`. No-op for the root package or when the package is
/// not found (nothing to watch in those cases).
pub(crate) fn register_task_watch_state_from_packages(
    registry: &TaskWatchRegistry,
    task_id: &TaskId,
    packages: &[PackageNode],
    record: &TaskRunRecord,
) -> Result<()> {
    let Some(package_dir) = package_dir_for(packages, &task_id.package) else {
        return Ok(());
    };
    register_task_watch_state(
        registry,
        task_id,
        task_id.package.clone(),
        package_dir,
        record,
    )
}

fn package_dir_for(packages: &[PackageNode], package: &PackageName) -> Option<PathBuf> {
    packages
        .iter()
        .find(|node| &node.name == package)
        .map(|node| node.path.clone())
}

/// Record (or refresh) a task's watch state from its cache record: compile its
/// input and output glob sets and snapshot each resolved input's fingerprint
/// (absolute path → mtime/size/hash). Called whenever a task is dispatched
/// (Run/Skip/SharedHit) so the watcher always has up-to-date input knowledge.
pub(crate) fn register_task_watch_state(
    registry: &TaskWatchRegistry,
    task_id: &TaskId,
    package: PackageName,
    package_dir: PathBuf,
    record: &TaskRunRecord,
) -> Result<()> {
    register_task_watch_state_with_inputs(
        registry,
        task_id,
        package,
        package_dir,
        record,
        &record.inputs,
    )
}

/// Register watch state using explicit input fingerprints while retaining the
/// record's input/output patterns. Failed tasks use their pre-execution inputs
/// so an edit made while failure handling finishes remains dirty.
pub(crate) fn register_task_watch_state_with_inputs(
    registry: &TaskWatchRegistry,
    task_id: &TaskId,
    package: PackageName,
    package_dir: PathBuf,
    record: &TaskRunRecord,
    input_entries: &[FileEntry],
) -> Result<()> {
    let state = TaskWatchState::new(
        package,
        package_dir,
        &record.input_patterns,
        &record.output_patterns,
        input_entries,
    )?;
    register_task_watch(registry, task_id, state);
    Ok(())
}

pub(crate) fn register_task_watch(
    registry: &TaskWatchRegistry,
    task_id: &TaskId,
    state: TaskWatchState,
) {
    registry
        .lock()
        .expect("task watch registry mutex poisoned")
        .insert(task_id.clone(), state);
}

/// The packages a batch of changes dirtied.
#[derive(Debug, Default)]
pub(crate) struct DirtyPackages {
    /// Dirtied by a file of their own that their input patterns match.
    pub(crate) by_own_file: HashSet<PackageName>,
    /// Dirtied by another input, such as one outside the package or the target
    /// of a symlink, and possibly by their own files too.
    pub(crate) by_outside_file: HashSet<PackageName>,
}

/// Given a batch of changed ABSOLUTE paths reported by the filesystem watcher,
/// return the packages whose tasks should rebuild.
///
/// A path triggers a task's package only when it is a real change to one of that
/// task's inputs (verified by size+mtime, then content hash), or when it is a
/// NEW file matching one of the task's input glob patterns. Anything else — cache
/// outputs, restore staging dirs, unrelated files — is ignored. Fingerprints for
/// dirtied inputs are refreshed immediately so a subsequent edit re-dirties.
pub(crate) fn dirty_packages_for_changes(
    registry: &TaskWatchRegistry,
    changed: &HashSet<PathBuf>,
) -> DirtyPackages {
    // Do all filesystem I/O (stat + hash) up front, WITHOUT holding the registry
    // lock, so concurrent task registration is never blocked on disk latency.
    let probes: HashMap<&PathBuf, PathProbe> = changed
        .iter()
        .map(|path| (path, probe_path(path)))
        .collect();

    let mut dirty = DirtyPackages::default();
    let mut states = registry.lock().expect("task watch registry mutex poisoned");

    for (path, probe) in &probes {
        for state in states.values_mut() {
            if task_dirtied_by_path(state, path, probe) {
                let packages = if is_own_input(state, path) {
                    &mut dirty.by_own_file
                } else {
                    &mut dirty.by_outside_file
                };
                packages.insert(state.package.clone());
            }
        }
    }

    dirty
}

fn is_own_input(state: &TaskWatchState, path: &Path) -> bool {
    let globs = &state.input_globset;
    path.strip_prefix(&state.package_dir)
        .is_ok_and(|relative| globs.is_empty() || globs.is_match(normalize_glob_path(relative)))
}

/// Result of stat-ing (and, if needed, hashing) a changed path once, off-lock.
enum PathProbe {
    /// The file exists with this fingerprint.
    Present(InputFingerprint),
    /// The file no longer exists (a genuine deletion).
    Deleted,
    /// The file could not be read for a transient reason (e.g. permission, EAGAIN)
    /// — NOT a confirmed deletion, so we must not infer a change from absence.
    Unknown,
}

/// Stat and (lazily) hash a path once, outside the registry lock.
fn probe_path(path: &Path) -> PathProbe {
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return PathProbe::Deleted,
        Err(_) => return PathProbe::Unknown,
    };
    if !metadata.is_file() {
        // A directory (or other non-file) event carries no input content.
        return PathProbe::Unknown;
    }
    let Some(mtime_ns) = modified_time_ns(&metadata) else {
        return PathProbe::Unknown;
    };
    match blake3_file(path) {
        Ok(hash) => PathProbe::Present(InputFingerprint {
            mtime_ns,
            size: metadata.len(),
            hash,
        }),
        Err(_) => PathProbe::Unknown,
    }
}

/// Decide whether `path` dirties this task, updating the stored fingerprint when
/// it does. Returns true only on a genuine input change or a new matching file.
fn task_dirtied_by_path(state: &mut TaskWatchState, path: &Path, probe: &PathProbe) -> bool {
    if state.inputs.contains_key(path) {
        return known_input_changed(state, path, probe);
    }

    // Not a known input: consider it only if it lives inside this task's package.
    let Ok(relative) = path.strip_prefix(&state.package_dir) else {
        return false;
    };
    let normalized = normalize_glob_path(relative);
    if normalized.is_empty() {
        return false;
    }

    // Never let a task's OWN outputs trigger a rebuild — this is what would
    // otherwise sustain the #161 loop when cache restore writes outputs into the
    // package directory. Applies to both the fallback and the new-input path.
    if state.output_globset.is_match(&normalized) {
        return false;
    }

    // Fallback for tasks that declare NO inputs (no input globs and no resolved
    // inputs yet): we cannot know what they depend on, so any non-output change
    // inside the package conservatively dirties them. Preserves responsiveness
    // and the "no lost changes" guarantee for undeclared-input tasks.
    if state.input_globset.is_empty() && state.inputs.is_empty() {
        return true;
    }

    // Otherwise treat it as a NEW file only if it matches an input glob.
    if state.input_globset.is_match(&normalized) {
        if let PathProbe::Present(current) = probe {
            state
                .inputs
                .insert(path.to_path_buf(), Some(current.clone()));
        }
        return true;
    }

    false
}

/// Compares an input with its last known state, which it then updates.
fn known_input_changed(state: &mut TaskWatchState, path: &Path, probe: &PathProbe) -> bool {
    let is_outside = !path.starts_with(&state.package_dir);
    let current = match probe {
        PathProbe::Present(current) => Some(current.clone()),
        PathProbe::Deleted => None,
        // Transient read failure: do not infer a change; leave state untouched.
        PathProbe::Unknown => return false,
    };
    // No glob finds a file outside the package once it's restored, so a missing
    // one keeps its entry.
    let prior = if current.is_some() || is_outside {
        state.inputs.insert(path.to_path_buf(), current.clone())
    } else {
        state.inputs.remove(path)
    };
    // The content hash is already computed in `probe_path`, so decide purely on
    // it. This catches same-size edits even when mtime is coarse or preserved
    // (editors, `cp -p`, low-resolution FS mtimes), and ignores touch-only events.
    let hash = |fingerprint: Option<InputFingerprint>| fingerprint.map(|found| found.hash);
    hash(prior.flatten()) != hash(current)
}

/// Nanoseconds since the Unix epoch for a file's mtime, matching the cache's
/// `FileEntry.mtime_ns` computation.
fn modified_time_ns(metadata: &fs::Metadata) -> Option<i128> {
    let duration = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(i128::from(duration.as_secs()) * 1_000_000_000 + i128::from(duration.subsec_nanos()))
}

fn normalize_glob_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use globset::{Glob, GlobSetBuilder};
    use luchta_cache::FileEntry;
    use std::fs;
    use std::io::Write;

    fn globset(patterns: &[&str]) -> GlobSet {
        let mut builder = GlobSetBuilder::new();
        for p in patterns {
            builder.add(Glob::new(p).expect("valid glob"));
        }
        builder.build().expect("build globset")
    }

    fn write_file(path: &Path, contents: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent");
        }
        let mut f = fs::File::create(path).expect("create file");
        f.write_all(contents).expect("write file");
        f.sync_all().ok();
    }

    fn dirty_names(
        registry: &TaskWatchRegistry,
        changed: &HashSet<PathBuf>,
    ) -> HashSet<PackageName> {
        let dirty = dirty_packages_for_changes(registry, changed);
        &dirty.by_own_file | &dirty.by_outside_file
    }

    fn fingerprint_of(path: &Path) -> InputFingerprint {
        match probe_path(path) {
            PathProbe::Present(fp) => fp,
            _ => panic!("expected present fingerprint for {}", path.display()),
        }
    }

    fn registry_with(state: TaskWatchState, task: &str) -> TaskWatchRegistry {
        let reg = empty_task_watch_registry();
        reg.lock().unwrap().insert(TaskId::new("pkg", task), state);
        reg
    }

    fn state_for(
        package_dir: &Path,
        inputs: HashMap<PathBuf, Option<InputFingerprint>>,
        globs: &[&str],
    ) -> TaskWatchState {
        state_with_outputs(package_dir, inputs, globs, &[])
    }

    fn state_with_outputs(
        package_dir: &Path,
        inputs: HashMap<PathBuf, Option<InputFingerprint>>,
        input_globs: &[&str],
        output_globs: &[&str],
    ) -> TaskWatchState {
        TaskWatchState {
            package: PackageName::from("pkg"),
            package_dir: package_dir.to_path_buf(),
            input_globset: globset(input_globs),
            output_globset: globset(output_globs),
            inputs,
        }
    }

    #[test]
    fn retain_task_watch_registry_task_ids_prunes_removed_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let reg = empty_task_watch_registry();
        let kept = TaskId::new("pkg", "build");
        let removed = TaskId::new("pkg", "test");
        reg.lock().unwrap().insert(
            kept.clone(),
            state_for(pkg, HashMap::new(), &["src/**/*.ts"]),
        );
        reg.lock().unwrap().insert(
            removed.clone(),
            state_for(pkg, HashMap::new(), &["tests/**/*.ts"]),
        );

        retain_task_watch_registry_task_ids(&reg, &HashSet::from([kept.clone()]));

        let states = reg.lock().unwrap();
        assert!(states.contains_key(&kept));
        assert!(!states.contains_key(&removed));
    }

    #[test]
    fn unchanged_input_is_not_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/lib.ts");
        write_file(&input, b"hello");
        let inputs = HashMap::from([(input.clone(), Some(fingerprint_of(&input)))]);
        let reg = registry_with(state_for(pkg, inputs, &["src/**/*.ts"]), "build");

        let dirty = dirty_names(&reg, &HashSet::from([input]));
        assert!(dirty.is_empty(), "unchanged input must not dirty");
    }

    #[test]
    fn changed_content_dirties_and_touch_only_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/lib.ts");
        write_file(&input, b"hello");
        let prior = fingerprint_of(&input);
        let inputs = HashMap::from([(input.clone(), Some(prior.clone()))]);
        let reg = registry_with(state_for(pkg, inputs, &["src/**/*.ts"]), "build");

        // Real content change -> dirty.
        write_file(&input, b"changed contents!");
        let dirty = dirty_names(&reg, &HashSet::from([input.clone()]));
        assert_eq!(dirty, HashSet::from([PackageName::from("pkg")]));

        // Touch-only: same size + same hash but bumped mtime -> NOT dirty.
        let same = b"same size string";
        write_file(&input, same);
        let cur = fingerprint_of(&input);
        // Force a differing mtime by rewriting the stored fingerprint to an older mtime
        // while keeping size+hash identical to the on-disk file.
        {
            let mut states = reg.lock().unwrap();
            let st = states.get_mut(&TaskId::new("pkg", "build")).unwrap();
            st.inputs.insert(
                input.clone(),
                Some(InputFingerprint {
                    mtime_ns: cur.mtime_ns - 1,
                    size: cur.size,
                    hash: cur.hash,
                }),
            );
        }
        let dirty = dirty_names(&reg, &HashSet::from([input]));
        assert!(dirty.is_empty(), "touch-only (same hash) must not dirty");
    }

    #[test]
    fn new_file_matching_input_glob_dirties() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        // No known inputs yet, but a glob is registered.
        let reg = registry_with(state_for(pkg, HashMap::new(), &["src/**/*.ts"]), "build");
        let new_file = pkg.join("src/new.ts");
        write_file(&new_file, b"export const x = 1;");

        let dirty = dirty_names(&reg, &HashSet::from([new_file]));
        assert_eq!(dirty, HashSet::from([PackageName::from("pkg")]));
    }

    #[test]
    fn output_path_not_matching_input_glob_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let reg = registry_with(state_for(pkg, HashMap::new(), &["src/**/*.ts"]), "build");
        // A restored build output / staging path — not an input.
        let output = pkg.join("dist/index.js");
        write_file(&output, b"compiled");
        let staging = pkg.join("blob-restore-meta-abc/dist/index.js");
        write_file(&staging, b"restored");

        let dirty = dirty_names(&reg, &HashSet::from([output, staging]));
        assert!(
            dirty.is_empty(),
            "non-input paths must not dirty (loop-break)"
        );
    }

    #[test]
    fn registration_from_record_populates_inputs_and_globs() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/a.ts");
        write_file(&input, b"a");
        let fp = fingerprint_of(&input);

        let record = TaskRunRecord {
            schema_version: luchta_cache::SCHEMA_VERSION_V6,
            task_spec_hash: [0; 32],
            input_patterns: vec!["src/**/*.ts".to_string()],
            inputs: vec![FileEntry {
                path: "src/a.ts".to_string(),
                size: fp.size,
                mtime_ns: fp.mtime_ns,
                hash: fp.hash,
                absent: false,
            }],
            output_patterns: vec!["dist/**".to_string()],
            outputs: vec![],
            detected_input_patterns: true,
            detected_output_patterns: true,
            outputs_hash: [0; 32],
            env_hash: [0; 32],
            pkg_dep_hash: [0; 32],
            dep_outputs: std::collections::BTreeMap::new(),
            exit_status: 0,
            succeeded: true,
            start_unix_ms: 0,
            end_unix_ms: 1,
            reports: vec![],
            cache_nonce: None,
            run_reason: None,
        };

        let reg = empty_task_watch_registry();
        register_task_watch_state(
            &reg,
            &TaskId::new("pkg", "build"),
            PackageName::from("pkg"),
            pkg.to_path_buf(),
            &record,
        )
        .expect("register");

        // Registered input, unchanged -> not dirty.
        assert!(dirty_names(&reg, &HashSet::from([input.clone()])).is_empty());
        // New file under the registered glob -> dirty.
        let new_file = pkg.join("src/b.ts");
        write_file(&new_file, b"b");
        assert_eq!(
            dirty_names(&reg, &HashSet::from([new_file])),
            HashSet::from([PackageName::from("pkg")])
        );
    }

    /// The state of `packages/pkg` in the worktree `root`, with one input.
    fn registry_with_outside_input(
        root: &Path,
        pattern: &str,
        entry: FileEntry,
    ) -> TaskWatchRegistry {
        let package_dir = root.join("packages/pkg");
        let patterns = [pattern.to_string()];
        let state =
            TaskWatchState::new("pkg".into(), package_dir, &patterns, &[], &[entry]).unwrap();
        registry_with(state, "build")
    }

    /// Recorded inputs are relative to the git worktree, not to the package.
    #[test]
    fn input_from_another_package_dirties_only_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        write_file(&dir.path().join(".git/HEAD"), b"ref: refs/heads/main\n");
        let input = dir.path().join("packages/dep/package.json");
        write_file(&input, b"{}");
        let fingerprint = fingerprint_of(&input);
        let entry = FileEntry {
            path: "packages/dep/package.json".to_string(),
            size: fingerprint.size,
            mtime_ns: fingerprint.mtime_ns,
            hash: fingerprint.hash,
            absent: false,
        };
        let reg = registry_with_outside_input(dir.path(), "^package.json", entry);
        let dirty = || dirty_names(&reg, &HashSet::from([input.clone()]));

        assert_eq!(dirty(), HashSet::new());
        write_file(&input, b"{\"version\":\"1.0.1\"}");
        assert_eq!(dirty(), HashSet::from([PackageName::from("pkg")]));
        assert_eq!(dirty(), HashSet::new());
    }

    /// A file in the package that no input pattern names is the target of a
    /// symlinked input.
    #[test]
    fn only_a_file_that_an_input_pattern_names_counts_as_the_packages_own() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["src/a.ts", "target.txt"].map(|file| dir.path().join(file));
        let mut inputs = HashMap::new();
        for file in &files {
            write_file(file, b"1");
            inputs.insert(file.clone(), Some(fingerprint_of(file)));
            write_file(file, b"2");
        }
        let reg = registry_with(state_for(dir.path(), inputs, &["src/**"]), "build");
        let dirty = |file: &PathBuf| {
            let dirty = dirty_packages_for_changes(&reg, &HashSet::from([file.clone()]));
            (dirty.by_own_file.len(), dirty.by_outside_file.len())
        };
        assert_eq!(files.each_ref().map(dirty), [(1, 0), (0, 1)]);

        // Without patterns every file in the package is an input.
        let state = state_for(dir.path(), HashMap::new(), &[]);
        let reg = registry_with(state, "build");
        let changed = HashSet::from([files[1].clone()]);
        assert_eq!(
            dirty_packages_for_changes(&reg, &changed).by_own_file.len(),
            1
        );
    }

    /// No glob finds a file outside the package, so its path has to be kept.
    #[test]
    fn missing_input_from_another_package_dirties_when_it_appears() {
        let dir = tempfile::tempdir().unwrap();
        // A linked worktree and a submodule have a `.git` file.
        write_file(&dir.path().join(".git"), b"gitdir: elsewhere\n");
        let input = dir.path().join("tsconfig.json");
        let entry = FileEntry {
            path: "tsconfig.json".to_string(),
            size: 0,
            mtime_ns: 0,
            hash: [0; 32],
            absent: true,
        };
        let reg = registry_with_outside_input(dir.path(), "#tsconfig.json", entry);
        let dirty = || dirty_packages_for_changes(&reg, &HashSet::from([input.clone()]));
        let is_dirty = || dirty().by_outside_file.contains(&PackageName::from("pkg"));

        assert!(!is_dirty(), "still missing");
        write_file(&input, b"{}");
        assert!(is_dirty(), "created");
        fs::remove_file(&input).expect("delete input");
        assert!(is_dirty(), "deleted");
        assert!(!is_dirty(), "still deleted");
        write_file(&input, b"{}");
        assert!(is_dirty(), "restored");
    }

    #[test]
    fn second_distinct_change_re_dirties() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/lib.ts");
        write_file(&input, b"v1");
        let inputs = HashMap::from([(input.clone(), Some(fingerprint_of(&input)))]);
        let reg = registry_with(state_for(pkg, inputs, &["src/**/*.ts"]), "build");

        write_file(&input, b"v2 longer");
        assert_eq!(
            dirty_names(&reg, &HashSet::from([input.clone()])),
            HashSet::from([PackageName::from("pkg")])
        );
        // Fingerprint was refreshed; a second distinct edit dirties again.
        write_file(&input, b"v3 even longer!");
        assert_eq!(
            dirty_names(&reg, &HashSet::from([input])),
            HashSet::from([PackageName::from("pkg")])
        );
    }

    #[test]
    fn deleted_known_input_dirties() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/lib.ts");
        write_file(&input, b"hello");
        let inputs = HashMap::from([(input.clone(), Some(fingerprint_of(&input)))]);
        let reg = registry_with(state_for(pkg, inputs, &["src/**/*.ts"]), "build");

        fs::remove_file(&input).expect("delete input");
        let dirty = dirty_names(&reg, &HashSet::from([input.clone()]));
        assert_eq!(dirty, HashSet::from([PackageName::from("pkg")]));
        // The deleted path is dropped from the registry.
        let states = reg.lock().unwrap();
        assert!(!states
            .get(&TaskId::new("pkg", "build"))
            .unwrap()
            .inputs
            .contains_key(&input));
    }

    #[test]
    fn undeclared_input_task_dirties_on_any_non_output_change() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        // No input globs, no known inputs, but output globs declared.
        let reg = registry_with(
            state_with_outputs(pkg, HashMap::new(), &[], &["dist/**"]),
            "build",
        );

        // A source-like change with no declared inputs -> conservatively dirty.
        let src = pkg.join("src/main.ts");
        write_file(&src, b"code");
        assert_eq!(
            dirty_names(&reg, &HashSet::from([src])),
            HashSet::from([PackageName::from("pkg")])
        );

        // But a change to this task's OWN output must NOT dirty it (loop-break for
        // undeclared-input tasks whose restore writes outputs into the package dir).
        let out = pkg.join("dist/index.js");
        write_file(&out, b"restored");
        assert!(
            dirty_names(&reg, &HashSet::from([out])).is_empty(),
            "output change must not dirty an undeclared-input task"
        );
    }

    #[test]
    fn output_matching_input_glob_is_not_dirtied() {
        // Task whose input glob would ALSO match its output (e.g. **/*.js), but the
        // output globs take precedence, preventing a restore-output loop.
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let reg = registry_with(
            state_with_outputs(pkg, HashMap::new(), &["**/*.js"], &["dist/**"]),
            "build",
        );
        let restored_output = pkg.join("dist/index.js");
        write_file(&restored_output, b"restored");

        assert!(
            dirty_names(&reg, &HashSet::from([restored_output])).is_empty(),
            "a path matching output globs must never dirty, even if it matches input globs"
        );
    }

    #[test]
    fn transient_unreadable_known_input_does_not_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let pkg = dir.path();
        let input = pkg.join("src/lib.ts");
        write_file(&input, b"hello");
        let inputs = HashMap::from([(input.clone(), Some(fingerprint_of(&input)))]);
        let reg = registry_with(state_for(pkg, inputs, &["src/**/*.ts"]), "build");

        // Directly exercise the probe/decision split: an Unknown probe (transient
        // read failure, NOT a deletion) must not be treated as a change.
        {
            let mut states = reg.lock().unwrap();
            let st = states.get_mut(&TaskId::new("pkg", "build")).unwrap();
            assert!(!task_dirtied_by_path(st, &input, &PathProbe::Unknown));
            // State is untouched: the input is still tracked.
            assert!(st.inputs.contains_key(&input));
        }
    }
}
