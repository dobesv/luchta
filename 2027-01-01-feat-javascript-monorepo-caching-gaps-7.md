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

- `crates/luchta-cli/src/cache_ctx.rs` owns the pairs. `gather_pkg_dep_pairs_filtered`, `gather_pkg_dep_pairs` and `gather_pkg_dep_pairs_from_source` all reach `pairs_for_dependency_roots`, which previously skipped workspace overrides and anything `is_covered_elsewhere` accepted.
- Pairs are `Vec<(String, String)>`, hashed by `pkg_dep_hash` in `crates/luchta-cache/src/hashing.rs`.
- Callers: `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`.
- An absent lockfile previously returned no pairs before manifests were read. A corrupt lockfile disables caching for the task. Only `yarn.lock` (Yarn 1 and Berry) is supported.
- `^**/*` selects declarations *of* direct workspace dependencies, not those packages themselves. `^^**/*` does so for all transitive ones, `lib#**/*` for `lib`, `#**/*` for the root manifest.
- `PackageGraph` edges and `workspace_dependency_bindings` omit optional and peer dependencies and self-links.
- `task_graph.rs` applies a worker's `Modify.inputs` as a replacement list, with no repository root or package index available there.
- `serde_json/preserve_order` was active only through feature unification before T1.
- The tsrs and Go TypeScript workers drop extended tsconfigs outside the package, with comments saying the package-dependency hash covers them. It doesn't.

### Decisions and Design

