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

Expected behaviour, for `app` → `lib` → `deep`, all workspace packages:

| Change | Default filter | `[]` or tools-only filter |
|---|---|---|
| `exports` of `lib` or `deep`, including a reorder of its conditions | rerun | hit |
| Lockfile-only bump of an external package used by `lib` or `deep`, including through `devDependencies` | rerun | hit |
| `version`, `scripts`, `description` or an unlisted field such as `stylelint` of `lib` or `deep` | hit | hit |
| `stylelint` of `lib` or `deep`, with `dependencyPackageJsonFields: ["stylelint"]` | rerun | hit |
| Lockfile bump of a package nothing in the closure uses | hit | hit |
| Upstream `exports` edit in a repository without a lockfile | rerun | hit |

Non-goals:

- `^build` stays limited to direct dependencies. `^^build` is the existing way to track transitive outputs.
- No config key besides `dependencyPackageJsonFields`, and no per-task version of it. No JSON-field input selector, negation in `dependencies`, inheritance for `pkg#task` overrides, or import tracing.
- A task's own `package.json` stays an ordinary input. It isn't added implicitly.
- Package selection in `--since` and watch keeps ignoring task filters.
- `--since` failing to select `#**/*` users after a root-only bump is a separate issue.
- `luchta why` keeps saying "package dependencies changed" without naming the package.
- No changes to SmartestEdu/app, and no work on #1280 (malformed root manifests).

### Repository Knowledge

Read at `4a8fc89d16676ff090de2a4a5fd2c5e9e8fc8796`.

- `crates/luchta-cli/src/cache_ctx.rs` owns the pairs. `gather_pkg_dep_pairs_filtered` selects roots with `select_dependency_roots`; `gather_pkg_dep_pairs` and `gather_pkg_dep_pairs_from_source` are unfiltered. All reach `pairs_for_dependency_roots`, which previously skipped workspace overrides and anything `is_covered_elsewhere` accepted.
- Pairs are `Vec<(String, String)>`, hashed by `pkg_dep_hash` in `crates/luchta-cache/src/hashing.rs`. Only the hash is stored.
- Callers: `run/dispatch.rs::cache_pkg_dep_pairs`, `live_cache_state.rs::build_live_task_state`, `dep_closure_diff.rs::ClosureSide::closure`, `watch/lockfile_watch.rs`.
- Only `yarn.lock` (Yarn 1 and Berry) is supported. A corrupt lockfile is an error that disables caching for the task.
- Alias, `resolutions` and portal behaviour comes from #1200, #1265 and #1314. Connector hash forwarding comes from #336.
- `serde_json/preserve_order` was active only through feature unification before PR 1.

### Decisions and Design

Decided by the user:

- Track workspace dependencies by default, with a way to opt out where they don't matter (Babel, ESLint without types).
- Keep `^build` and `^^build` as they are.
- Extend `dependencies` instead of adding a `manifests` key; include upstream `devDependencies`; ignore upstream `version` and `scripts`.
- Ignore unknown `package.json` fields, and let the config say which fields matter (`dependencyPackageJsonFields`, add-only).
- Change luchta only for now.

