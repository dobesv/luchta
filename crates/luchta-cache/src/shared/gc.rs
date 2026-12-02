use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use walkdir::WalkDir;

use crate::shared::entry_meta::ENTRY_META_FILE_EXTENSION;
use crate::shared::paths::{is_shard_dir_name, ARCHIVE_FILE_EXTENSION};
use crate::shared::snapshot::SNAPSHOT_FILE_EXTENSION;
use crate::shared::{atomic_write, SharedCachePaths};

#[cfg(test)]
use crate::shared::{derive_input_key, restore_blob, SnapshotEntry, SnapshotStore};

/// Default shared-cache retention window. P6.1 makes this env-configurable.
pub const DEFAULT_GC_RETENTION: Duration = Duration::from_secs(14 * 24 * 60 * 60);
/// Default throttle window for opportunistic GC runs.
pub const DEFAULT_GC_THROTTLE: Duration = Duration::from_secs(24 * 60 * 60);
/// Marker file for the GC throttle.
const GC_MARKER_NAME: &str = ".gc-marker";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GcStats {
    pub snapshots_deleted: u64,
    pub blobs_deleted: u64,
    pub cache_file_blobs_deleted: u64,
    pub entries_deleted: usize,
    pub bytes_freed: u64,
}

#[must_use]
pub fn run_gc(paths: &SharedCachePaths, retention: Duration) -> GcStats {
    let now = SystemTime::now();
    let mut stats = GcStats::default();

    gc_snapshot_dir(paths, retention, now, &mut stats);
    gc_blob_dir(paths, retention, now, &mut stats);
    gc_cache_file_blob_dir(paths, retention, now, &mut stats);
    gc_entries_dir(paths, retention, now, &mut stats);

    stats
}

pub fn maybe_run_gc(
    paths: &SharedCachePaths,
    retention: Duration,
    throttle: Duration,
) -> Option<GcStats> {
    if !should_run_marked(paths, GC_MARKER_NAME, throttle, SystemTime::now()) {
        return None;
    }

    let stats = run_gc(paths, retention);
    let _ = write_marker(paths, GC_MARKER_NAME, SystemTime::now());
    Some(stats)
}

fn gc_snapshot_dir(
    paths: &SharedCachePaths,
    retention: Duration,
    now: SystemTime,
    stats: &mut GcStats,
) {
    let entries = match fs::read_dir(&paths.snapshots_dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let path = entry.path();

        if path.is_dir() {
            gc_snapshot_commit_dir(&path, retention, now, stats);
        }
    }
}

fn gc_snapshot_commit_dir(path: &Path, retention: Duration, now: SystemTime, stats: &mut GcStats) {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return,
    };

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        let shard_path = entry.path();

        if !shard_path.is_file() {
            continue;
        }
        if shard_path.extension().and_then(|ext| ext.to_str()) != Some(SNAPSHOT_FILE_EXTENSION) {
            continue;
        }
        if !is_older_than(&shard_path, retention, now) {
            continue;
        }

        delete_snapshot_file(&shard_path, stats);
    }

    prune_empty_dir(path);
}

fn delete_snapshot_file(path: &Path, stats: &mut GcStats) {
    let snapshot_bytes = file_len(path);
    if remove_file_if_exists(path) {
        stats.snapshots_deleted += 1;
        stats.bytes_freed = stats.bytes_freed.saturating_add(snapshot_bytes);
    }
}

/// Deepest level of a sharded family: `ab/cd/<hash>.<ext>` is depth 3.
const SHARDED_FAMILY_DEPTH: usize = 3;

/// Objects deleted from one sharded family directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct FamilyGc {
    deleted: u64,
    bytes_freed: u64,
}

fn gc_blob_dir(
    paths: &SharedCachePaths,
    retention: Duration,
    now: SystemTime,
    stats: &mut GcStats,
) {
    // Age-based MVP, not reachability-based. Safe because shared cache readers
    // already treat missing blobs as cache misses and rerun task.
    let family = gc_sharded_family(&paths.blobs_dir, is_archive_file, retention, now);
    stats.blobs_deleted += family.deleted;
    stats.bytes_freed = stats.bytes_freed.saturating_add(family.bytes_freed);
}

