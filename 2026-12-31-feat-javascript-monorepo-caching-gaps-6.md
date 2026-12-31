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
- **R2** The recursion follows `dependencies`, `devDependencies` and `optionalDependencies`, plus `peerDependencies` that bind to a workspace package.
- **R3** The default stays `["**/*"]`, so R1 applies without configuration. `[]`, or a filter matching only external packages, opts out and keeps today's hash byte for byte.
- **R4** Only a built-in list of `package.json` fields of workspace dependencies affects the hash, plus any fields the config adds with `dependencyPackageJsonFields`. All other fields, including `version`, `scripts` and unknown ones, are ignored.
- **R5** Run, shared cache, `luchta why`, `--since` and watch compute workspace identity with the same code.
- **R6** If a task's dependency pairs differ between its start and its end, its result isn't stored locally or in the shared cache.
- **R7** Bundled workers keep the inputs the user declared (oxlint, ast-grep), and both TypeScript workers report their own `package.json` and extended tsconfig files elsewhere in the repository.
- **R8** The README explains how to configure each common task type.

Expected behaviour, for `app` -> `lib` -> `deep`, all workspace packages:

| Change | Default filter | `[]` or tools-only filter |
|---|---|---|
| `exports` of `lib` or `deep`, including a reorder of its conditions | rerun | hit |
| Lockfile-only bump of an external package used by `lib` or `deep`, including through `devDependencies` | rerun | hit |
| `version`, `scripts`, `description` or an unlisted field such as `stylelint` of `lib` or `deep` | hit | hit |
| `stylelint` of `lib` or `deep`, with `dependencyPackageJsonFields: ["stylelint"]` | rerun | hit |
| Lockfile bump of a package nothing in the closure uses | hit | hit |
| Upstream `exports` edit in a repository without a lockfile | rerun | hit |

Non-goals:

- `^build` stays limited to direct dependencies. `^^build` tracks transitive outputs.
- No config key besides `dependencyPackageJsonFields`, and no per-task version of it. No JSON-field input selector, negation in `dependencies`, inheritance for `pkg#task` overrides, or import tracing.
- A task's own `package.json` stays an ordinary input.
- Package selection in `--since` and watch keeps ignoring task filters.
- `--since` failing to select `#**/*` users after a root-only bump is separate.
- `luchta why` keeps saying "package dependencies changed" without naming the package.
- No changes to SmartestEdu/app, and no work on #1280.

### Repository Knowledge

Read at `4a8fc89d16676ff090de2a4a5fd2c5e9e8fc8796`.

- `crates/luchta-cli/src/cache_ctx.rs` owns dependency pairs; `pkg_dep_hash` lives in `crates/luchta-cache/src/hashing.rs`.
- Callers: `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`.
- An absent lockfile used to return no pairs before manifests were read; a corrupt lockfile errors and disables caching. Only `yarn.lock` (Yarn 1 and Berry) is supported.
- `^**/*` selects declarations of direct workspace dependencies; `^^**/*` selects transitive ones; `lib#**/*` selects `lib`'s declarations; `#**/*` selects the root manifest.
- `PackageGraph` edges omit optional and peer dependencies and self-links.
- `task_graph.rs` applies worker `Modify.inputs` as a replacement list, with no repo root or package index available there.
- `serde_json/preserve_order` was only active via feature unification, not requested directly.
- Alias, `resolutions` and portal behaviour comes from #1200, #1265 and #1314; connector hash forwarding from #336.
- Both TypeScript workers drop extended tsconfigs outside the package.

### Decisions and Design