Flow diagram: [How a task's `dependencies` filter contributes to its cache key](visual-c400265c951859977865c5f02cd93303aaded49f972df28c4ec79838a15f6845.html).

#### Pairs

The change is additive: every external pair produced today is still produced. Workspace roots add:

- `("workspace-root:<declaring package path>:<declared name>", "<target path>")` for each selected root bound to a workspace.
- `("workspace:<target path>", "<hex digest>")` for each workspace package reached, once, using a visited set.

Paths are repository-relative with `/` separators, `.` for the root. A direct self-link is ignored; a cycle through another package includes the task's own package.

#### Digest

BLAKE3 over an unambiguous encoding of:

1. The canonical manifest: built-in fields (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, `dependenciesMeta`) plus `dependencyPackageJsonFields`, with top-level keys sorted and nested order preserved.
2. One record per declaration, sorted, including which of the four maps it came from: workspace (declared name and target path, plus portal closure pairs if applicable), external found in lockfile (declared name and sorted closure pairs), external unresolved (declared name and range, marked unresolved), or external peer (declared name and range).

#### Resolution

Applied in order to selected roots and nested declarations:

1. A `resolutions` override to a workspace: that workspace.
2. A portal to a workspace member (override or direct): the target workspace, plus the installed portal's lockfile closure.
3. Any other replacement: existing external behaviour.
4. No override and `installed_from_registry`: external only.
5. Otherwise, the workspace the declaration binds to via `WorkspaceTargets::classify`.

Workspace-bound optional and peer dependencies are resolved on demand and never become graph edges. Workspaces reached only through an override below an external package stay excluded.

#### Freshness and Reuse

- Each collection reads current manifest text through its `ManifestSource`, keeping `--since` sides separate.
- Keep a snapshot of resolution-relevant manifest fields (`name`, `workspaces`, dependency maps, `packageManager`, ordered `resolutions`) and lockfile facts (dialect, confirmed alias targets). Mismatches return an error so the task runs with no lookup and no write.
- Revalidate the lockfile by bytes before each lookup and after a task succeeds; compare pairs before writing. `dependencies: []` skips the second gathering.
- Within one run, memoize a package's digest by path, exact manifest text and lockfile `Arc` identity. Never share memos across `--since` sides or watch rebuilds.

#### Extended tsconfigs

Workers know only their own directory and report paths relative to it. The engine normalizes worker-added paths beginning with `../`, or containing a `node_modules` or `.yarn` segment, to `pkg#path` or `#path` relative to the workspace root. User-written `../` inputs still fail with `PathEscape`.

- Only positive paths and globs are mapped. Worker-derived exclusions that leave the package are dropped.
- Canonicalize the part before the first glob character (or the longest existing ancestor if missing), then drop results outside the workspace root or still containing `node_modules` or `.yarn`.
- Configs extended from npm packages are covered by `dependencies`, not inputs.

#### Alternatives rejected

- A separate `manifests` filter, JSON-field inputs (`package.json#exports`), implicit `^^package.json`, and ignoring upstream `devDependencies`.

## Prerequisites

- Checks for every PR: `cargo fmt --all -- --check`, clippy with CI's flags, `cargo nextest run --workspace --no-fail-fast`, and `cargo xtask quality --base <base>`.
- PRs 7 and 9 edit `patches/luchta.patch` and run Go tests (`go test ./internal/luchta/...` in `vendor/typescript/tsc` with both patches applied).
- Add a `.changeset/<slug>.md` (`minor` for PRs 4 and 10, `patch` for other behaviour changes).

## Tasks

- [x] **T1** (PR 1, COMPLETED): Canonical manifest bytes, resolution snapshot and declaration lookup (`luchta-workspace/src/manifest_identity.rs`, `package_graph.rs`, explicit `serde_json/preserve_order`).
- [x] **T2** (PR 2, COMPLETED): Compare dependency pairs before writing a record (`graph_check.rs`, `lockfile_state.rs`, `run/dispatch/dependency_pairs.rs`).
- [x] **T3** (PR 3, COMPLETED): Build the recursive collector and memo (`crates/luchta-cli/src/workspace_identity.rs`).
- [x] **T4** (PR 4, COMPLETED): Use workspace identities in every cache path (`cache_ctx.rs`, `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`).
- [x] **T5** (PR 4, COMPLETED): Document the filter and per-task recipes (`README.md`, `luchta-types`, `examples/luchta-config.mts`, changeset).
- [x] **T6** (PR 5, COMPLETED): Include member manifests in the watch baseline (`watch/lockfile_watch.rs`, `watch/driver.rs`, `watch/registry.rs`).
- [x] **T7** (PR 6, COMPLETED): Merge declared inputs with worker inputs in oxlint and ast-grep.
- [x] **T8** (PR 7, COMPLETED): Report `package.json` as an input in both TypeScript workers (`luchta-tsrs-worker` and `patches/luchta.patch`).
- [x] **T9** (PR 8, closed): Normalize worker-added inputs outside the package (`crates/luchta-engine/src/worker_inputs.rs`, `task_graph.rs`, `input_expansion.rs`, CLI callers, README, changeset).
- [ ] **T10** (PR 9, PENDING): Report the whole `extends` chain from both TypeScript workers (`luchta-tsrs-worker`, `patches/luchta.patch`).
- [ ] **T11** (PR 10, PENDING): Add `dependencyPackageJsonFields` top-level config option (`minor`).
- [ ] **T12** (PR 11, PENDING): Find path-based root replacements in the Berry lockfile (relative `patch:` below an external package and plain paths `./`, `../`, `/`).
- [ ] **T13** (PR 12, PENDING): Find path dependencies by their declaring package (`file:`, plain path, relative `patch:`, non-workspace `portal:`, Yarn 1 workspace `file:`).

## Success Criteria

| Requirement | Task | Evidence |
|---|---|---|
| R1, R2, R3 | T1, T3, T4 | Behaviour table and dependency-kind tests |
| R4 | T1, T3, T4, T11 | Digest unit tests, version-only and unknown-field hits, configured-field rerun |
| R5 | T4, T6 | Shared cache, `why`, `--since` and watch tests |
| R6 | T2, T4 | Mid-run edit tests on both stores |
| R7 | T7, T8, T9, T10 | Worker resolve tests, and run, hit and miss sequences |
| R8 | T5 | Recipes run as cached tasks without warnings |

## Decisions and learnings

### Delivery status
- PR 1 (T1): merged as #1404 (`5cffb3f`).
- PR 2 (T2): merged as #1409 (`6e615d6`).
- PR 3 (T3): merged as #1419 (`a3c2612`).
- PR 4 (T4, T5): merged as #1424 (`f757365`).
- PR 5 (T6): merged as #1431.
- PR 6 (T7): merged as #1433.
- PR 7 (T8): merged as #1444 (`b20c61a`).
- PR 8 (T9): open as #1446 on `feat/javascript-monorepo-caching-gaps-8` (review fixes committed; release together with PR 9).

### Key design refinements during execution
- **T1**: `canonical_manifest_bytes`, `manifest_declarations`, `declared_workspace`, `check_manifest`, `check_root_manifest`, and `check_lockfile` live in `luchta-workspace`. Declared `npm:` aliases are checked per declaring package so unrelated flips don't disable caching workspace-wide. Discovery captures initial root `name`/`workspaces` and member `name`; mismatches mark the record inconsistent for the life of that graph.
- **T2**: `RevalidatedLockfile::current()` rereads `yarn.lock` bytes and reparses only when bytes change. `UNKNOWN_DEPENDENCIES` skips both lookups when dependencies can't be collected.
- **T3/T4**: `WorkspaceIdentities` is paired with `PackageGraph` via `IdentifiedGraph`; one instance per graph, never reused across `--since` sides or watch rebuilds. `workspace_identity/closures.rs` memoizes external lockfile closures per lockfile `Arc` (checked with `Arc::ptr_eq`). Digest records include the root `resolutions` replacement as written, and external pairs find selected dependencies replaced by a relative root `patch:`.
- **T4 timing**: 440 packages in 8 layers, 1,500 lockfile entries (median of 5 warmed runs): large external closures 868 ms before, 802 ms after; small closures 720 ms before, 750 ms after.
- **T5 docs**: All 8 README recipes passed `luchta check`, ran cleanly with 0 warnings, and hit cache on the second run. Note that CI's "Workers package" job type-checks `examples/luchta-config.mts` (PR 10 will touch it and must run that job locally).
- **T6 watch**: `LockfileWatchState::recheck_for` distinguishes `Recheck::Resolution` and `Recheck::Manifests`. Interrupted cycles keep main's failure semantics (nothing carried over after a failure), continue unfinished requested tasks on non-failing cancellation, and stop cancelling after two interruptions (`must_finish`). Root tasks map to `//root`, and `all_requests_match` prevents stale leftover requests from exiting watch early.
- **T7 workers**: oxlint appends new declared entries unsorted (because `task_spec_hash` is order-sensitive); ast-grep keeps declared inputs sorted and deduplicated. No other bundled worker drops declared inputs.
- **T8 TypeScript workers**: Both `luchta-tsrs-worker` and Go `ResolveInputs` always add `package.json`. No worker version bump needed since the longer input list changes the key. Verified real-binary run/hit/imports-miss/version-miss sequences for both workers. Go `patches/luchta.patch` must be regenerated with `core.abbrev=10` in a separate worktree after committing `patches/upstream-pnp.patch` as a base commit.
- **T9 worker-reported outside inputs**:
  - `WorkerInputNormalizer::normalize` runs in `ResolvedPipeline::apply_modification` (`task_graph.rs`) so run, watch, `why`, `list`, `logs`, `await`, and `check` agree with no protocol change.
  - Exact text matches to declared inputs are left untouched so user `../` still fails with `PathEscape`.
  - Own entries starting with `..`, `node_modules`, or `.yarn` (or bare paths containing `node_modules`/`.yarn` deeper in) are mapped to `pkg#path` of the deepest workspace package, `#path` for root, or bare path if landing in the task's own package.
  - Mapped literal paths whose real name has glob characters are also placed in `TaskDefinition::literal_inputs` (unserialized, unhashed) so `expand_task_inputs` emits a literal `ResolveRequest`.
  - Results outside the workspace root, results still containing `node_modules`/`.yarn` (including glob parts), and exclusions starting with `../` are dropped without error.
  - Both TypeScript workers already report raw `include` entries, so `../shared/types/**/*` now resolves and caches instead of failing with `PathEscape`. Extended configs outside the package still wait for PR 9.
  - PR 1446 review fixes strengthened `worker_resolve_inputs_regression.rs` (exclusion controls and edits to every reported workspace file) and documented escaping of glob characters in `README.md`, `luchta-worker/src/lib.rs` and `protocol.ts`. No production behaviour changed.

### Follow-ups and known limits for later PRs
- **PR 9 (T10) must settle**:
  1. Paths leaving the package without starting with `../` (e.g. `./../x`, `config/../../lib/**`) still fail with `PathEscape`.
  2. Worker exclusions are global and match mapped inputs from other packages (e.g. `!dist/**` also excludes `lib#dist/index.d.ts`).
  3. PnP virtual paths (`.yarn/__virtual__/...`) are dropped by the `.yarn` rule even when pointing at a workspace.
  4. `urania4-F2`: both TypeScript workers report tsconfig `include` entries unescaped; escape literal glob characters before reporting.
  5. Consider directory literals, backslash handling, escaped literals inside the package, and tidying the README sentence about install directories for prefixed entries.
- **PR 8 follow-up review (deferred, key/behaviour change)**:
  - A directory literal (including a symlinked directory whose name has glob characters) fails with "Is a directory" and runs uncached every time; `await` never reports ready.
  - `normalize_path` in `luchta-cache/src/resolve.rs` converts `\` to `/` even on Unix, so `[x]\b/a.json` and `[x]/b/a.json` share one record path.
  - `urania4-F1`: a reported symlink that moves from A to B after graph build and before the task reads it hashes A on both snapshots, so B's outputs are stored under A's key.
- **PRs 11 and 12 (T12, T13) path dependencies** (confirmed with Yarn 4.18.1 and 1.22.22):
  1. Berry: relative root `patch:` below an external package.
  2. Berry: plain-path root `resolutions` (`./`, `../`, `/`).
  3. Package's own `file:`, plain path, relative `patch:`, and non-workspace `portal:`.
  4. Yarn 1: `file:` dependency of an upstream workspace (recorded with the package path prefixed).
- **Other optional carryover**:
  - `IdentifiedGraph` pairing can become one owned type in PR 10.
  - Watch manifest snapshots run synchronously on the watch loop when triggered; consider `spawn_blocking` if slow on large workspaces.
  - CI has no `go test ./internal/luchta/...` step.
  - Nested `package.json` files (e.g. `src/esm/package.json`) are only tracked by TypeScript workers if an `include` matches them.