fn gc_cache_file_blob_dir(
    paths: &SharedCachePaths,
    retention: Duration,
    now: SystemTime,
    stats: &mut GcStats,
) {
    let family = gc_sharded_family(&paths.cache_files_dir, is_archive_file, retention, now);
    stats.cache_file_blobs_deleted += family.deleted;
    stats.bytes_freed = stats.bytes_freed.saturating_add(family.bytes_freed);
}

fn gc_entries_dir(
    paths: &SharedCachePaths,
    retention: Duration,
    now: SystemTime,
    stats: &mut GcStats,
) {
    // Age-based, like blobs. A reader that loses the race treats the
    // missing meta as a cache miss and reruns the task.
    let family = gc_sharded_family(&paths.entries_dir, is_entry_meta_file, retention, now);
    stats.entries_deleted += usize::try_from(family.deleted).unwrap_or(usize::MAX);
    stats.bytes_freed = stats.bytes_freed.saturating_add(family.bytes_freed);
}

/// Deletes expired objects from a family laid out by `sharded_key`
/// (`<family>/ab/cd/<hash>.<ext>`) and removes shard directories left empty.
///
/// Objects at depth 1 are flat keys from before #1196. They're expired the
/// same way so an upgraded cache doesn't keep them forever; files `is_object`
/// rejects (legacy `.bin` entries, in-flight `.tmp` writes) are left alone.
fn gc_sharded_family(
    family_dir: &Path,
    is_object: fn(&Path) -> bool,
    retention: Duration,
    now: SystemTime,
) -> FamilyGc {
    let mut family = FamilyGc::default();
    // Directories that still hold something after this pass. The walk yields
    // a directory after its contents, so one missing from this set was seen
    // empty or emptied by us, and only then is `remove_dir` worth a syscall.
    let mut occupied = HashSet::new();
    sharded_family_entries(family_dir).for_each(|entry| {
        let path = entry.path();
        let gone = if entry.file_type().is_dir() {
            !occupied.remove(path) && prune_shard_dir(&entry)
        } else {
            gc_object(&mut family, path, is_object, retention, now)
        };
        if let Some(parent) = path.parent().filter(|_| !gone) {
            occupied.insert(parent.to_path_buf());
        }
    });
    family
}

/// Walks a family directory down to its objects, yielding each shard
/// directory after its contents so it can be pruned once emptied.
///
/// GC is best-effort, so walk errors are skipped rather than reported. That
/// covers the case AGENTS.md (#950) calls out: entries vanishing below the
/// root while a concurrent GC or writer is working in the same shard. A
/// missing family root yields nothing.
fn sharded_family_entries(family_dir: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(family_dir)
        .min_depth(1)
        .max_depth(SHARDED_FAMILY_DEPTH)
        .contents_first(true)
        .into_iter()
        .filter_map(Result::ok)
}

/// What GC does with one file in a family directory.
enum ObjectState {
    /// Not an object, not old enough, or unreadable: leave it.
    Keep,
    /// Already removed, usually by a concurrent GC after our directory read.
    Gone,
    Expired {
        bytes: u64,
    },
}

/// Expires `path` if it's a stale object. Returns true once the file is gone,
/// whether this call removed it or a concurrent GC got there first.
fn gc_object(
    family: &mut FamilyGc,
    path: &Path,
    is_object: fn(&Path) -> bool,
    retention: Duration,
    now: SystemTime,
) -> bool {
    let state = object_state(path, is_object, retention, now);
    expire_object(family, path, state)
}

fn object_state(
    path: &Path,
    is_object: fn(&Path) -> bool,
    retention: Duration,
    now: SystemTime,
) -> ObjectState {
    if !is_object(path) {
        return ObjectState::Keep;
    }
    match fs::metadata(path) {
        Ok(metadata) => metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .filter(|age| *age >= retention)
            .map_or(ObjectState::Keep, |_| ObjectState::Expired {
                bytes: metadata.len(),
            }),
        // A dangling symlink also stats as NotFound but is still there.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::symlink_metadata(path).map_or(ObjectState::Gone, |_| ObjectState::Keep)
        }
        Err(_) => ObjectState::Keep,
    }
}

