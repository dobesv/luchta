# Close JavaScript monorepo caching gaps

## Summary

Make the `dependencies` filter cover workspace packages, and stop bundled workers losing or omitting inputs.

Luchta can restore a stale result when a workspace dependency's `package.json` or external packages change, because the package-dependency hash skips workspace packages. This plan makes the existing `dependencies` task filter cover workspace packages, recursively and by default. A task that doesn't care, such as a Babel transpile, opts out by narrowing the filter. The plan also fixes bundled workers that discard declared inputs or fail to report files they read, documents how to configure common task types, and fixes path-based dependencies that keys miss today.

## Issue

https://github.com/dobesv/luchta/issues/1401

## Context

### Goals and Non-Goals

- **R1** A workspace package selected by `dependencies` contributes its relevant `package.json` content, its external packages' lockfile closure, and the same for its own workspace dependencies, recursively.
- **R2** Recursion follows `dependencies`, `devDependencies`, and `optionalDependencies`, plus `peerDependencies` that bind to a workspace package.
- **R3** Default stays `["**/*"]`, so R1 applies without configuration. `[]`, or a filter matching only external packages, opts out and keeps the previous hash byte for byte.
- **R4** Only a built-in list of `package.json` fields of workspace dependencies affects the hash, plus any fields added via `dependencyPackageJsonFields`. All other fields, including `version`, `scripts`, and unknown ones, are ignored.
- **R5** Run, shared cache, `luchta why`, `--since`, and watch compute workspace identity with the same code.
- **R6** If a task's dependency pairs differ between start and end, its result isn't stored locally or in the shared cache.
- **R7** Bundled workers keep user-declared inputs (oxlint, ast-grep), and both TypeScript workers report their own `package.json` and extended tsconfig files elsewhere in the repository.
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
- `^build` stays limited to direct dependencies (`^^build` covers transitive outputs).
- No config key besides `dependencyPackageJsonFields` (add-only, global, no per-task override).
- A task's own `package.json` stays an ordinary input.
- Package selection in `--since` and watch keeps ignoring task filters.
- `--since` failing to select `#**/*` users after a root-only bump is a separate issue.
- `luchta why` keeps saying "package dependencies changed" without naming the package.
- Changes to SmartestEdu/app and #1280 are out of scope.

### Design

