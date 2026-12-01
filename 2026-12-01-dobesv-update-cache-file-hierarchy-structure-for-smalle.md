# Shard cache key hierarchy by first four hash digits (#1196)

- **Repository:** `dobesv/luchta`
- **Issue:** #1196
- **Branch:** `dobesv/update-cache-file-hierarchy-structure-for-smalle`

## Goal

Use the first four hash digits as two directory levels in blob, cache-file, and entry key families (for example `blobs/ab/cd/<full-hash>.tar.zst`). Limits accidental listing of a key's parent to one shard, and coordinates with a cache-format migration so users warm the shared cache once.

## Decision

Shard `blobs/`, `cache-files/`, and `entries/` as `<family>/<h[0..2]>/<h[2..4]>/<h>.<ext>` locally and remotely; leave `snapshots/`, local per-task `.luchta/cache/`, and lock files unsharded. Bump shared schemas (`SNAPSHOT_SCHEMA_VERSION` 5 -> 6, `ENTRY_META_SCHEMA_VERSION` 2 -> 3) so older and newer clients isolate cleanly. Update GC to walk nested shard directories and prune empty shard directories.

## Steps

1. Implement sharded paths, schema bumps, GC updates, tests, README updates, and changeset.
2. Pre-submit checks, review, and delivery.

## Tasks

No tracked tasks.

## Decisions and learnings

- **Single path helper:** `paths::sharded_key` and `paths::sharded_path` in `crates/luchta-cache/src/shared/paths.rs` (`<h[0..2]>/<h[2..4]>/<hash>.<ext>`) are the single source of truth for `blobs/`, `cache-files/`, and `entries/`, replacing duplicate `blob_path` builders. `RemoteSync` keeps `blobs_fs()`, `cache_files_fs()`, and `entries_fs()` at the family root and passes the sharded relative key so local and remote layouts match.
- **Unsharded families:** `snapshots/<YYYYMMDD>-<shard>/<shard_id>.postcard` (already sharded by UTC date and 6 shards/day), `.luchta/cache/<task_cache_key>/`, `.luchta/cache/build.lock`, `.luchta/tmp/`, and `<shared>/.gc-marker` remain unsharded.
- **Schema bump coordination:** The Postcard migration (#1175) already shipped in `luchta/v0.3.10`, and PR #1197 (`filesOnly: true` on `rclone stat`) deferred sharding to #1196. Bumping `SNAPSHOT_SCHEMA_VERSION` (5 -> 6) and `ENTRY_META_SCHEMA_VERSION` (2 -> 3) isolates old and new clients sharing a remote bucket; `SnapshotStore` preserves undecodable future-schema shards during compaction (`subsumed_shard_ids`). Literal schema pin tests guard these versions.
- **Writer and GC concurrency:** `atomicio::in_created_dir` creates parent shard directories and retries up to 3 times on `NotFound` for `streaming_atomic_write`, `atomic_write`, and `remote-pull-*` tempdir creation when racing with concurrent shard pruning.
- **Garbage collection:** `gc::gc_sharded_family` walks `depth 1..3` (`contents_first(true)`), tolerates vanished entries, expires both sharded and flat pre-#1196 `.tar.zst`/`.postcard` files by age, leaves unrecognized files (`.tmp`, legacy `.bin`) untouched, tracks occupied directories so `remove_dir` runs only on shard directories seen empty or emptied (2-lowercase-hex names via `paths::is_shard_dir_name`, never family roots), and checks `fs::symlink_metadata` on `NotFound` so vanished files count as gone while dangling symlinks keep their shard.
- **Testing and documentation:** Small entry metadata records are inlined in snapshots, so E2E tests inspect sharded families via `files_under` and `assert_sharded_object` in `crates/luchta-cli/tests/common/mod.rs` while unit tests verify `entries/` sharding directly. Updated `README.md`, added `.changeset/shard-shared-cache-by-hash-prefix.md`, and documented shared-cache invariants in `crates/luchta-cache/AGENTS.md` (linked from `AGENTS.md`).
