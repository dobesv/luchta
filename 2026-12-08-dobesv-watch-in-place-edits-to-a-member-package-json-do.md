# watch: in-place edits to member package.json rebuild package graph

## Goal
Fix https://github.com/dobesv/luchta/issues/1205: in `luchta watch`, an in-place Modify(Data) edit of a workspace member's `package.json` must trigger package/task graph rebuild (like root package.json/yarn.lock since #1200). Optionally only rebuild when graph-relevant manifest fields change.

## Acceptance
- watcher.rs unit test: member package.json Modify(Data) marks batch structural (package-graph input).
- driver_e2e_tests: in-place edit (no rename) adding and removing workspace dep -> rebuild generation increments, task order reflects new edge.
- crates/luchta-workspace/AGENTS.md "Cross-crate CLI coupling" updated.
- fmt/clippy/tests of changed crates pass.

## Tasks
_No tasks recorded._

## Decisions and learnings
- `IgnoreFilter` stores `member_manifests` (canonicalized workspace member directories joined with `package.json`, plus the canonicalized manifest target when a member's `package.json` is a symlink), populated via `prepare_watch_state_for_packages` at `spawn_watcher(workspace_root, packages, debounce_ms)` (with `main.rs` passing `session.current_package_nodes()`) and refreshed in `reconcile_watch_roots`.
- `IgnoreFilter::is_package_graph_input` matches member manifests in addition to root `package.json` and root `yarn.lock`. Unrelated nested `package.json` files (fixtures, `node_modules`, non-workspace directories) remain non-structural.
- Every in-place edit to a known member manifest triggers a structural rebuild rather than diffing manifest fields first; `driver.rs` handles affected-package selection via `graph_baseline` and `packages_with_changed_dependencies`.
- Added `#[cfg(test)]` helper `watcher::data_edit_batch_for_test` so `driver_e2e_tests` running with `WatcherHandle::noop()` still execute the real batch classification logic.
- Returning `Result` from `#[cfg(test)]` helpers outside `mod tests` avoids rustqual `error_handling` findings on `.expect()`.
- Removing a workspace dependency can restore an earlier manifest state and result in a cache hit, so e2e tests synchronize on `completed_cycles` rather than task execution marker counts.
- Updated `crates/luchta-workspace/AGENTS.md` ("Cross-crate CLI coupling") to reflect structural classification of member `package.json` edits.