Flow diagram: [How a task's `dependencies` filter contributes to its cache key](visual-c400265c951859977865c5f02cd93303aaded49f972df28c4ec79838a15f6845.html).

#### Pairs

Additive to existing external pairs. Workspace roots add:
- `("workspace-root:<declaring package path>:<declared name>", "<target path>")` for each selected root bound to a workspace.
- `("workspace:<target path>", "<hex digest>")` for each workspace package reached, once, using a visited set.

Paths are repository-relative with `/` separators (`.` for root). Direct self-links are ignored; cycles through another package include the task's own package.

#### Digest

BLAKE3 over an unambiguous encoding of:
1. Canonical manifest: top-level keys sorted, nested order preserved (so `exports` condition order matters). Built-in fields: `name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, and `dependenciesMeta`. `dependencyPackageJsonFields` extends this list.
2. Sorted declaration records across all four dependency maps, preserving which map each declaration came from. Workspace targets record declared name and target path (no range; portals add the installed portal's sorted closure pairs). Externals record lockfile closure pairs, or declared name/range marked unresolved when missing from the lockfile. External peers record declared name and range. Root `resolutions` replacements are recorded as written on overridden records.

#### Resolution

Applied in order to selected roots and nested declarations:
1. `resolutions` override to a workspace.
2. Portal to a workspace member (override or direct): target workspace plus installed portal's lockfile closure.
3. Any other replacement: external behaviour (selected dependencies replaced by a relative root `patch:` resolve in `yarn.lock`).
4. No override and `installed_from_registry`: external only.
5. Otherwise, workspace binding via `WorkspaceTargets::classify`.

Workspace-bound optional and peer dependencies are resolved on demand and never become graph edges.

#### Freshness & Reuse

- Each collection reads manifests via its `ManifestSource`, checking the root manifest, lockfile facts, and used manifests against the graph snapshot. Mismatches return an error so the task runs uncached without lookup or write.
- Lockfile state is revalidated against file bytes before each lookup and re-gathered after task success; mismatches or errors skip cache writes while keeping output hashes in memory for downstream tasks.
- `dependencies: []` skips the second gathering.
- Within a single graph/run, digests are memoized by package path, exact manifest text, and lockfile `Arc` identity (`Arc::ptr_eq`), never shared across `--since` sides or watch rebuilds. External lockfile closures are also memoized per lockfile `Arc` in `workspace_identity/closures.rs`.

#### Extended tsconfigs (PRs 8–9)

Workers report paths relative to their directory; the engine normalizes positive worker-added paths beginning with `../` or passing through `node_modules` or `.yarn` to `pkg#path` or `#path` relative to the workspace root, dropping paths that still escape or stay under `node_modules`/`.yarn`. User-written `../` inputs still fail with `PathEscape`.

## Tasks

- [x] T1 (PR 1): Canonical manifest bytes, resolution snapshot and declaration lookup — merged as `5cffb3f` (PR #1404).
- [x] T2 (PR 2): Compare dependency pairs before writing a record — merged as `6e615d6` (PR #1409).
- [x] T3 (PR 3): Build the recursive collector and memo — merged as `a3c2612` (PR #1419).
- [x] T4 (PR 4): Use workspace identities in every cache path — merged as `f757365` (PR #1424).
- [x] T5 (PR 4): Document the filter and per-task recipes — merged as `f757365` (PR #1424).
- [x] T6 (PR 5): Include member manifests in the watch baseline (this PR).
- [ ] T7 (PR 6): Merge declared inputs with worker inputs (oxlint, ast-grep).
- [ ] T8 (PR 7): Report `package.json` as an input in both TypeScript workers.
- [ ] T9 (PR 8): Normalize worker-added inputs outside the package.
- [ ] T10 (PR 9): Report the whole `extends` chain from both TypeScript workers.
- [ ] T11 (PR 10): Add `dependencyPackageJsonFields`.
- [ ] T12 (PR 11): Find path-based root replacements in the Berry lockfile.
- [ ] T13 (PR 12): Find path dependencies by their declaring package.

## Decisions and learnings

### User decisions

- Extend `dependencies` to workspace packages, include upstream `devDependencies` by default, ignore upstream `version` and `scripts`.
- Ignore unknown `package.json` fields; `dependencyPackageJsonFields` (PR 10) is add-only for the whole workspace (`!` reserved).
- Keep `^build` direct-only; `^^build` covers transitive outputs.
- PR 4 approved adjustments: digest records include root `resolutions` replacement as written; external pairs resolve selected dependencies overridden by a relative root `patch:`.
- PR 5 (T6): keep `main`'s behaviour after a task failure (nothing carried over after a failure, whether or not the cycle was interrupted). Continue unfinished requested tasks from an interrupted non-failing cycle, bounded to two interruptions before a must-finish cycle. Fix root-task invalidation for dependency `exports` edits (named and nameless roots), avoid premature watch exit when an interrupted removal drops the last matching request, and track `must_finish` on the running cycle.
- Path dependency gaps (confirmed with Yarn 4.18.1 and Yarn 1.22.22) moved to PRs 11–12 so they ship together in one round of key misses.

### PR 5 (T6) implementation & verification

- `LockfileWatchState::recheck_for(changed, members_changed) -> Option<Recheck>` distinguishes `Recheck::Resolution` (lockfile, root manifest with lockfile, rescan) from `Recheck::Manifests` (other root/member manifest edits, package add/remove/move).
- `advance` compares pairs for parsed/parsed and absent/absent lockfiles; lockfile appearance, disappearance, parse failure, or recovery reruns all packages.
- `WatcherHandle::has_member_manifest` uses the watcher's member set, including former members and symlink targets.
- `run_cycle` returns `CycleReport { outcome, was_interrupted, unfinished }`; `InterruptedRun` (`watch/driver/interrupted.rs`) handles `settle`, `left_over`, and `must_finish`.
- `ActiveCycle` holds `RunningCycle { token, must_finish }`, so file changes cannot cancel a must-finish cycle while watcher failure still can.
- `dirty_packages_for_changes` splits `by_own_file` from `by_outside_file`; `unless_unrequested` / `selects_requested_task` avoid reruns when manifest comparisons or outside-input edits affect no requested task (including checking `//root` for root tasks, with nameless roots recorded as `//root` in the watch snapshot).
- `all_requests_match` prevents interrupted removals from keeping stale leftover tasks and ending watch prematurely; validation errors still fire on the next selecting edit, matching `main`.
- `watched_input_path` in `watch/registry.rs` registers inputs outside the package, keeps missing paths so creation/restoration is detected, and registers symlinked inputs under their targets.
- Timing (440 packages, 1,500 lockfile entries, release build): watch baseline comparison 410–425 ms with a lockfile, 365–380 ms without, run off the loop.
- Verification: `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace --no-fail-fast` (2743 passed, 3 skipped), `cargo xtask quality` against `a303421`, and watch tests repeated 15 times idle and 15 under load all pass.
- Watch limits documented in README: new files matching only an outside wildcard (`shared#src/**`), deleted symlink targets coming back, uncached tasks rewriting an input inside a package, tasks writing changing bytes to a dependent's outside input before failing, and edits during a first run inside a must-finish cycle.

### PR 4 & earlier learnings

- PR 4 warmed timing (440 packages, 8 layers, 1,500 lockfile entries): 868 -> 802 ms with large external closures, 720 -> 750 ms with small ones.
- CI's "Workers package" job type-checks `examples/luchta-config.mts`; PRs touching it must run that job locally (`npm ci`, `npm run typecheck`, `npm test`, `npm run test:e2e` after `cargo build --workspace`). Avoid `*/` inside JSDoc comments (e.g. `["**/*"]`).

### Follow-ups carried to later PRs

- PR 10 (T11): wire `dependencyPackageJsonFields` into the five `WorkspaceIdentities::new(Vec::new())` call sites (`run.rs`, `why.rs`, `await_cmd.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`). Consider one owned type replacing `IdentifiedGraph`.
- PR 11–12 (T12, T13): fix Berry relative root `patch:` below externals, Berry plain-path root `resolutions`, a package's own `file:` / plain path / relative `patch:` / nested `portal:`, and Yarn 1 upstream workspace `file:` dependencies.
- Optional watch follow-ups: under `-T`, a rerun concerning only a nameless root when postponed by an edit selecting nothing (`select_packages`); clarify `crates/luchta-cli/AGENTS.md` on `yarn.lock` edits when only a nameless root changed; add e2e tests for a root `package.json` edit and a repo without a lockfile.
- Optional general follow-ups: cache base-tree manifest text in `--since`; report why `--since` selects a package on closure error; review non-object `peerDependencies` handling; move watch snapshot off the loop if large-workspace timing delays Ctrl-C.