Flow diagram: [How a task's `dependencies` filter contributes to its cache key](visual-c400265c951859977865c5f02cd93303aaded49f972df28c4ec79838a15f6845.html).

#### Pairs

Additive with existing external pairs. Workspace roots add:

- `("workspace-root:<declaring package path>:<declared name>", "<target path>")` for each selected root bound to a workspace.
- `("workspace:<target path>", "<hex digest>")` for each workspace package reached, once via a visited set.

Paths are repository-relative with `/` separators, `.` for the root. Cycles through another package include the task's own package; direct self-links are ignored.

#### Digest

BLAKE3 over:

1. Canonical manifest: built-in fields (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, `dependenciesMeta`) plus `dependencyPackageJsonFields`, top-level keys sorted, nested order preserved.
2. One sorted record per declaration across all four maps (including map kind). Workspace bindings omit ranges (portals add installed closure pairs). External lockfile hits record sorted closure pairs. Missing/absent external entries and external peers record declared name and range.

#### Resolution

Order for selected roots and nested declarations:

1. `resolutions` override to a workspace.
2. Portal to a workspace member (overridden or direct): target workspace plus installed portal's lockfile closure.
3. Other replacement: existing external behaviour.
4. No override and `installed_from_registry`: external only.
5. Otherwise `WorkspaceTargets::classify` rules.

Workspace-bound optional and peer dependencies are resolved on demand without becoming graph edges. Workspaces reached only through an override below an external package stay excluded.

#### Freshness and Reuse

- Each collection reads current manifest text through its `ManifestSource`. `--since` keeps base and working sources separate.
- Graph construction keeps a snapshot of resolution-relevant manifest fields (`name`, `workspaces`, dependency maps, `packageManager`, ordered `resolutions`) and lockfile facts (dialect, confirmed alias targets).
- Every collection validates used manifests, root manifest, and lockfile facts against the snapshot; mismatches disable cache lookup and write for that run.
- Lockfile state is revalidated by bytes before lookup (reusing parsed state when bytes match) and rechecked after task execution. On a mismatch, the task succeeds and keeps its output hash in memory, with no local or shared write.
- Tasks with `dependencies: []` skip the second gathering.
- Digests are memoized per run by path, exact manifest text, and lockfile snapshot identity (`Arc::ptr_eq`, separate key for absent lockfile, never memoizing failed lockfiles).

#### Extended tsconfigs

Workers report paths relative to their directory. The engine maps positive worker-added paths beginning with `../` or containing `node_modules`/`.yarn` segments to `pkg#path` or `#path` relative to the workspace root, canonicalizing the prefix before the first glob character (or longest existing ancestor). Exclusions escaping the package and results still outside root or under `node_modules`/`.yarn` are dropped. User-written `../` inputs still fail with `PathEscape`. Configs from npm packages rely on the `dependencies` filter.

#### Alternatives Rejected

- Separate `manifests` filter.
- JSON-field inputs like `package.json#exports`.
- Adding `^^package.json` as an implicit input.
- Ignoring upstream `devDependencies`.

## Prerequisites

- Checks for every PR: `cargo fmt --all -- --check`, clippy with CI flags, `cargo nextest run --workspace --no-fail-fast`, and `cargo xtask quality --base <base>`.
- PRs 7 and 9 edit `patches/luchta.patch` and require a Go toolchain to test `go test ./internal/luchta/...`.
- Add `.changeset/<slug>.md` (`minor` for PRs 4 and 10, `patch` for other behaviour changes).

## Tasks

- [x] **T1 (COMPLETED)** — PR 1: Canonical manifest bytes, resolution snapshot and declaration lookup (`luchta-workspace/src/manifest_identity.rs`, `package_graph.rs`, explicit `serde_json/preserve_order`). Merged in #1404.
- [x] **T2 (COMPLETED)** — PR 2: Compare dependency pairs before writing a record (snapshot check, byte-level lockfile revalidation, post-run dependency check, `RunReason::PkgDepsUnknown`). Merged in #1409.
- [x] **T3 (COMPLETED)** — PR 3: Build the recursive collector and memo (`crates/luchta-cli/src/workspace_identity.rs`). Merged in #1419.
- [x] **T4 (COMPLETED)** — PR 4: Use workspace identities in every cache path (`run`, shared cache, `why`, `await`, `--since`, watch snapshot). Merged in #1424.
- [x] **T5 (COMPLETED)** — PR 4: Document the `dependencies` filter and 8 per-task recipes (`README.md`, `luchta-types`, `examples/luchta-config.mts`, changeset). Merged in #1424.
- [x] **T6 (COMPLETED)** — PR 5: Include member manifests in the watch baseline (`Recheck::Resolution`/`Manifests`, outside-input tracking, interrupted-run continuation with two-interruption cap, `//root` handling, `all_requests_match`). Merged in #1431.
- [ ] **T7 (in_progress)** — PR 6: Merge declared inputs with worker inputs in `luchta-oxlint-worker` and `luchta-ast-grep-worker`.
- [ ] **T8 (PENDING)** — PR 7: Report `package.json` as an input in both TypeScript workers (`tsrs` and Go `ResolveInputs`).
- [ ] **T9 (PENDING)** — PR 8: Normalize worker-added inputs outside the package in the engine.
- [ ] **T10 (PENDING)** — PR 9: Report the whole `extends` chain from both TypeScript workers.
- [ ] **T11 (PENDING)** — PR 10: Add `dependencyPackageJsonFields` top-level config field.
- [ ] **T12 (PENDING)** — PR 11: Find path-based root replacements in the Berry lockfile (relative `patch:` below externals, plain-path root `resolutions`).
- [ ] **T13 (PENDING)** — PR 12: Find path dependencies by their declaring package (`file:`, plain paths, relative `patch:`, non-workspace `portal:`, Yarn 1 upstream workspace `file:`).

## Success Criteria

- On the original scenario (`dependsOn: ["^build"]`, default `dependencies`), an upstream `exports` edit or upstream lockfile bump reruns the consumer, and a tools-only task stays a hit.
- `cargo nextest run --workspace` passes with end-to-end tests that failed before each change.

| Requirement | Task | Evidence |
|---|---|---|
| R1, R2, R3 | T1, T3, T4 | Behaviour table and dependency-kind tests |
| R4 | T1, T3, T4, T11 | Digest unit tests, version-only and unknown-field hits, configured-field rerun |
| R5 | T4, T6 | Shared cache, `why`, `--since` and watch tests |
| R6 | T2, T4 | Mid-run edit tests on both stores |
| R7 | T7, T8, T9, T10 | Worker resolve tests, and run, hit and miss sequences |
| R8 | T5 | Recipes run as cached tasks without warnings |

## Decisions and learnings

### User decisions and plan review
- Issue #1401: track workspace manifests by default, opt out via `dependencies`, keep `^build` direct-only, include upstream `devDependencies`, ignore upstream `version` and `scripts`.
- Unknown `package.json` fields are ignored by default; `dependencyPackageJsonFields` (PR 10) is add-only, with `!` reserved.
- SmartestEdu/app changes deferred; scope is luchta only.
- User approved two PR 4 changes: digest records include root `resolutions` replacements as written on every overridden record; external pairs also fix selected dependencies overridden by a relative root `patch:`.
- Path dependency gaps found during PR 4 review (confirmed with Yarn 4.18.1 and Yarn 1.22.22) were deferred to PRs 11 and 12 (T12, T13) so they ship together in one round of misses.

### Deliveries so far
- PR 1 (T1): #1404, merged as `5cffb3f`.
- PR 2 (T2): #1409, merged as `6e615d6`.
- PR 3 (T3): #1419, merged as `a3c2612`.
- PR 4 (T4, T5): #1424, merged as `f757365`.
- PR 5 (T6): #1431, merged on 2026-12-31.
- PR 6 (T7): active on `feat/javascript-monorepo-caching-gaps-6`.

### Implementation notes (T1–T6)
- **T1 (`luchta-workspace`)**: `canonical_manifest_bytes`, `manifest_declarations`, `PackageGraph::declared_workspace`, `check_manifest`, `check_root_manifest`, `check_lockfile`, `CurrentLockfile`. Explicit `serde_json/preserve_order` added so `cargo install` keeps JSON key order. Snapshot/lookup tables sit behind `Arc`. Discovery inconsistencies become `Inconsistent` records.
- **T2 (`luchta-cli`)**: `graph_check.rs` (`CheckedManifests`, `graph_is_stale`), `lockfile_state.rs` (`RevalidatedLockfile::current()` rereads bytes and reparses only on change — 3.3 ms vs 238 ms on a 7.7 MB lockfile), `run/dispatch/dependency_pairs.rs` (`cache_pkg_dep_pairs`, `storable_after_run`), `UNKNOWN_DEPENDENCIES`, `RunReason::PkgDepsUnknown`, separate `DecisionPermits` pools for lookup vs non-lookup tasks.
- **T3 (`workspace_identity.rs`)**: `WorkspaceIdentities::new(extra_fields)` and `.pairs(...)`, keyed by path, manifest text, and lockfile `Arc::ptr_eq` (never raw pointers). Added `workspace_root`, `path_in_workspace`, and `locator_bound_range` on `PackageGraph`.
- **T4 (`cache_ctx.rs` + `workspace_identity/closures.rs`)**: `IdentifiedGraph { package_graph, identities }` threaded through `run`, shared cache, `why`, `await`, `--since`, and watch snapshot. `Closures` memoizes external lockfile BFS per lockfile `Arc`. Timing on 440 packages / 1,500 lockfile entries (median of 5 warmed runs): large closures 868 ms -> 802 ms; small closures 720 ms -> 750 ms (25 runs).
- **T5 (docs)**: Added `dependencies` filtering/recipes section and built-in 16-field list to `README.md`, updated `TaskDefinition::dependencies` doc comment, `examples/luchta-config.mts`, and `locator_bound_range` doc comment. Verified all 8 recipes in a scratch workspace (0 warnings, 16/16 hit on second run).
- **T6 (watch)**: `LockfileWatchState::recheck_for` separates `Recheck::Resolution` from `Recheck::Manifests`. `WatcherHandle::has_member_manifest` tracks former members and symlink targets. `CycleReport` and `InterruptedRun` carry unfinished tasks across cancelled non-failing cycles, with a two-interruption cap forcing the next cycle to finish. Failures clear leftovers, matching `main`. `all_requests_match` drops leftovers when `-p` or literal task requests stop matching. Named and nameless roots map to `//root` for requested-task checks. Timing on 440 packages / 1,500 lockfile entries: 410–425 ms with lockfile, 365–380 ms without, off the loop.
- **T6 verification findings (resolved in round 5)**: Cycle 3 reproduced selection regressions from the earlier Waiting/Ready state (later removed in favor of main's failure policy). Cycle 4 reproduced missed `watch -T lint` invalidations for root tasks and early exit on interrupted request removal; both were fixed and approved in cycle 5.

### T7 (oxlint and ast-grep workers)
- `luchta-oxlint-worker` (`merge_inputs` in `src/main.rs`): keeps worker defaults first, then appends new declared inputs unsorted because `task_spec_hash` is order-sensitive. Tasks without declared `inputs` keep their exact cache key.
- `luchta-ast-grep-worker` (`resolve_inputs` in `src/main.rs`): keeps every declared input (not only `#...`), sorted and deduplicated as before. Renamed `declared_inputs` to `worker_inputs`.
- Engine `!` negations are global excludes applied to every include, so declared exclusions also exclude files matched by worker patterns (cache only; files are still linted).
- Verified with old vs new binaries on one cache: only tasks with newly preserved declared inputs miss once. Previously dropped stale/invalid entries (`pkg#path` for an unknown package, `../x`) are now validated and fail the task instead of being ignored.
- All other bundled workers already preserve declared inputs.
- Checks on code: `cargo fmt`, `cargo clippy -D warnings`, `cargo nextest run --workspace --no-fail-fast` (2747 passed, 3 skipped), `cargo xtask quality --base 68e85b45` (0 added or worse). README clarified afterwards (docs only).

### CI note for PR 10
- CI's "Workers package" job type-checks `examples/luchta-config.mts` (no Rust check does). Avoid `*/` inside JSDoc comments (such as `["**/*"]`), and run `cargo build --workspace` plus `npm ci && npm run typecheck && npm test && npm run test:e2e` in the workers package when touching it.

### Carryover and open items
- PRs 11–12 (T12, T13): Berry relative root `patch:` below externals; Berry plain-path root `resolutions`; package's own `file:`, plain path, relative `patch:`, and non-workspace `portal:`; Yarn 1 upstream workspace `file:`.
- PR 5 carryover: time watch snapshot synchronously on large workspace (move to `spawn_blocking` if needed); accepted limit for failing task writing changing bytes to dependent's outside input; nested git repo `watched_input_path` finding declined.
- PR 5 cycle-5 optional: under `-T`, nameless-root-only rerun can be lost if postponed by a change selecting nothing; `crates/luchta-cli/AGENTS.md` note on `yarn.lock` unrequested check for nameless root; e2e tests for root `package.json` edit and absent lockfile.
- PR 10: consider single owned type for `IdentifiedGraph` when adding configured fields.
- Optional: cache `--since` base manifest text; report `--since` closure errors once per cause; align `peerDependencies` non-object handling; `await` edge tests; `examples/luchta-config.mts` `#` selector comment.

### Baseline verification
- Baseline at `4a8fc89d`: `cargo nextest run --workspace --no-fail-fast` — 2379 passed, 3 skipped.
- PR 1 (T1): 2408 passed, 3 skipped.
- PR 4 (T4): 2568 passed, 3 skipped; targeted suites passed.
- PR 5 (T6): 2696 passed, 3 skipped (before round 5).
- PR 6 (T7): 2747 passed, 3 skipped.