fn expire_object(family: &mut FamilyGc, path: &Path, state: ObjectState) -> bool {
    let bytes = match state {
        ObjectState::Keep => return false,
        ObjectState::Gone => return true,
        ObjectState::Expired { bytes } => bytes,
    };
    match fs::remove_file(path) {
        Ok(()) => {
            family.deleted += 1;
            family.bytes_freed = family.bytes_freed.saturating_add(bytes);
            true
        }
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

/// Removes an empty `ab` or `ab/cd` shard directory, returning true once it's
/// gone. The family root is never yielded by the walk, and directories that
/// don't look like shards (such as a `remote-pull-*` staging dir) are kept.
fn prune_shard_dir(entry: &walkdir::DirEntry) -> bool {
    let is_shard = entry.depth() < SHARDED_FAMILY_DEPTH
        && entry.file_name().to_str().is_some_and(is_shard_dir_name);
    if !is_shard {
        return false;
    }
    // Fails harmlessly when a writer has put something in it meanwhile; a
    // concurrent GC removing it first counts as gone.
    match fs::remove_dir(entry.path()) {
        Ok(()) => true,
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    }
}

fn is_archive_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_suffix(ARCHIVE_FILE_EXTENSION))
        .is_some_and(|stem| stem.ends_with('.'))
}

fn is_entry_meta_file(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str()) == Some(ENTRY_META_FILE_EXTENSION)
}

/// True if `throttle` has elapsed since the marker named `marker_name` was
/// last stamped (or if it has never been stamped).
fn should_run_marked(
    paths: &SharedCachePaths,
    marker_name: &str,
    throttle: Duration,
    now: SystemTime,
) -> bool {
    let path = marker_path(paths, marker_name);
    match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => elapsed_at_least(modified, throttle, now),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(_) => true,
    }
}

fn write_marker(paths: &SharedCachePaths, marker_name: &str, now: SystemTime) -> io::Result<()> {
    let timestamp = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        .to_string();
    atomic_write(&marker_path(paths, marker_name), timestamp.as_bytes()).map_err(io::Error::other)
}

fn marker_path(paths: &SharedCachePaths, marker_name: &str) -> PathBuf {
    paths.root.join(marker_name)
}

fn is_older_than(path: &Path, retention: Duration, now: SystemTime) -> bool {
    let modified = match fs::metadata(path).and_then(|metadata| metadata.modified()) {
        Ok(modified) => modified,
        Err(_) => return false,
    };
    elapsed_at_least(modified, retention, now)
}

fn elapsed_at_least(earlier: SystemTime, threshold: Duration, now: SystemTime) -> bool {
    now.duration_since(earlier)
        .map(|elapsed| elapsed >= threshold)
        .unwrap_or(false)
}

fn file_len(path: &Path) -> u64 {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

fn prune_empty_dir(path: &Path) {
    if !dir_is_empty(path) {
        return;
    }
    let _ = fs::remove_dir(path);
}

fn dir_is_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(_) => false,
    }
}

