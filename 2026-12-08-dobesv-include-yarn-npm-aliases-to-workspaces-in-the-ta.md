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
- Edges come only from `dependencies` and `devDependencies` (`PackageJsonDependencies` in `crates/luchta-workspace/src/manifest_dependencies.rs`), not `peerDependencies` or `optionalDependencies`. A name also listed in `optionalDependencies` is dropped even from `dependencies`/`devDependencies` because Yarn marks it optional (`dependenciesMeta.<name>.optional`). A key in both `dependencies` and `devDependencies` takes the `devDependencies` range (`effective_dependencies`, shared with `cache_ctx.rs`). The lockfile walk starts only from the remaining declared names and only where the workspace's lockfile entry still records the manifest range (`ranges_match`).
- A package never gets a self-edge, whether through a redirect or a direct alias (`"self": "workspace:packages/app"` in `packages/app`).
- An `npm:` declaration that the root `yarn.lock` records as installed from outside the project adds no edge, even when its target names a workspace (`hf: npm:has-flag@^4` next to a local `has-flag@1.0.0`). Checked via `Lockfile::resolves_outside_workspaces`. For Yarn 1 (which never writes workspaces to `yarn.lock` and always fetches `npm:` aliases), `Yarn1Lockfile` returns true whenever the entry exists; without a lockfile entry the name match stands. `build_with` loads `yarn.lock` when a manifest uses `npm:` or root `resolutions` target a workspace.
- Graph vs cache lockfile asymmetry: `PackageGraph` checks `resolves_outside_workspaces` only for `npm:` declarations (a plain range matching a workspace name keeps the edge to avoid dropping real edges on stale Yarn 1 lockfiles), whereas `cache_ctx.rs` checks `resolves_outside_workspaces` for every non-local specifier (plain ranges included) so registry-installed packages named like workspaces are always included in the dependency hash.

### Alias and `resolutions` precedence
- **Root `resolutions` first (`crates/luchta-workspace/src/resolutions.rs` & `resolutions/root_manifest.rs`):** Root manifest fields (`name`, `resolutions`, `packageManager`), `Dialect`, and `OrderedEntries` live in `root_manifest.rs`. Parsed in manifest declaration order (repeated keys keep first position and last value, like `JSON.parse`). The first matching entry replaces the declared dependency outright: `Override::Workspace` adds the edge, and `Override::External` (an outside replacement) adds none and shadows later, broader workspace rules. A redirect back to the declaring package drops the edge without falling back to the declared dependency.
- **Yarn 1 vs Yarn Berry dialect handling (`Dialect` & `crates/luchta-workspace/src/yarn_classic.rs`):**
  - Yarn 1 applies `**/name` and `**/parent/name` (where `ParentGlob` matches trailing name segments as a minimatch glob), treats `name@range` and `parent@ref/name` as literal names, and matches non-`**/` `parent/name` against `workspace-aggregator-<uuid>` paths so it never hits workspaces — Luchta drops range, parent-ref, and non-`**/` parent-scoped patterns for Yarn 1. Yarn 1 also drops resolution values it rejects (dist-tags like `latest`, `workspace:`, `portal:`, empty-repo GitHub shorthand `"user/"`), keeping semver ranges and exotic resolvers (git, GitHub shorthand, tarball URLs, `file:`/`link:`, `npm:`).
  - Yarn Berry ignores `**/name` (YN0057), so Luchta drops it for Berry and lets a later plain entry win.
  - Dialect comes from root `packageManager`, else `Lockfile::format()` of a supplied lockfile, else a `__metadata` block in the first 4 KiB of `<root>/yarn.lock` (read as bytes), else Yarn 1.
