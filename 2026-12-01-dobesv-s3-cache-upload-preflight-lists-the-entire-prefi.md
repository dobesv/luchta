# S3 cache upload preflight: stat with filesOnly to avoid prefix listing

## Goal

Fix dobesv/luchta#1195: rclone `operations/stat` exact-key cache probes must pass `opt.filesOnly: true` so a missing object on S3 doesn't trigger a paginated LIST of the parent prefix. Add regression tests for existing and missing keys, asserting a miss issues no LIST requests. Evaluate (optional) sharding blob/cache-file/entry keys into `ab/cd/<hash>` only if it can ride on a cache-format migration.

## Tasks

No tracked sub-tasks recorded in plan metadata.

## Decisions and learnings

- **Key sharding deferred:** Sharding `blobs/`, `cache-files/`, and `entries/` into `ab/cd/<hash>` was deliberately deferred because the Postcard migration (#1175) already released in `v0.3.10`, so sharding now would force a second cache reset.
- **`filesOnly` exact-key stat:** `RcloneRcd::stat` in `crates/luchta-cache/src/shared/rclone/mod.rs` now sends `opt: { "filesOnly": true }` via `stat_params(fs, remote)`. All production callers (`RemoteSync::push_entry_meta_if_missing` and `RemoteSync::push_content_blob_if_missing`) perform exact-file upload preflight probes and ignore `is_dir`.
- **S3 ListObjects v1 finding:** With `provider=Other`, rclone v1.74.3 sends ListObjects v1 (`GET /bucket?delimiter=%2F&max-keys=1000&prefix=blobs%2F`) rather than `list-type=2` when falling back to directory listing, so `stat_on_s3_heads_exact_key_without_listing_prefix` in `crates/luchta-cache/src/shared/rclone/stat_tests.rs` fails on any non-`HEAD` request.
- **Test and release packaging:** Added an always-on unit test `stat_params_request_files_only`, a `LUCHTA_TEST_RCLONE=1` fake-S3 integration test over `tokio::net::TcpListener` without mutating process env, and `.changeset/s3-cache-stat-files-only.md` (`luchta: patch`).
