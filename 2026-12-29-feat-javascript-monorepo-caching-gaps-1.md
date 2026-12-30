# Close JavaScript monorepo caching gaps

> Make the dependencies filter cover workspace packages, and stop bundled workers losing or omitting inputs.

## Summary

Luchta can restore a stale result when a workspace dependency's `package.json` or external packages change, because the package-dependency hash skips workspace packages. This plan makes the existing `dependencies` task filter cover workspace packages, recursively and by default. A task that doesn't care, such as a Babel transpile, opts out by narrowing the filter. The plan also fixes bundled workers that discard declared inputs or fail to report files they read, and documents how to configure common task types.

## Issue

https://github.com/dobesv/luchta/issues/1401

## Context

### Goals and Non-Goals

Requirements:

- **R1** A workspace package selected by `dependencies` contributes its relevant `package.json` content, its external packages' lockfile closure, and the same for its own workspace dependencies, recursively.
- **R2** Recursion follows `dependencies`, `devDependencies` and `optionalDependencies`, plus `peerDependencies` that bind to a workspace package.
- **R3** Default stays `["**/*"]`, so R1 applies without configuration. `[]`, or a filter matching only external packages, opts out and keeps today's hash byte for byte.
- **R4** Only a built-in list of `package.json` fields of workspace dependencies affects the hash, plus any fields the config adds with `dependencyPackageJsonFields`. All other fields, including `version`, `scripts` and unknown ones, are ignored.
- **R5** Run, shared cache, `luchta why`, `--since` and watch compute workspace identity with the same code.
- **R6** If a task's dependency pairs differ between its start and its end, its result isn't stored locally or in the shared cache.
- **R7** Bundled workers keep declared inputs (oxlint, ast-grep), and both TypeScript workers report their own `package.json` and extended tsconfig files elsewhere in the repository.
- **R8** The README explains how to configure each common task type.

