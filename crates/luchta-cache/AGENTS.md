# luchta-cache

Scoped invariants for the build cache, especially `src/shared/` (issue #1196).
See root `AGENTS.md` for workspace-wide validation, `walkdir` workspace-walk
rules, and rustqual gates, and `README.md` (`Shared Build Cache`) for
user-facing layout and lifecycle docs.

## Sharded shared-cache layout

- `blobs/`, `cache-files/`, and `entries/` use one path builder pair in
  `src/shared/paths.rs`: `sharded_key` and `sharded_path`, which nest keys as
  `<family>/<h[0..2]>/<h[2..4]>/<hash>.<ext>` (`.tar.zst` for archives,
  `.postcard` for `entries/`). Do not add separate `format!` path builders.
- `RemoteSync` (`src/shared/remote.rs`, `src/shared/remote/blobs.rs`) keeps
  `blobs_fs()`, `cache_files_fs()`, and `entries_fs()` at the family root and
  passes the sharded relative key (`blob_key`, `cache_file_blob_key`,
  `entry_meta_key`) as the remote key so local and remote layouts stay
  identical.
- `snapshots/` (`<YYYYMMDD>-<shard>/<shard_id>.postcard`), local per-task
  `.luchta/cache/<task_cache_key>/`, and `<shared>/.gc-marker` stay unsharded.
- Small entries within `INLINE_ENTRY_META_MAX_BYTES` and
  `INLINE_ENTRY_META_MAX_RESIDENT_BYTES` (`src/shared/entry_meta.rs`) are
  inlined in snapshots, so E2E runs with small records do not write `entries/`
  files. CLI tests inspect sharded families via `files_under` and
  `assert_sharded_object` in `crates/luchta-cli/tests/common/mod.rs` rather than
  depth-1 `read_dir`.

## Writer and GC concurrency

- Every writer into a sharded directory (`streaming_atomic_write` in
  `src/shared/atomicio.rs`, and `remote-pull-*` tempdir creation in
  `RemoteSync::copy_remote_file_down`) must create parent shard directories and
  retry on `NotFound` via `atomicio::in_created_dir`. Without that retry, a
  concurrent GC pruning an empty shard between `create_dir_all` and file or
  tempdir creation fails the write.
- `gc::gc_sharded_family` (`src/shared/gc.rs`) walks `depth 1..3`
  (`contents_first(true)`), skips `WalkDir` errors (best-effort GC, unlike
  `src/resolve.rs` workspace walks that fail on a missing root or non-`NotFound`
  errors), expires flat pre-#1196 `.tar.zst`/`.postcard` files by age alongside
  sharded ones, leaves unrecognized files (`.tmp`, legacy `.bin`) untouched, and
  removes only emptied 2-lowercase-hex shard directories
  (`paths::is_shard_dir_name`, `depth < 3`) — never family roots or
  `remote-pull-*` staging dirs.
- When `fs::metadata` returns `NotFound` in `gc::object_state`, GC checks
  `fs::symlink_metadata`: a missing target with no link is `ObjectState::Gone`
  (allowing concurrent GC runs to still prune shared parent shard dirs), while a
  dangling symlink is `ObjectState::Keep` (leaving the link and its shard
  intact).

## Shared schema bumps on layout or wire changes

- Changing shared-cache key paths or wire formats requires bumping
  `SNAPSHOT_SCHEMA_VERSION` (currently `6` in `src/shared/snapshot.rs`) and
  `ENTRY_META_SCHEMA_VERSION` (currently `3` in `src/shared/entry_meta.rs`)
  unless an unreleased bump is verified still unshipped against `origin/HEAD`
  and release tags.
- `SnapshotStore` skips and preserves undecodable shards during compaction
  (`subsumed_shard_ids` in `src/shared/snapshot.rs`), so bumping
  `SNAPSHOT_SCHEMA_VERSION` isolates older and newer clients sharing a remote
  bucket without older clients deleting newer shards.
- `snapshot_schema_is_6_and_rejects_shipped_older_versions` and
  `entry_meta_schema_is_3_and_rejects_shipped_older_versions` pin the current
  schema numbers literally; update those tests intentionally on the next bump.
