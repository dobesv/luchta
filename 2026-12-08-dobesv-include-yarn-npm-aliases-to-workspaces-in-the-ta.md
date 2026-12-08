# Include Yarn npm aliases to workspaces in the task graph

## Summary

Include workspace dependency edges in `PackageGraph` for dependencies whose manifest key differs from the target workspace name but resolves to a local workspace — via `npm:` aliases, `workspace:` aliases, or root Yarn `resolutions` (including transitive dependencies of external packages via `yarn.lock`). Keep cache hashing and watch-mode invalidation consistent with those edges.

## Goal

Fix `dobesv/luchta#1199`: workspace dependency edges must include deps whose manifest key differs from the workspace name but resolve to a local workspace — npm aliases (`"upstream": "npm:@example/fork@1.0.0"`) and ideally Yarn resolutions redirecting to workspaces. So `^build` schedules `@example/fork#build` before `@example/app#build`.

Code pointer: `crates/luchta-workspace/src/package_graph.rs` `read_workspace_dependency_names`.

## Acceptance

- Repro from issue: `luchta run build -p @example/app --dry-run` schedules fork build first.
- Unit/integration tests for alias case (and `workspace:` protocol aliases if relevant).
- Existing tests pass; fmt/clippy clean.

## Tasks

No tasks recorded.

## Decisions and learnings

### Manifest scope, entry points, and lockfile fallback
- Production callers (`crates/luchta-cli/src/run.rs::prepare_workspace` and `crates/luchta-cli/src/watch/session.rs::build_reused_worker_run_context`) must use `PackageGraph::build_for_workspace(packages, workspace_root)` (or `build_with`). `PackageGraph::build` omits `workspace_root`, skipping root-relative `workspace:<path>` specifiers and root `resolutions` (including the `yarn.lock` walk).
- Edges come only from `dependencies` and `devDependencies` (`PackageJsonDependencies` in `crates/luchta-workspace/src/manifest_dependencies.rs`), not `peerDependencies` or `optionalDependencies`. The lockfile walk also starts only from those declared names.
- An `npm:` declaration that the root `yarn.lock` records as installed from outside the project adds no edge, even when its target names a workspace (`hf: npm:has-flag@^4` next to a local `has-flag@1.0.0`). Checked via `Lockfile::resolves_outside_workspaces`; without a lockfile, or with Yarn 1, the name match stands. `build_with` loads `yarn.lock` when a manifest uses `npm:` or root `resolutions` target a workspace.

### Alias and `resolutions` precedence
- **Root `resolutions` first (`crates/luchta-workspace/src/resolutions.rs`):** Parsed in manifest declaration order (`OrderedEntries`, never a hash map). The first matching entry replaces the declared dependency outright: `Override::Workspace` adds the edge, and `Override::External` (an outside replacement) adds none and shadows later, broader workspace rules. A redirect back to the declaring package drops the edge without falling back to the declared dependency.
- **Parent-scoped selectors:** `parent[@reference]/name[@range]` matches the parent's resolved locator, as Yarn does. A workspace parent is `<name>@workspace:<path>` (`Redirects::target_for_workspace`); in the lockfile walk the parent is the installed package (`ext@npm:1.0.0`), not the alias that reached it. A parent reference must equal the resolved one exactly.
- `PackageGraph::resolution_override` exposes the same decision to other crates as `ResolutionOverride::{Workspace, Replacement}`.
- **Explicit aliases beat keys (`crates/luchta-workspace/src/dependency_spec.rs`):** `npm:<name>[@range]`, `workspace:<path>`, and `workspace:<name>@<range>` decide the target on their own, even if the dependency key names another workspace (`"@example/a": "npm:lodash@4"` adds no edge). Non-alias specifiers (`^1.0.0`, `workspace:*`, `npm:^1.0.0`, `npm:<dist-tag>` unless the bare word names a workspace, `file:`) fall back to the key.
- **`workspace:` lookup vs range heuristic:** `WorkspaceTargets::classify` matches known workspace names and paths before checking `looks_like_range`, so workspaces named or located like versions (`7zip-bin`, `1/fork`, `v1/fork`) resolve. `is_v_version_range` treats `v<digits>` as a range only for bare version cores, whitespace/comparator tails, or `-/+` after `major.minor.patch` — keeping names like `v8-compile-cache` and `v8+fork` out of range parsing.
- `normalize_path` keeps leading `..` on relative paths.

### Lockfile redirect walk
- When root `resolutions` target at least one workspace, `lockfile_redirect_edges` (`crates/luchta-workspace/src/lockfile_redirects.rs`) walks `<root>/yarn.lock` from each workspace through external packages until hitting a redirected dependency or another workspace. An outside replacement is followed through the replacement's own lockfile entry; a branch whose entry is missing ends quietly.
- Stopping at workspace boundaries relies on `Lockfile::workspace_path` (`crates/luchta-lockfiles/src/lib.rs`). Only `YarnBerryLockfile` implements it; `Yarn1Lockfile` keeps the default `Ok(None)` (and lacks workspace entries in `yarn.lock`), so Yarn 1 has no third-party `resolutions` walk. Any new lockfile backend that records workspaces must implement `workspace_path`.

### Cross-crate CLI coupling (cache & watch)
- `crates/luchta-cli/src/cache_ctx.rs` hashes external dependencies per task using `PackageGraph::resolution_override` (with the workspace that declared the dependency): a workspace target is skipped, and a replacement is looked up in the lockfile by the replacement descriptor first, then the declared range (Yarn 1 keys by declared range). Without an override, `should_skip_dependency_spec` skips local protocols and aliased local workspaces unless `resolves_outside_workspaces` shows the alias came from the registry. It reads `optionalDependencies` too.
- `crates/luchta-cli/src/watch/watcher.rs::is_package_graph_input` marks in-place edits to root `package.json` and root `yarn.lock` as `structural`, so `watch/driver.rs` rebuilds `PackageGraph` before `lockfile_state.affected_packages` and dependent expansion run. The driver reruns packages whose direct workspace edges changed relative to `graph_baseline` (which survives recovery retries). When `begin_cycle_if_caught_up` requeues a batch, `requeued_affected` preserves already-selected rewire and lockfile packages across retries. Watch requeue e2e tests synchronize on `WatchSession` test-only admission counters rather than fixed sleeps.