Expected behaviour, for `app` → `lib` → `deep`, all workspace packages (assuming the task doesn't list those manifests as inputs):

| Change | Default filter | `[]` or tools-only filter |
|---|---|---|
| `exports` of `lib` or `deep`, including condition reorder | rerun | hit |
| Lockfile-only bump of external package used by `lib` or `deep`, including via `devDependencies` | rerun | hit |
| `version`, `scripts`, `description` or unlisted field (`stylelint`) of `lib` or `deep` | hit | hit |
| `stylelint` of `lib` or `deep`, with `dependencyPackageJsonFields: ["stylelint"]` | rerun | hit |
| Lockfile bump of a package nothing in the closure uses | hit | hit |
| Upstream `exports` edit in a repository without a lockfile | rerun | hit |

Selecting `["@org/babel-preset"]` reruns for a bump of that preset's plugins and not for a bump in an unrelated workspace package.

Non-goals:

- `^build` stays limited to direct dependencies (`^^build` tracks transitive outputs).
- No config key besides `dependencyPackageJsonFields`, no per-task version, no JSON-field input selector, no negation in `dependencies`, no inheritance for `pkg#task` overrides, no import tracing.
- A task's own `package.json` stays an ordinary input (not added implicitly).
- Package selection in `--since` and watch keeps ignoring task filters.
- `--since` failing to select `#**/*` users after a root-only bump is a separate issue.
- `luchta why` keeps saying "package dependencies changed" without naming the package.
- No changes to SmartestEdu/app, and no work on #1280 (malformed root manifests).

### Repository Knowledge

Read at `4a8fc89d16676ff090de2a4a5fd2c5e9e8fc8796`.

- `crates/luchta-cli/src/cache_ctx.rs` owns the pairs. `gather_pkg_dep_pairs_filtered` uses `select_dependency_roots`; `gather_pkg_dep_pairs` and `gather_pkg_dep_pairs_from_source` are unfiltered. All reach `pairs_for_dependency_roots`, which skips workspace overrides and anything `is_covered_elsewhere` accepts, assuming outputs cover them (root cause: outputs don't carry `exports` or external versions).
- Pairs are `Vec<(String, String)>`, hashed by `pkg_dep_hash` in `crates/luchta-cache/src/hashing.rs`. Only the hash is stored.
- Callers: `run/dispatch.rs::cache_pkg_dep_pairs` (local & shared cache), `live_cache_state.rs::build_live_task_state` (`why`), `dep_closure_diff.rs::ClosureSide::closure` (`--since`), `watch/lockfile_watch.rs` (watch).
- Absent lockfile returns no pairs before manifests are read. Corrupt lockfile errors and disables caching for the task. Only `yarn.lock` (Yarn 1 and Berry) is supported.
- `^**/*` selects declarations *of* direct workspace deps; `^^**/*` transitive ones; `lib#**/*` for `lib`; `#**/*` for root manifest.
- `PackageGraph` edges and `workspace_dependency_bindings` omit optional/peer deps and self-links. Keep the error boundary in `crates/luchta-cli/AGENTS.md`.
- `collect_dep_pairs_for_package` stops silently when an override *below an external package* points at a workspace.
- Dispatch prepares `PackageGraph` and lockfile state before tasks run; `input_stability.rs::check_input_stability` rechecks declared inputs only.
- In watch, `driver.rs::affected_packages_for_changes` doesn't select dependents for an `exports`-only edit; `lockfile_watch.rs` compares pairs only for lockfile-related changes. `absent_lockfile_marks_all_packages_affected` and `advance_reports_a_change_once` pin its transitions.
- `task_graph.rs` applies `Modify.inputs` as a replacement list with no repo root or package index. In `input_expansion.rs`, `!` is global before prefixes.
- `serde_json/preserve_order` was active only via feature unification, not requested by root `Cargo.toml`.
- Keep alias, `resolutions`, portal (#1200, #1265, #1314) and connector hash forwarding (#336) working.
- tsrs and Go TypeScript workers drop extended tsconfigs outside the package with stale comments claiming the package-dependency hash covers them.

Evidence: stale hits reproduced on 0.3.14; in TypeScript 5.9.2, breaking a transitive package's `exports` broke a consumer's type check even with built `.d.ts` files. A read-only model of SmartestEdu/app (`5a742dcc`, 441 packages, no cycles) found 283/290 packages using a shared Babel preset don't track its `@babel/preset-env`, and 313/360 type-checked packages have an upstream import typed only through `devDependencies`.

### Decisions and Design

Flow diagram: [How a task's `dependencies` filter contributes to its cache key](visual-c400265c951859977865c5f02cd93303aaded49f972df28c4ec79838a15f6845.html).

#### Pairs

Additive: every external pair produced today stays. Workspace roots add:

- `("workspace-root:<declaring package path>:<declared name>", "<target path>")` per selected root bound to a workspace.
- `("workspace:<target path>", "<hex digest>")` per reached workspace package, once via visited set.

Paths are repository-relative with `/` separators, `.` for root. Cycles through another package include the task's own package; direct self-links are ignored.

#### Digest

BLAKE3 over a serialized, unambiguous encoding of:

1. Canonical manifest: only present fields from the built-in list (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, `dependenciesMeta`) plus `dependencyPackageJsonFields`, top-level keys sorted, nested order preserved. The four dependency maps are represented by item 2.
2. One record per declaration, sorted, including dependency map kind (no precedence across maps):
   - Workspace package: declared name and target path (no range). For a portal, also the installed portal's sorted closure pairs.
   - External, found in lockfile: declared name and sorted closure pairs resolved from that package.
   - External, absent lockfile or missing entry: declared name and range, marked unresolved.
   - External peer: declared name and range.

Corrupt lockfiles stay an error. Malformed `dependencies`/`devDependencies` fail graph construction; malformed optional/peer values fail only closures that read them.

#### Resolution

Order for selected roots and nested declarations:

1. `resolutions` override to a workspace: that workspace.
2. Portal to a workspace member (via `WorkspacePortal` override or direct): target workspace plus installed portal's lockfile closure.
3. Any other replacement: existing external behaviour.
4. No override and `installed_from_registry`: external only.
5. Otherwise, workspace bound by `WorkspaceTargets::classify` rules.

Roots come from today's declarations plus workspace-bound peers (resolved on demand, never added as graph edges). Workspaces reached only through an override below an external package stay excluded.

#### Freshness

- Read current manifest text through `ManifestSource` (`--since` keeps base and working sources separate).
- Keep a snapshot of resolution-relevant fields from graph construction (`name`, `workspaces`, dependency maps, `packageManager`, ordered `resolutions`) plus lockfile facts (dialect, confirmed alias targets).
- Check manifests, root manifest and lockfile facts on every collection; mismatches return an error so the task runs without lookup or write.
- Revalidate the lockfile by reading bytes before each lookup; reuse parsed state if identical, otherwise reparse.
- After a task succeeds, gather pairs again and compare; mismatch or error skips local and shared writes while keeping the output hash in memory. Tasks with `dependencies: []` skip the second gathering.

#### Reuse

Memoize a package's digest within one run by path, exact manifest text and lockfile snapshot identity. Don't share across `--since` sides or watch iterations.

#### Extended tsconfigs

The engine normalizes worker-added positive paths/globs starting with `../` or containing `node_modules`/`.yarn`, mapping them to `pkg#path` or `#path` relative to workspace root. User-written `../` inputs keep failing with `PathEscape`. Escaping exclusions are dropped. Canonicalize up to the first glob char (or longest existing ancestor), dropping paths outside workspace root or still under `node_modules`/`.yarn`. npm-package configs are covered by `dependencies`, not inputs.

#### Alternatives rejected

- Separate `manifests` filter.
- JSON-field inputs like `package.json#exports`.
- Implicit `^^package.json` input.
- Ignoring upstream `devDependencies`.

## Prerequisites

Run the root `AGENTS.md` validation pipeline plus `cargo xtask quality --base <base>`. PRs 7 and 9 edit `patches/luchta.patch` and need Go with `vendor/typescript` initialized and both patches applied. Add `.changeset/<slug>.md` (`minor` for PRs 4 & 10, `patch` for other behaviour changes; PRs 1 & 3 only if policy requires).

## Tasks

### PR 1: Canonical manifest and declaration lookup (no caller yet)

- [x] **T1** (`COMPLETED`): Canonical manifest bytes, resolution snapshot and declaration lookup — `crates/luchta-workspace/src/manifest_identity.rs`, `package_graph.rs`, `lib.rs`, root and crate `Cargo.toml`. Request `serde_json/preserve_order` explicitly.

### PR 2: Don't cache a result whose dependencies changed mid-run

- [ ] **T2** (`PENDING`): Compare dependency pairs before writing a record (depends on T1). Snapshot check, lockfile revalidation before lookup, and second gathering before watch registration/cache write.

### PR 3: Collect workspace identities (no caller yet)

- [ ] **T3** (`PENDING`): Build the recursive collector and memo (depends on T1). Reuse existing lockfile walker; cover cycles, aliases, swaps, unnamed/root, portals, overrides, registry collisions, duplicate names, missing/absent lockfile, freshness errors, and memo invalidation.

### PR 4: Make `dependencies` cover workspace packages

- [ ] **T4** (`PENDING`): Use workspace identities in every cache path (depends on T2, T3) — `cache_ctx.rs`, `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`. Include 440-package warmed-run benchmark (median of 5).
- [ ] **T5** (`PENDING`): Document the filter and per-task recipes (depends on T4) — `README.md`, `crates/luchta-types/src/lib.rs`, `.changeset/`.

### PR 5: Rerun dependents in watch after a manifest edit

- [ ] **T6** (`PENDING`): Include member manifests in the watch baseline (depends on T4) — `watch/lockfile_watch.rs`, `watch/driver.rs`, tests, `.changeset/`.

### PR 6: Keep declared inputs in the oxlint and ast-grep workers

- [ ] **T7** (`PENDING`): Merge declared inputs with worker inputs (`crates/luchta-oxlint-worker`, `crates/luchta-ast-grep-worker`, `.changeset/`).

### PR 7: Track the package's own `package.json` in the TypeScript workers

- [ ] **T8** (`PENDING`): Report `package.json` as an input (`crates/luchta-tsrs-worker`, `patches/luchta.patch`, `.changeset/`).

### PR 8: Let workers report repository files outside their package

- [ ] **T9** (`PENDING`): Normalize worker-added inputs outside the package (`task_graph.rs`, callers, `input_expansion.rs`).

### PR 9: Report extended tsconfig files from both TypeScript workers

- [ ] **T10** (`PENDING`): Report the whole `extends` chain (depends on T8, T9).

### PR 10: Let the config add `package.json` fields

- [ ] **T11** (`PENDING`): Add `dependencyPackageJsonFields` (depends on T4, T6) — `LuchtaConfig`, `PackageGraph`, run/watch/since wiring, `README.md`, `.changeset/` (`minor`).

## Success Criteria

- On `dependsOn: ["^build"]` with default `dependencies`, upstream `exports` edit or upstream lockfile bump reruns consumer, and tools-only task stays a hit.
- `cargo nextest run --workspace` passes with new end-to-end tests.

| Requirement | Task | Evidence |
|---|---|---|
| R1, R2, R3 | T1, T3, T4 | Behaviour table and dependency-kind tests |
| R4 | T1, T3, T4, T11 | Digest unit tests, version/unknown hits, configured-field rerun |
| R5 | T4, T6 | Shared cache, `why`, `--since` and watch tests |
| R6 | T2, T4 | Mid-run edit tests on both stores |
| R7 | T7, T8, T9, T10 | Worker resolve tests, and run, hit and miss sequences |
| R8 | T5 | Recipes run as cached tasks without warnings |

## Decisions and learnings

### User decisions and agent choices

- Issue: https://github.com/dobesv/luchta/issues/1401.
- Scope: luchta only for now; SmartestEdu/app changes deferred.
- Extend `dependencies` to workspace packages, include upstream `devDependencies` by default, ignore upstream `version` and `scripts`, keep `^build` direct-only, fix worker inputs.
- One digest pair per workspace package; internal dependency ranges omitted so release bumps don't invalidate dependents; workspace-bound peers followed, external peers recorded by range only.
- Extended tsconfig tracking also covers tsrs via shared engine normalization.
- Selected roots record declared name -> target path (prevents swapped-binding collisions); every declaration resolves independently with no precedence across maps; digest keeps map kind; portals contribute installed closure.
- Snapshot includes `packageManager`, ordered `resolutions` and lockfile-derived facts; lockfile revalidated by content bytes before each lookup; mid-run check compares start and end only.
- Built-in field list replaces exclusion list after plan review noted unknown `package.json` fields aren't uncommon (SmartestEdu/app `5a742dcc` had `stylelint` in 100 manifests, `babel` in 1, `msw` in 1; over 90 days `bin` changed in 35 commits, `imports` in 20, `exports` in 10). `dependencyPackageJsonFields` is add-only, with `!` reserved for potential future removal syntax. Plan approved with "lgtm".

### Deliveries

- PR 1 (T1): branch `feat/javascript-monorepo-caching-gaps-1`, initial head `cb4c33df6474d0f8933418a1a8362abf8265f161` on `main` `9296825b`, opened as `dobesv/luchta#1404`. Next: PR 2 (T2), branch `feat/javascript-monorepo-caching-gaps-2` from updated `main`.

### Repository implementation pointers (verified at `4a8fc89d`)

- `cache_ctx.rs`: `gather_pkg_dep_pairs`, `_from_source`, `_filtered`, `pairs_for_dependency_roots`, `workspace_closure` (direct deps only), `is_covered_elsewhere`, `select_dependency_roots`, `collect_dep_pairs_for_package`. Add deep `^^` regression test before changing coverage.
- Callers: `run/dispatch.rs` (`cache_state_context`, `cache_pkg_dep_pairs`), `run/dispatch/shared_cache.rs`, `connector.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`.
- Mid-run: hash captured before dispatch; `check_input_stability` runs before `build_successful_run_record`.
- `package_at` is linear scan; use `node()` when recursing.
- Manifest text: `ManifestSource::read_to_string`; `luchta-workspace` has no `blake3` dep, so hash in CLI or add it.
- Watch: `watcher.rs` (member manifest is structural), `driver.rs::affected_packages_for_changes`.
- Workers: oxlint `resolve_task`/`default_inputs`, ast-grep `resolve_inputs`, tsrs `inputs.rs::merge_inputs`, Go `ResolveInputs` in `patches/luchta.patch`. `ResolveTask` carries no workspace root or package list.
- Go patch: apply `patches/upstream-pnp.patch` then `patches/luchta.patch`; regenerate with `git -C vendor/typescript -c core.abbrev=10 diff --cached --binary > patches/luchta.patch`.
- Test helpers: `WorkspaceBuilder`, `assert_pkgbuild_runs_then_skips_then_reruns`, `setup_filtered_deps_workspace`, `shared_counter_workspace`, `setup_why_workspace_with_task`, `watch/driver_e2e_tests.rs`.

### T1 API and known limits

All in `luchta-workspace`, no callers yet (remove each `// qual:api` when CLI starts calling it if rustqual flags unused):

- `canonical_manifest_bytes(manifest: &str, extra_fields: &[String]) -> Result<Vec<u8>, WorkspaceError>`
- `manifest_declarations(manifest: &str) -> Result<Vec<ManifestDeclaration>, WorkspaceError>` (`DependencyKind::{Regular, Dev, Optional, Peer}`, `.field()`)
- `PackageGraph::declared_workspace(&self, package_path, name, range) -> Option<&Path>` (step 5 only; call `resolution_override_at` and `installed_from_registry` first)
- `PackageGraph::check_manifest(&self, package_path, manifest: &str, lockfile: Option<CurrentLockfile>)` (checks manifest and declared `npm:` aliases per declaring package)
- `PackageGraph::check_root_manifest(&self, source: &dyn ManifestSource)`
- `PackageGraph::check_lockfile(&self, lockfile: Option<CurrentLockfile>)` (Yarn dialect and `npm:` replacements in root `resolutions`)
- `CurrentLockfile { text: &str, parsed: &dyn Lockfile }` (`Copy`; `text` must match `parsed`)
- Checks return `WorkspaceError::ChangedSinceGraph`, shown as `package graph is out of date: ...`. Covers changes made while the workspace was loading as well as later ones. Bad manifest text returns `WorkspaceError::Manifest`.

Key notes for T2/T3:

- Keep lockfile text next to parsed state (`--since` base side included); turn `Failed` lockfile into an error before calling checks.
- Run `check_root_manifest` and `check_lockfile` once per collection, then `check_manifest` for every package whose declarations or edges are used.
- `file:`/`link:` bind by declared name only, matching graph edges; self-links return the package's own path; results are absolute `PackageNode::path` (only root can be unnamed).
- Discovered `PackageNode`s carry root `name` and `workspaces` from discovery. If the root's `name` or `workspaces`, or a package's `name`, changed in between, that record is `Inconsistent` for the life of that graph, even if undone; edits to other fields in that window are simply part of the graph. `PackageNode` equality compares only name, path and scripts.
- A graph built without a workspace root records `npm:` alias decisions only when the caller supplied a lockfile. Without either, no lockfile passed to `check_manifest` later can contradict it.
- Snapshot and lookup tables sit behind `Arc`.
- Limits: alias checks cover effective `dependencies`/`devDependencies` naming a workspace (not optional/peer, shadowed `dependencies`, root-replaced entries, or unnamed root); new dirs already matching `workspaces`, empty discovered graphs, and lockfile redirect edges below external packages aren't checked; Berry lockfiles with `__metadata:` past 4 KiB without Yarn `packageManager` keep Yarn 1 rules; adding an empty map counts as a change.
- `serde_json` now explicitly requests `preserve_order` (`Cargo.lock` unchanged).

### Optional review carryover from PR 1

The items that needed no caller were fixed in PR 1. Remaining:

- T2: treat an empty graph as not checkable in the cache caller (unnamed root with zero packages loses its discovery record).
- T2/T6: a load-time `Inconsistent` snapshot never clears and watch builds its graph before starting; watch needs a bounded graph rebuild on mismatch.
- T3: canonical bytes, declarations and the check each parse the same manifest text; share the parse if T4 timing shows it matters.

### Verification log

- Baseline at `4a8fc89d`: `cargo nextest run --workspace --no-fail-fast` -> 2379 passed, 3 skipped, 0 failed (~99s).
- PR 1 (T1): approved at `0ceedc4b` (2408 passed, 3 skipped; 5x stress run passed on `e12912e5`). Follow-up approved at `afb1d5b5` (fmt, clippy, nextest 2411 passed / 3 skipped, quality pass).
