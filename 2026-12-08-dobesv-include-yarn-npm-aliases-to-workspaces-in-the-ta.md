# Include Yarn npm aliases to workspaces in the task graph

## Summary

Include workspace dependency edges in `PackageGraph` for dependencies whose manifest key differs from the target workspace name but resolves to a local workspace — via `npm:` aliases, `workspace:` aliases, or root Yarn `resolutions` (including transitive dependencies of external packages via `yarn.lock`).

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

### Manifest scope and entry points
- Production callers (`crates/luchta-cli/src/run.rs::prepare_workspace` and `crates/luchta-cli/src/watch/session.rs::build_reused_worker_run_context`) must use `PackageGraph::build_for_workspace(packages, workspace_root)` (or `build_with`). `PackageGraph::build` omits `workspace_root`, skipping root-relative `workspace:<path>` specifiers and root `resolutions` (including the `yarn.lock` walk).
- Package graph edges are derived from `dependencies` and `devDependencies` only (`PackageJsonDependencies`), not `peerDependencies` or `optionalDependencies`.

### Alias and `resolutions` precedence
- **Root `resolutions` first (`crates/luchta-workspace/src/resolutions.rs`):** Parsed in manifest declaration order (`OrderedEntries`). The first matching entry replaces the declared dependency outright — including outside replacements (`Some(None)`), which shadow later broader workspace rules. A redirect back to the declaring package drops the edge without falling back to the declared dependency.
- **Explicit aliases beat keys (`crates/luchta-workspace/src/dependency_spec.rs`):** `npm:<name>[@range]`, `workspace:<path>`, and `workspace:<name>@<range>` decide the target on their own, even if the dependency key names another workspace (`"@example/a": "npm:lodash@4"` adds no edge). Non-alias specifiers (`^1.0.0`, `workspace:*`, `npm:^1.0.0`, `npm:<dist-tag>` unless the bare word names a workspace, `file:`) fall back to the key.
- **`workspace:` lookup vs range heuristic:** `WorkspaceTargets::classify` matches known workspace names and paths before checking `looks_like_range`, so workspaces named or located like versions (`7zip-bin`, `1/fork`, `v1/fork`) resolve. `is_v_version_range` treats `v<digits>` as a range only for bare version cores, whitespace/comparator tails, or `-/+` after `major.minor.patch` — keeping names like `v8-compile-cache` and `v8+fork` out of range parsing.
- `normalize_path` keeps leading `..` on relative paths.

### Lockfile redirect walk
- When root `resolutions` target at least one workspace, `lockfile_redirect_edges` walks `<root>/yarn.lock` from each workspace through external packages until hitting a redirected dependency or another workspace.
- Stopping at workspace boundaries relies on `Lockfile::workspace_path` (`crates/luchta-lockfiles/src/lib.rs`). Only `YarnBerryLockfile` implements it; `Yarn1Lockfile` keeps the default `Ok(None)` (and lacks workspace entries in `yarn.lock`), so Yarn 1 has no third-party `resolutions` walk. Any new lockfile backend that records workspaces must implement `workspace_path`.
- Yarn Berry `yarn.lock` parsing in `PackageGraph` happens only when root `resolutions` target a workspace, avoiding duplicate work when unused while keeping `watch` cycle reloads fresh.

### CLI watch and cache coupling
- `crates/luchta-cli/src/cache_ctx.rs::should_skip_dependency_spec` uses `explicit_npm_alias_target` and `npm_alias_target` so aliased local workspaces are skipped from external dependency hashing (and non-workspace aliases like `"@example/a": "npm:lodash@4"` are hashed as external). It reads `optionalDependencies` too and does not consult root `resolutions`.
- `crates/luchta-cli/src/watch/watcher.rs::is_package_graph_input` marks in-place edits to root `package.json` and root `yarn.lock` as `structural`, so `watch/driver.rs` rebuilds `PackageGraph` before `lockfile_state.affected_packages` and dependent expansion run. In-place edits to member `package.json` files remain non-structural.

### Documentation and verification
- Added `crates/luchta-workspace/AGENTS.md` (linked from `AGENTS.md`), updated `crates/luchta-workspace/src/lib.rs`, `crates/luchta-lockfiles/src/lib.rs`, and `README.md` (`dependsOn` Syntax and crate layout), and added `.changeset/workspace-edges-for-yarn-aliases.md`.
- Verified `cargo build --workspace`, `cargo fmt --all` / `--check`, `cargo clippy --workspace --all-targets -- -D warnings`, `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p luchta-workspace -p luchta-lockfiles`, `cargo xtask quality` (0 added findings), and `cargo nextest run --workspace`.