fn remove_file_if_exists(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::tests::write_fixture;
    use crate::shared::{open_shared_paths, write_outputs_blob};
    use filetime::FileTime;
    use std::sync::Arc;
    use std::thread;
    use tempfile::{tempdir, TempDir};

    fn entry_for(task_id: &str, outputs_hash: [u8; 32]) -> SnapshotEntry {
        let task_spec_hash = [1; 32];
        let env_hash = [2; 32];
        let pkg_dep_hash = [3; 32];
        SnapshotEntry {
            task_id: task_id.to_owned(),
            input_key: derive_input_key(task_spec_hash, env_hash, pkg_dep_hash, [0; 32], [0; 32]),
            outputs_hash,
            task_spec_hash,
            env_hash,
            pkg_dep_hash,
            duration_ms: 199,
            output_bytes: 15,
            cached_at_unix_ms: 1,
            tool_version: None,
            inline_meta: None,
            duration_trusted: true,
        }
    }

    fn write_snapshot(
        paths: &SharedCachePaths,
        commit_key: &str,
        outputs_hash: [u8; 32],
    ) -> PathBuf {
        let store = SnapshotStore::new(paths.clone());
        let result = store.merge_entry(commit_key, entry_for("pkg#build", outputs_hash));
        assert!(matches!(result, crate::shared::MergeResult::Inserted));
        let shard_dir = paths.snapshots_dir.join(commit_key);
        let mut entries = fs::read_dir(&shard_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension().and_then(|ext| ext.to_str()) == Some(SNAPSHOT_FILE_EXTENSION)
            })
            .collect::<Vec<_>>();
        entries.sort();
        entries.into_iter().next().unwrap()
    }

    fn write_blob_fixture(
        paths: &SharedCachePaths,
        package_dir: &Path,
        outputs_hash: [u8; 32],
    ) -> PathBuf {
        let output_rel = PathBuf::from("dist/out.txt");
        let output_path = package_dir.join(&output_rel);
        fs::create_dir_all(output_path.parent().unwrap()).unwrap();
        fs::write(&output_path, b"shared blob data").unwrap();
        let result = write_outputs_blob(
            paths,
            &outputs_hash,
            package_dir,
            &[output_rel],
            1024 * 1024,
        )
        .unwrap();
        assert!(matches!(result, crate::shared::BlobWriteResult::Written));
        crate::shared::blob_path(paths, &outputs_hash)
    }

    #[test]
    fn run_gc_deletes_only_old_postcard_shard_at_same_stem() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let old_snapshot = write_snapshot(&paths, "old-commit", [9; 32]);
        let merged_sidecar = old_snapshot.with_extension("merged");
        fs::write(&merged_sidecar, b"older-shard\n").unwrap();
        let old_bincode = old_snapshot.with_extension("bincode");
        let legacy = include_bytes!("../../tests/fixtures/legacy-bincode/shard.bincode");
        fs::write(&old_bincode, legacy).unwrap();
        let snapshot_bytes = file_len(&old_snapshot);

        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&old_snapshot, stale);
        set_mtime(&merged_sidecar, stale);
        set_mtime(&old_bincode, stale);

        let stats = run_gc(&paths, Duration::from_secs(24 * 60 * 60));

        assert_eq!(stats.snapshots_deleted, 1);
        assert_eq!(stats.blobs_deleted, 0);
        assert_eq!(stats.bytes_freed, snapshot_bytes);
        assert!(!old_snapshot.exists());
        assert_eq!(fs::read(merged_sidecar).unwrap(), b"older-shard\n");
        assert_eq!(fs::read(old_bincode).unwrap(), legacy);
    }

    #[test]
    fn run_gc_prunes_empty_commit_dir_after_shard_deletion() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let old_snapshot = write_snapshot(&paths, "old-commit", [9; 32]);
        let commit_dir = old_snapshot.parent().unwrap().to_path_buf();
        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&old_snapshot, stale);

        let stats = run_gc(&paths, Duration::from_secs(24 * 60 * 60));

        assert_eq!(stats.snapshots_deleted, 1);
        assert!(!commit_dir.exists());
    }

    #[test]
    fn run_gc_preserves_old_flat_snapshot_file() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let legacy_snapshot = paths.snapshots_dir.join("legacy-commit.bincode");
        let legacy = include_bytes!("../../tests/fixtures/legacy-bincode/shard.bincode");
        fs::write(&legacy_snapshot, legacy).unwrap();
        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&legacy_snapshot, stale);

        let stats = run_gc(&paths, Duration::from_secs(24 * 60 * 60));

        assert_eq!(stats, GcStats::default());
        assert_eq!(fs::read(legacy_snapshot).unwrap(), legacy);
    }

    #[test]
    fn run_gc_deletes_old_snapshots_and_blobs() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let package_dir = temp_dir.path().join("pkg");
        fs::create_dir_all(&package_dir).unwrap();

        let old_snapshot = write_snapshot(&paths, "old-commit", [9; 32]);
        let old_blob = write_blob_fixture(&paths, &package_dir, [8; 32]);
        let old_cache_file_blob = crate::shared::cache_file_blob_path(&paths, &[11; 32]);
        write_fixture(&old_cache_file_blob, b"old cache-file blob");

        let recent_snapshot = write_snapshot(&paths, "recent-commit", [10; 32]);
        let recent_blob = crate::shared::blob_path(&paths, &[12; 32]);
        write_fixture(&recent_blob, b"recent blob");
        let recent_cache_file_blob = crate::shared::cache_file_blob_path(&paths, &[13; 32]);
        write_fixture(&recent_cache_file_blob, b"recent cache-file blob");

        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&old_snapshot, stale);
        set_mtime(&old_blob, stale);
        set_mtime(&old_cache_file_blob, stale);

        let stats = run_gc(&paths, Duration::from_secs(24 * 60 * 60));

        assert_eq!(stats.snapshots_deleted, 1);
        assert_eq!(stats.blobs_deleted, 1);
        assert_eq!(stats.cache_file_blobs_deleted, 1);
        assert!(stats.bytes_freed > 0);
        assert!(!old_snapshot.exists());
        assert!(!old_snapshot.parent().unwrap().exists());
        assert!(!old_blob.exists());
        assert!(!old_cache_file_blob.exists());
        assert!(recent_snapshot.exists());
        assert!(recent_blob.exists());
        assert!(recent_cache_file_blob.exists());
    }

    #[test]
    fn maybe_run_gc_throttles_back_to_back_runs() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let package_dir = temp_dir.path().join("pkg");
        fs::create_dir_all(&package_dir).unwrap();
        let old_blob = write_blob_fixture(&paths, &package_dir, [7; 32]);
        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&old_blob, stale);

        let first = maybe_run_gc(
            &paths,
            Duration::from_secs(24 * 60 * 60),
            Duration::from_secs(24 * 60 * 60),
        );
        let second = maybe_run_gc(
            &paths,
            Duration::from_secs(24 * 60 * 60),
            Duration::from_secs(24 * 60 * 60),
        );

        assert!(first.is_some());
        assert!(second.is_none());
        assert!(marker_path(&paths, GC_MARKER_NAME).exists());
    }

    #[test]
    fn reader_hitting_gcd_shard_degrades_to_miss_not_error() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let commit_key = "commit-race";
        let outputs_hash = [6; 32];
        let snapshot_path = write_snapshot(&paths, commit_key, outputs_hash);

        assert!(SnapshotStore::new(paths.clone()).load(commit_key).is_some());
        assert!(remove_file_if_exists(&snapshot_path));
        prune_empty_dir(snapshot_path.parent().unwrap());

        let loaded = SnapshotStore::new(paths.clone()).load(commit_key);
        assert!(loaded.is_none());
    }

    #[test]
    fn concurrent_reader_racing_gc_degrades_to_miss_not_panic() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let package_dir = temp_dir.path().join("pkg");
        fs::create_dir_all(&package_dir).unwrap();
        let commit_key = "commit-race";
        let outputs_hash = [6; 32];
        let snapshot_path = write_snapshot(&paths, commit_key, outputs_hash);
        let blob_path = write_blob_fixture(&paths, &package_dir, outputs_hash);
        let stale = SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60);
        set_mtime(&snapshot_path, stale);
        set_mtime(&blob_path, stale);

        let reader_paths = Arc::new(paths.clone());
        let reader_package_dir = package_dir.clone();
        let reader = thread::spawn(move || {
            let store = SnapshotStore::new((*reader_paths).clone());
            for _ in 0..200 {
                let _ = store.load(commit_key);
                let result = restore_blob(
                    &reader_paths,
                    &outputs_hash,
                    &reader_package_dir,
                    &reader_package_dir.parent().unwrap().join(".luchta/tmp"),
                )
                .expect("blob reader should tolerate missing blobs");
                assert!(matches!(
                    result,
                    crate::shared::BlobReadResult::Restored
                        | crate::shared::BlobReadResult::Missing
                        | crate::shared::BlobReadResult::Corrupt
                ));
            }
        });

        let stats = run_gc(&paths, Duration::from_secs(24 * 60 * 60));
        reader.join().unwrap();

        assert!(stats.snapshots_deleted <= 1);
        assert!(stats.blobs_deleted <= 1);
    }

    #[test]
    fn run_gc_deletes_only_old_postcard_entry_at_same_key() {
        let temp = TempDir::new().unwrap();
        let paths = crate::shared::paths::open_shared_paths(temp.path()).unwrap();
        let input_key = [3; 32];
        let legacy_path = paths
            .entries_dir
            .join(format!("{}.bin", crate::shared::hex_hash(input_key)));
        let legacy = include_bytes!("../../tests/fixtures/legacy-bincode/entry.bin");
        fs::write(&legacy_path, legacy).unwrap();

        let meta = crate::shared::EntryMeta {
            schema_version: crate::shared::ENTRY_META_SCHEMA_VERSION,
            outputs_hash: [1; 32],
            has_outputs: false,
            record: vec![0],
            stdout: Vec::new(),
            stderr: Vec::new(),
            reports: Vec::new(),
        };
        crate::shared::write_entry_meta(&paths, &input_key, &meta).unwrap();

        let path = crate::shared::entry_meta_path(&paths, &input_key);
        let stale = SystemTime::now() - Duration::from_secs(60 * 60 * 24 * 30);
        set_mtime(&path, stale);
        set_mtime(&legacy_path, stale);

        let stats = run_gc(&paths, Duration::from_secs(60 * 60 * 24 * 7));

        assert_eq!(stats.entries_deleted, 1);
        assert!(!path.exists());
        assert_eq!(fs::read(legacy_path).unwrap(), legacy);
    }

    #[test]
    fn run_gc_keeps_recent_entry_meta() {
        let temp = TempDir::new().unwrap();
        let paths = crate::shared::paths::open_shared_paths(temp.path()).unwrap();
        let input_key = [13_u8; 32];

        let meta = crate::shared::EntryMeta {
            schema_version: crate::shared::ENTRY_META_SCHEMA_VERSION,
            outputs_hash: [1; 32],
            has_outputs: false,
            record: vec![0],
            stdout: Vec::new(),
            stderr: Vec::new(),
            reports: Vec::new(),
        };
        crate::shared::write_entry_meta(&paths, &input_key, &meta).unwrap();

        let stats = run_gc(&paths, Duration::from_secs(60 * 60 * 24 * 7));

        assert_eq!(stats.entries_deleted, 0);
        assert!(crate::shared::entry_meta_path(&paths, &input_key).exists());
    }

    fn stale() -> SystemTime {
        SystemTime::now() - Duration::from_secs(3 * 24 * 60 * 60)
    }

    fn day() -> Duration {
        Duration::from_secs(24 * 60 * 60)
    }

    /// A hash whose sharded key starts with `first/second/`.
    fn hash_with_prefix(first: u8, second: u8, fill: u8) -> [u8; 32] {
        let mut hash = [fill; 32];
        hash[0] = first;
        hash[1] = second;
        hash
    }

    #[test]
    fn run_gc_deletes_expired_sharded_objects_and_prunes_empty_shard_dirs() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let old_hash = hash_with_prefix(0xab, 0xcd, 1);
        let kept_hash = hash_with_prefix(0xab, 0xef, 2);
        let old_blob = crate::shared::blob_path(&paths, &old_hash);
        let kept_blob = crate::shared::blob_path(&paths, &kept_hash);
        let old_cache_file = crate::shared::cache_file_blob_path(&paths, &old_hash);
        let old_entry = crate::shared::entry_meta_path(&paths, &old_hash);
        for path in [&old_blob, &kept_blob, &old_cache_file, &old_entry] {
            write_fixture(path, b"fixture");
        }
        for path in [&old_blob, &old_cache_file, &old_entry] {
            set_mtime(path, stale());
        }

        let stats = run_gc(&paths, day());

        assert_eq!(stats.blobs_deleted, 1);
        assert_eq!(stats.cache_file_blobs_deleted, 1);
        assert_eq!(stats.entries_deleted, 1);
        assert_eq!(stats.bytes_freed, 3 * b"fixture".len() as u64);
        assert!(!old_blob.exists());
        assert!(kept_blob.exists());
        // `blobs/ab/cd` is empty and goes; `blobs/ab` still holds `ef/`.
        assert!(!paths.blobs_dir.join("ab").join("cd").exists());
        assert!(paths.blobs_dir.join("ab").join("ef").exists());
        // Both levels go when the whole `ab/` subtree empties out.
        assert!(!paths.cache_files_dir.join("ab").exists());
        assert!(!paths.entries_dir.join("ab").exists());
        // Family roots are never pruned, even when empty.
        assert!(paths.blobs_dir.is_dir());
        assert!(paths.cache_files_dir.is_dir());
        assert!(paths.entries_dir.is_dir());
    }

    #[test]
    fn run_gc_expires_flat_pre_sharding_objects() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let hex = crate::shared::hex_hash([5; 32]);
        let flat_blob = paths.blobs_dir.join(format!("{hex}.tar.zst"));
        let flat_cache_file = paths.cache_files_dir.join(format!("{hex}.tar.zst"));
        let flat_entry = paths.entries_dir.join(format!("{hex}.postcard"));
        let recent_flat_blob = paths.blobs_dir.join("recent.tar.zst");
        for path in [&flat_blob, &flat_cache_file, &flat_entry, &recent_flat_blob] {
            write_fixture(path, b"flat");
        }
        for path in [&flat_blob, &flat_cache_file, &flat_entry] {
            set_mtime(path, stale());
        }

        let stats = run_gc(&paths, day());

        assert_eq!(stats.blobs_deleted, 1);
        assert_eq!(stats.cache_file_blobs_deleted, 1);
        assert_eq!(stats.entries_deleted, 1);
        assert!(!flat_blob.exists());
        assert!(!flat_cache_file.exists());
        assert!(!flat_entry.exists());
        assert!(recent_flat_blob.exists());
    }

    #[test]
    fn run_gc_keeps_unrecognised_files_and_non_shard_dirs() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let shard = paths.blobs_dir.join("ab").join("cd");
        let in_flight = shard.join("blob.tar.zst.123.0.tmp");
        write_fixture(&in_flight, b"partial");
        set_mtime(&in_flight, stale());
        let pull_dir = paths
            .entries_dir
            .join("ab")
            .join("cd")
            .join("remote-pull-x");
        fs::create_dir_all(&pull_dir).unwrap();
        let odd_dir = paths.cache_files_dir.join("not-a-shard");
        fs::create_dir_all(&odd_dir).unwrap();

        let stats = run_gc(&paths, day());

        assert_eq!(stats, GcStats::default());
        assert!(in_flight.exists());
        assert!(pull_dir.exists());
        assert!(odd_dir.exists());
    }

    #[test]
    fn concurrent_gc_runs_race_on_the_same_shard_dirs() {
        // Every blob shares `blobs/ab/cd`, and a barrier releases all runs at
        // once, so they race to delete the same files and then to prune the
        // same parent directories. Losers see NotFound on files, on
        // `remove_dir`, and on reading a shard another run already removed.
        const RUNS: usize = 8;
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let blobs = (0..64_u8)
            .map(|index| crate::shared::blob_path(&paths, &hash_with_prefix(0xab, 0xcd, index)))
            .collect::<Vec<_>>();
        for blob in &blobs {
            assert_eq!(
                blob.parent().unwrap(),
                paths.blobs_dir.join("ab").join("cd")
            );
            write_fixture(blob, b"blob");
            set_mtime(blob, stale());
        }

        let barrier = Arc::new(std::sync::Barrier::new(RUNS));
        let runs = (0..RUNS)
            .map(|_| {
                let paths = paths.clone();
                let barrier = Arc::clone(&barrier);
                thread::spawn(move || {
                    barrier.wait();
                    run_gc(&paths, day())
                })
            })
            .collect::<Vec<_>>();
        let deleted: u64 = runs
            .into_iter()
            .map(|run| run.join().unwrap().blobs_deleted)
            .sum();

        // Each blob is counted by exactly the run that removed it.
        assert_eq!(deleted, blobs.len() as u64);
        assert!(blobs.iter().all(|blob| !blob.exists()));
        // Some run emptied `ab/cd` and then `ab`; the family root stays.
        assert!(paths.blobs_dir.is_dir());
        assert_eq!(fs::read_dir(&paths.blobs_dir).unwrap().count(), 0);
    }

    #[test]
    #[cfg(unix)]
    fn run_gc_skips_dangling_symlink_and_keeps_its_shard() {
        let temp_dir = tempdir().unwrap();
        let paths = open_shared_paths(temp_dir.path()).unwrap();
        let blob = crate::shared::blob_path(&paths, &hash_with_prefix(0x12, 0x34, 9));
        write_fixture(&blob, b"blob");
        set_mtime(&blob, stale());
        let dangling = blob.with_file_name("dangling.tar.zst");
        std::os::unix::fs::symlink(temp_dir.path().join("missing"), &dangling).unwrap();

        let stats = run_gc(&paths, day());

        // The walk carries on past the unreadable link: the real blob beside
        // it still expires.
        assert_eq!(stats.blobs_deleted, 1);
        assert_eq!(stats.bytes_freed, b"blob".len() as u64);
        assert!(!blob.exists());
        // The link has no mtime to judge, so it's left alone, and the shard
        // holding it isn't pruned.
        assert!(fs::symlink_metadata(&dangling)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(dangling.parent().unwrap().is_dir());
    }

    fn set_mtime(path: &Path, modified: SystemTime) {
        let seconds = modified.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        filetime::set_file_mtime(path, FileTime::from_unix_time(seconds, 0)).unwrap();
    }
}