- **`npm:` and plain-version replacements in root `resolutions`:** `npm:` replacements keep their workspace target only if the lockfile does not record them as installed from outside (`Redirects::confirm_alias_targets`). Any other non-`workspace:` replacement, including a plain version such as `1.0.0`, is `Override::External`.
- **Parent-scoped selectors:** `parent[@reference]/name[@range]` matches the parent's resolved locator (or `name@version` in Yarn 1, which lacks locators). A workspace parent is `<name>@workspace:<path>` (`Redirects::target_for_workspace`); in the lockfile walk the parent is the installed package (`ext@npm:1.0.0`), not the alias that reached it. A parent reference must equal the resolved one exactly.
- `crates/luchta-workspace/src/package_graph/overrides.rs` exposes the decision as `ResolutionOverride::{Workspace, Replacement}` via `PackageGraph::resolution_override` (by package name), `PackageGraph::resolution_override_at` (by directory, supporting unnamed roots whose ident is the manifest `name` or Berry's `root-workspace-0b6124`), and `PackageGraph::dependency_override` (for installed non-workspace parents).
- **Explicit aliases beat keys (`crates/luchta-workspace/src/dependency_spec.rs`):** `npm:<name>[@range]`, `workspace:<path>`, and `workspace:<name>@<range>` decide the target on their own, even if the dependency key names another workspace. Non-alias specifiers (`^1.0.0`, `workspace:*`, `npm:^1.0.0`, `npm:<dist-tag>` unless the bare word names a workspace, `file:`) fall back to the key.
- **`workspace:` lookup vs range heuristic:** `WorkspaceTargets::classify` matches known workspace names and paths before checking `looks_like_range`, so workspaces named or located like versions (`7zip-bin`, `1/fork`, `v1/fork`) resolve. `is_v_version_range` treats `v<digits>` as a range only for bare version cores, whitespace/comparator tails, or `-/+` after `major.minor.patch` — keeping names like `v8-compile-cache` and `v8+fork` out of range parsing.

### Lockfile redirect walk and Berry locator handling
- When root `resolutions` target at least one workspace, `lockfile_redirect_edges` (`crates/luchta-workspace/src/lockfile_redirects.rs`) walks `<root>/yarn.lock` from each workspace through external packages until hitting a redirected dependency or another workspace. An outside replacement is followed through the replacement's own entry; a branch whose entry is missing ends quietly.
- Stopping at workspace boundaries relies on `Lockfile::workspace_path` (`crates/luchta-lockfiles/src/lib.rs`). Only `YarnBerryLockfile` implements it (matching references starting with `workspace:`). `Yarn1Lockfile` keeps `Ok(None)`. Any new lockfile backend that records workspaces must implement `workspace_path`.

### Cross-crate CLI coupling (cache & watch)
- `crates/luchta-cli/src/cache_ctx.rs` uses `luchta_workspace::effective_dependencies` and requires `&PackageGraph` in `gather_pkg_dep_pairs_filtered` (and `LockfileWatchState` / `run/dispatch.rs` / `live_cache_state.rs` / `dep_closure_diff.rs`) so root tasks and unnamed root manifests apply root `resolutions`. `resolution_override_at` skips `workspace:` and `link:` replacements and looks up other replacements (including `file:` tarballs and `portal:` dependencies) via `Lockfile::resolve_replaced`, which tries the replacement descriptor first and falls back to the declared range for both Yarn Berry and Yarn 1 (verified against Yarn 1.22.22).
- `Lockfile::transitive_dependencies_with` applies `PackageGraph::dependency_override` to every edge in the transitive closure of hashed external dependencies (handling `"ext/leaf"` and Classic `"**/ext/leaf"` resolutions, and skipping workspace targets). For Berry `name@file:...::locator=...` keys, `YarnBerryLockfile::resolve_package` prefers the root locator (`<name>@workspace:.` or `root-workspace-<hash>`), else a single unique match, else falls back to the declared range.
- `crates/luchta-cli/src/watch/watcher.rs::is_package_graph_input` marks in-place edits to root `package.json` and root `yarn.lock` as `structural`. `watch/driver.rs` rebuilds `PackageGraph` before `lockfile_state.advance`, reruns packages whose direct workspace edges changed relative to `graph_baseline` (preserved across recovery retries), carries `requeued_affected` across `begin_cycle_if_caught_up` requeues, and triggers `LockfileWatchState::needs_recheck` on root manifest edits when a lockfile exists. Watch requeue e2e tests synchronize on `WatchSession` test-only admission counters rather than fixed sleeps.

### Deferred follow-ups
- `--since` compares base closure using head graph/resolution rules (pre-existing; would need a base-revision graph).
- Closure walk `edge_override` in `crates/luchta-cli/src/cache_ctx.rs` does not skip `link:` replacements yet (documented in `crates/luchta-workspace/AGENTS.md`; causes extra rebuilds at worst).
- Graph vs cache lockfile asymmetry for plain ranges named like workspaces is intentional and documented.