Flow diagram: [How a task's `dependencies` filter contributes to its cache key](visual-c400265c951859977865c5f02cd93303aaded49f972df28c4ec79838a15f6845.html).

#### Pairs

Additive: every external pair produced today is still produced. Workspace roots add:

- `("workspace-root:<declaring package path>:<declared name>", "<target path>")` for each selected root bound to a workspace.
- `("workspace:<target path>", "<hex digest>")` for each workspace package reached, once, using a visited set.

Paths are repository-relative with `/` separators, `.` for the root.

#### Digest

BLAKE3 over a serialized, unambiguous encoding of:

1. Canonical manifest: only the built-in fields that are present (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, `dependenciesMeta`) plus `dependencyPackageJsonFields`, top-level keys sorted, nested order preserved.
2. One record per declaration across all four maps, sorted, each including which map it came from.

| Declaration binds to | Record |
|---|---|
| Workspace package | Declared name and target path (no range). For a portal, also the installed portal's sorted closure pairs |
| External, found in the lockfile | Declared name and its sorted closure pairs, resolved from that package |
| External, lockfile absent or missing entry | Declared name and declared range, marked unresolved |
| External peer | Declared name and declared range |

#### Resolution

Apply in order to selected roots and nested declarations:

1. A `resolutions` override to a workspace.
2. A portal to a workspace member (override or direct): target workspace plus installed portal's lockfile closure.
3. Any other replacement: today's external behaviour.
4. No override and `installed_from_registry`: external only.
5. Otherwise, the workspace the declaration binds to via `WorkspaceTargets::classify`.

A workspace reached only through an override below an external package stays excluded.

#### Freshness and Reuse

- Read current manifest text through `ManifestSource`. Keep `--since` base and working sources separate.
- Keep a snapshot of resolution-relevant manifest fields (`name`, `workspaces`, dependency maps, `packageManager`, ordered `resolutions`) and lockfile facts (dialect, alias targets).
- Revalidate the lockfile by bytes before each lookup; reuse parsed state when bytes match.
- After a task succeeds, gather pairs again and compare with the pre-run pairs. On mismatch or error, skip local and shared writes while keeping the output hash in memory.
- Memoize package digests per run by `(path, exact manifest text, lockfile Arc identity)`. Never share memos across `--since` sides or watch graph rebuilds.

#### Extended tsconfigs

Workers report paths relative to their own directory. The engine maps worker-added positive paths starting with `../` or passing through `node_modules` or `.yarn` to `pkg#path` or `#path` relative to the workspace root, dropping paths that remain outside or under `node_modules`/`.yarn`. User-written `../` inputs still fail with `PathEscape`.

## Tasks

- [x] **T1** (PR 1, COMPLETED — #1404 merged as `5cffb3f`): Canonical manifest bytes, resolution snapshot and declaration lookup (`crates/luchta-workspace/src/manifest_identity.rs`, `package_graph.rs`, explicit `serde_json/preserve_order`).
- [x] **T2** (PR 2, COMPLETED — #1409 merged as `6e615d6`): Compare dependency pairs before writing a record (`graph_check.rs`, `lockfile_state.rs`, `run/dispatch/dependency_pairs.rs`).
- [x] **T3** (PR 3, COMPLETED — #1419 merged as `a3c2612`): Recursive collector and memo (`crates/luchta-cli/src/workspace_identity.rs`).
- [x] **T4** (PR 4, COMPLETED — #1424 merged as `f757365`): Use workspace identities in every cache path (`cache_ctx.rs`, `workspace_identity/closures.rs`, `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`).
- [x] **T5** (PR 4, COMPLETED — #1424 merged as `f757365`): Document the `dependencies` filter and 8 per-task recipes (`README.md`, `luchta-types`, `examples/luchta-config.mts`, changeset).
- [x] **T6** (PR 5, COMPLETED — #1431 merged): Include member manifests in the watch baseline (`watch/lockfile_watch.rs`, `watch/driver.rs`, `watch/driver/interrupted.rs`, `watch/registry.rs`, e2e tests).
- [x] **T7** (PR 6, COMPLETED — #1433 merged as `f3a5abb`): Merge declared inputs with worker inputs in `luchta-oxlint-worker` and `luchta-ast-grep-worker`.
- [ ] **T8** (PR 7, in_progress — branch `feat/javascript-monorepo-caching-gaps-7`): Report `package.json` as an input in `luchta-tsrs-worker` and `luchta-tsc-worker`.
  - Files: `crates/luchta-tsrs-worker/src/inputs.rs`, `tests/resolve.rs`, `tests/protocol.rs`, `crates/luchta-cli/tests/cache_tsrs_worker_e2e.rs`, `patches/luchta.patch`, `README.md`, `.changeset/track-package-json-in-typescript-workers.md`.
  - Acceptance criteria: With each real worker binary: first run, hit with no change, miss after an `imports` edit. Declared inputs merged with no duplicate.
  - Verification: tsrs tests via nextest; Go `TestResolveInputs` and `TestServeResolveTaskMergesDeclaredInputs`; real-binary sequences recorded below.
- [ ] **T9** (PR 8, PENDING): Normalize worker-added inputs outside the package in the engine.
- [ ] **T10** (PR 9, PENDING): Report the whole `extends` chain from both TypeScript workers.
- [ ] **T11** (PR 10, PENDING): Add `dependencyPackageJsonFields` config option.
- [ ] **T12** (PR 11, PENDING): Find path-based root replacements in the Berry lockfile.
- [ ] **T13** (PR 12, PENDING): Find path dependencies by their declaring package.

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

### User decisions and design refinements
- Tracking workspace manifests by default with opt-out (`[]` or tools-only filter), keeping `^build` direct-only, including upstream `devDependencies`, ignoring upstream `version`/`scripts` and unknown fields, and adding `dependencyPackageJsonFields` (add-only, `!` reserved) were all approved.
- Each selected root records `declared name -> target path`, every declaration resolves independently with its map kind, and manifest/lockfile freshness snapshots disable caching for a task if resolution-relevant fields drift after graph construction.
- For PR 4: digest records include root `resolutions` replacements as written; external pairs also track selected dependencies overridden by a relative root `patch:`.
- For PRs 11 and 12 (deferred at user request after PR 4 review): real Yarn (4.18.1 and 1.22.22) checks confirmed four untracked path-dependency cases documented under README "Untracked path dependencies": Berry relative root `patch:` below an external package, Berry plain-path root `resolutions`, a package's own `file:`/plain-path/relative `patch:`/installed `portal:`, and Yarn 1 `file:` dependencies of upstream workspaces.
- CI's "Workers package" job type-checks `examples/luchta-config.mts` (PR 10 will touch it): run `cargo build --workspace`, `npm ci`, `npm run typecheck`, `npm test`, and `npm run test:e2e` in `packages/workers` when changing it.

### Prior PR notes (T1–T7)
- **T1:** `canonical_manifest_bytes`, `manifest_declarations`, `PackageGraph::declared_workspace`, `check_manifest`, `check_root_manifest`, `check_lockfile`, `CurrentLockfile`. Added explicit `serde_json/preserve_order`. `WorkspaceError::ChangedSinceGraph` covers edits between discovery and graph construction as well as later edits.
- **T2:** `CheckedManifests`, `RevalidatedLockfile` (rereads bytes; 7.7 MB lockfile reread 3.3 ms vs 238 ms parse), `storable_after_run`, `UNKNOWN_DEPENDENCIES`, `DecisionPermits`, `RunReason::PkgDepsUnknown`.
- **T3:** `WorkspaceIdentities::pairs` with `Arc::ptr_eq` lockfile memoization, `workspace_root()`, `path_in_workspace()`, `locator_bound_range()`.
- **T4/T5:** `IdentifiedGraph` across run, shared cache, `why`, `await`, `--since`, and watch snapshot; `workspace_identity/closures.rs` memoizes external BFS closures per lockfile `Arc`. Timing on 440 packages / 8 layers / 1,500 lockfile entries (median of 5 warmed runs): 868 ms before vs 802 ms after (large closures); 720 ms vs 750 ms (small closures, 25 runs). All 8 README recipes ran 16/16 with 0 warnings and hit 16/16 on the second run.
- **T6 (watch):** `LockfileWatchState::recheck_for` returns `Recheck::Resolution` or `Recheck::Manifests`; `WatcherHandle::has_member_manifest` includes former members and symlink targets. After user review, failures follow `main`'s behaviour (nothing carried over after a failure), while cancelled failure-free cycles continue unfinished requested tasks (capped at 2 interruptions). Round 5 fixed root package (`//root`) invalidation for named and nameless roots, dropped leftovers when `-p`/literal requests no longer match (`all_requests_match`), and added `must_finish` on `RunningCycle`. Release timing on 440 packages / 1,500 lockfile entries: 410–425 ms with lockfile, 365–380 ms without.
- **T7 (oxlint, ast-grep):** oxlint's `merge_inputs` keeps worker defaults first and appends new declared entries unsorted to preserve cache keys for tasks without declared inputs; ast-grep's `resolve_inputs` merges all declared inputs with `worker_inputs`, sorted and deduplicated.

### T8 / PR 7: `package.json` as an input of both TypeScript workers
- **Changes:**
  - Rust: `resolve_inputs` in `crates/luchta-tsrs-worker/src/inputs.rs` always inserts `package.json` into its `BTreeSet`.
  - Go: `ResolveInputs` in `tsc/internal/luchta/compile.go` (in `patches/luchta.patch`) calls `inputs.Add("package.json")` after the tsconfig candidates loop.
  - Tests: tsrs `tests/resolve.rs` and `tests/protocol.rs` (also has an exact `assert_resolved` input list); Go `TestResolveInputs` and `TestServeResolveTaskMergesDeclaredInputs`; new `crates/luchta-cli/tests/cache_tsrs_worker_e2e.rs` running the real `luchta` and `luchta-tsrs-worker` binaries.
  - Docs/changeset: README worker **Inputs** paragraph and recipe row, `.changeset/track-package-json-in-typescript-workers.md` (`luchta: patch`).
- **Decisions:**
  - Report `package.json` even when absent so creating it later invalidates cache (`file_entry_from_path` records missing literals as absent).
  - Sorted set merged with declared inputs, so a declared `package.json` appears once.
  - No worker version bump (`workerRevision` / `LUCHTA_TOOL_VERSION`): the longer input list already changes the key, and tasks that already list `package.json` keep hitting.
  - Extended configs outside the package remain for PRs 8 and 9; PRs 8 and 9 should update the new README sentence saying to list them by hand.
- **Patch regeneration:** Run in a detached worktree with `git submodule update --init vendor/typescript` (pinned at `e26b8d24bee09bf66d59941912166c5aa7975d20`), apply `patches/upstream-pnp.patch` and commit locally to exclude PnP hunks, apply `patches/luchta.patch`, edit and run `gofmt`/`go vet`/`go test ./internal/luchta/...`, regenerate with `git -C vendor/typescript -c core.abbrev=10 diff --cached --binary > patches/luchta.patch`, reset vendor to the pinned commit before `cargo xtask build-worker --target x86_64-unknown-linux-gnu`.
- **Real-binary runs:** Automated for `luchta-tsrs-worker` in `cache_tsrs_worker_e2e.rs`. Go `luchta-tsc-worker` requires Go and the submodule, so both were also run by hand with a temp git-initialized workspace (`app#types` with `imports["#value"]` switching `./src/one.ts` → `./src/two.ts`, then `version` `1.0.0` → `1.0.1`):
  - `luchta-tsc-worker` (this change): first run miss (`"one"`), no change hit (`⏩ 1`, `"one"`), `imports` edited miss (`"two"`), no change hit (`⏩ 1`, `"two"`), `version` edited miss (`"two"`).
  - `luchta-tsrs-worker` (this change): first run miss (`"one"`), no change hit (`⏩ 1`, `"one"`), `imports` edited miss (`"two"`), no change hit (`⏩ 1`, `"two"`), `version` edited miss (`"two"`).
  - Base workers after editing `imports`: both hit (`⏩ 1`) with stale `"one"`.
  - Upgrade check (base → new on one cache): tasks with no `inputs` missed once then hit; tasks already listing `inputs: ["package.json"]` hit immediately.
  - Root task (`#types`, `luchta run -T types`): first run miss, hit, then miss after `imports` edit with both workers.
- **Checks (head `597b0087562a517756b0507776f19fd0ad481e40`, base `d070c7479ee6f5960d0fb155f45470b1d4ad0a88`):**
  - `cargo fmt --all -- --check`: clean.
  - `cargo clippy --workspace --all-targets -- -D warnings`: pass.
  - `cargo nextest run --workspace --no-fail-fast`: 2748 passed, 3 skipped.
  - `cargo xtask quality --base d070c7479ee6f5960d0fb155f45470b1d4ad0a88`: 0 added or worse.
  - Go (CI has no `go test` step): `go test ./internal/luchta/...` pass at base and with change, `gofmt` and `go vet` clean.
  - `cargo xtask build-worker --target x86_64-unknown-linux-gnu`: pass.
  - Confirmed `cache_tsrs_worker_e2e.rs` fails when the `inputs.rs` change is reverted.

### Open / carryover items
- PR 10: consider combining `IdentifiedGraph` fields when adding `dependencyPackageJsonFields`; update `examples/luchta-config.mts` JSDoc for `#` selector.
- Watch follow-ups: synchronous snapshot timing on large repos; nameless-root rerun loss under `-T` when postponed by a non-selecting edit; `crates/luchta-cli/AGENTS.md` wording on lockfile-less watch and `yarn.lock` root-only edits.
- Optional perf/cleanup: cache base-tree manifest text in `--since`; report distinct closure errors in `--since`; review `peerDependencies` non-object handling in `DependencyRoots::read`.
