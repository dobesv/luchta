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

- `crates/luchta-cli/src/cache_ctx.rs` owns the pairs. `gather_pkg_dep_pairs_filtered` uses `select_dependency_roots`; `gather_pkg_dep_pairs` and `gather_pkg_dep_pairs_from_source` are unfiltered. All reach `pairs_for_dependency_roots`, which skips workspace overrides and anything `is_covered_elsewhere` accepts.
- Pairs are `Vec<(String, String)>`, hashed by `pkg_dep_hash` in `crates/luchta-cache/src/hashing.rs`. Only the hash is stored.
- Callers: `run/dispatch.rs::cache_pkg_dep_pairs`, `live_cache_state.rs::build_live_task_state` (`why`), `dep_closure_diff.rs::ClosureSide::closure` (`--since`), `watch/lockfile_watch.rs` (watch).
- Absent lockfile returns no pairs before manifests are read. Corrupt lockfile errors and disables caching for the task. Only `yarn.lock` (Yarn 1 and Berry) is supported.
- `^**/*` selects declarations *of* direct workspace deps; `^^**/*` transitive ones; `lib#**/*` for `lib`; `#**/*` for root manifest.
- `PackageGraph` edges and `workspace_dependency_bindings` omit optional/peer deps and self-links. Keep the error boundary in `crates/luchta-cli/AGENTS.md`.
- `collect_dep_pairs_for_package` stops silently when an override *below an external package* points at a workspace.
- Keep alias, `resolutions`, portal (#1200, #1265, #1314) and connector hash forwarding (#336) working.
- tsrs and Go TypeScript workers drop extended tsconfigs outside the package with stale comments claiming the package-dependency hash covers them.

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
- Snapshot resolution-relevant fields (`name`, `workspaces`, dependency maps, `packageManager`, ordered `resolutions`) plus lockfile facts (dialect, confirmed alias targets).
- Check manifests, root manifest and lockfile facts on every collection; mismatches return an error so the task runs without lookup or write.
- Revalidate the lockfile by reading bytes before each lookup; reuse parsed state if identical, otherwise reparse.
- After a task succeeds, gather pairs again and compare; mismatch or error skips local and shared writes while keeping the output hash in memory. Tasks with `dependencies: []` skip the second gathering.

#### Reuse

Memoize a package's digest within one run by path, exact manifest text and lockfile snapshot identity. Don't share across `--since` sides or watch iterations.

#### Extended tsconfigs

The engine normalizes worker-added positive paths/globs starting with `../` or containing `node_modules`/`.yarn`, mapping them to `pkg#path` or `#path` relative to workspace root. User-written `../` inputs keep failing with `PathEscape`. Escaping exclusions are dropped. Canonicalize up to the first glob char (or longest existing ancestor), dropping paths outside workspace root or still under `node_modules`/`.yarn`. npm-package configs are covered by `dependencies`, not inputs.

## Prerequisites

Run the root `AGENTS.md` validation pipeline plus `cargo xtask quality --base <base>`. PRs 7 and 9 edit `patches/luchta.patch` and need Go with `vendor/typescript` initialized and both patches applied. Add `.changeset/<slug>.md` (`minor` for PRs 4 & 10, `patch` for other behaviour changes; PRs 1 & 3 only if policy requires).

## Tasks

### PR 1: Canonical manifest and declaration lookup (no caller yet)

- [x] **T1** (`COMPLETED`): Canonical manifest bytes, resolution snapshot and declaration lookup.

### PR 2: Don't cache a result whose dependencies changed mid-run

- [x] **T2** (`COMPLETED`): Compare dependency pairs before writing a record (depends on T1).

### PR 3: Collect workspace identities (no caller yet)

- [x] **T3** (`closed`): Build the recursive collector and memo (depends on T1).

### PR 4: Make `dependencies` cover workspace packages

- [ ] **T4** (`PENDING`): Use workspace identities in every cache path (depends on T2, T3). Include 440-package warmed-run benchmark (median of 5).
- [ ] **T5** (`PENDING`): Document the filter and per-task recipes (depends on T4).

### PR 5: Rerun dependents in watch after a manifest edit

- [ ] **T6** (`PENDING`): Include member manifests in the watch baseline (depends on T4).

### PR 6: Keep declared inputs in the oxlint and ast-grep workers

- [ ] **T7** (`PENDING`): Merge declared inputs with worker inputs.

### PR 7: Track the package's own `package.json` in the TypeScript workers

- [ ] **T8** (`PENDING`): Report `package.json` as an input.

### PR 8: Let workers report repository files outside their package

- [ ] **T9** (`PENDING`): Normalize worker-added inputs outside the package.

### PR 9: Report extended tsconfig files from both TypeScript workers

- [ ] **T10** (`PENDING`): Report the whole `extends` chain (depends on T8, T9).

### PR 10: Let the config add `package.json` fields

- [ ] **T11** (`PENDING`): Add `dependencyPackageJsonFields` (depends on T4, T6).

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

- Issue: https://github.com/dobesv/luchta/issues/1401. Scope: luchta only for now.
- Extend `dependencies` to workspace packages, include upstream `devDependencies` by default, ignore upstream `version` and `scripts`, keep `^build` direct-only, fix worker inputs.
- One digest pair per workspace package; internal ranges omitted; workspace-bound peers followed, external peers recorded by range only.
- Selected roots record declared name -> target path; every declaration resolves independently with no precedence across maps; digest keeps map kind; portals contribute installed closure.
- Snapshot includes `packageManager`, ordered `resolutions` and lockfile-derived facts; lockfile revalidated by content bytes before each lookup; mid-run check compares start and end only.
- Built-in field list replaces exclusion list after plan review noted unknown `package.json` fields aren't uncommon (SmartestEdu/app `5a742dcc`: `stylelint` 100, `babel` 1, `msw` 1; 90-day edits: `bin` 35, `imports` 20, `exports` 10). `dependencyPackageJsonFields` is add-only, `!` reserved. Approved with "lgtm".

### Deliveries

- PR 1 (T1): https://github.com/dobesv/luchta/pull/1404, merged as `5cffb3f`.
- PR 2 (T2): https://github.com/dobesv/luchta/pull/1409, merged as `6e615d6`.
- PR 3 (T3): in progress on `feat/javascript-monorepo-caching-gaps-3` from `main` `626890e`.

### T1 API and known limits

All in `luchta-workspace`: `canonical_manifest_bytes`, `manifest_declarations` (`DependencyKind::{Regular, Dev, Optional, Peer}`), `PackageGraph::declared_workspace`, `check_manifest`, `check_root_manifest`, `check_lockfile`, `CurrentLockfile { text, parsed }`. Checks return `WorkspaceError::ChangedSinceGraph`; bad manifest text returns `WorkspaceError::Manifest`. `serde_json` explicitly requests `preserve_order`.

### T2 API and notes for T3, T4 and T6

Under `crates/luchta-cli/src`: `graph_check.rs` (`CheckedManifests`, `graph_is_stale`), `lockfile_state.rs` (`RevalidatedLockfile`), `run/dispatch/dependency_pairs.rs` (`cache_pkg_dep_pairs`, `storable_after_run`), `await_cmd/inspection.rs` (reload/10-failure bound), `run/pause.rs::DecisionPermits`, `RunReason::PkgDepsUnknown`, `watch/driver/startup.rs::refresh_stale_graph`.

### T3 API and notes for T4, T5 and T10

Interface (`crates/luchta-cli/src/workspace_identity.rs`):

```rust
WorkspaceIdentities::new(extra_fields: Vec<String>) -> Self   // Sync, share by ref or Arc
    .pairs(&self, &CheckedManifests<'_>, &BTreeSet<SelectedDependencyRoot>)
        -> miette::Result<BTreeSet<(String, String)>>
```

Pairs returned:
- `workspace-root:<declaring path>:<declared name>` -> target path
- `workspace:<path>` -> 64 hex digits of BLAKE3
- for a selected root bound through a portal, the ordinary external pairs of the portal's own lockfile entry and everything below it (nothing when missing).

Paths are root-relative with `/` (`.` for root).

- **T4**: remove the two `#[cfg_attr(not(test), expect(dead_code, ...))]` on `new` and `pairs` (clippy fails if they stay). Create `SelectedDependencyRoot`s from manifests read through the same `CheckedManifests`. Pass every filter-matching peer to `pairs()`, never to `pairs_for_dependency_roots`. Merge returned pairs into the existing set. Graphs built with `PackageGraph::build` have no root; tests needing pairs must use `build_for_workspace`. In fixtures without a lockfile, set `packageManager` (otherwise Yarn 1 rules drop `workspace:` values).
- **T5 / multi-graph**: one `WorkspaceIdentities` per `PackageGraph`, never in state that outlives it (e.g. `LockfileWatchState`). Memo compares manifest text and lockfile (`Arc::ptr_eq`, missing lockfile has its own state). Each `--since` side, watch rebuild and reload needs a new one.
- **T10**: pass `dependencyPackageJsonFields` to `new` (keep the list in one place).
- **New on `PackageGraph`**: `workspace_root()`, `path_in_workspace(path)`, `locator_bound_range(package, range)` (Berry's lockfile key for relative `file:`, `portal:`, `link:` and `patch:` ranges; `patch:` with absolute, `~/` or built-in patch file returns `None`).
- **Known limits**: unresolved/peer records hold declared name and range only (open question below); root `resolutions` `patch:...#./file` values miss in `YarnBerryLockfile::bound_prefix`; replaced portal with missing entry still falls back to declared range in `cache_ctx`; walk below external/portal looks relative paths up unbound; `file:`/`link:` named like a workspace bind to it; registry entry for same name/range makes a peer external; discovery rejects unnamed members so only root can be unnamed.

### Optional review carryover

From PR 1/2 reviews:
- T4: share body of `gather_pkg_dep_pairs_from_source` and `gather_pkg_dep_pairs_filtered`; `await` on empty graph with cached root task never reloads (`graph_check.rs`).
- T4/T6 (if touching files): test cached tasks using lookup permit pool and ten consecutive reloads ending `await`; clarify README/AGENTS wording on broken member `package.json` at first `await` check and "package dependencies couldn't be resolved".
- T6: change arriving during a watch cycle cancels it without registering interrupted tasks (same on main).
- T3: canonical bytes, declarations and check each parse manifest text; share parse if T4 timing shows it matters.

From PR 3 follow-up review (**T4 must do these before wiring in the pairs**):
- `workspace_identity/binding.rs` `lookup_ranges`: drop raw `replacement.clone()` retry for replaced `External`; with a stale lockfile it can match a sibling's entry. Keep `declared()`. Test root missing + sibling present.
- `overrides.rs` `has_relative_patch_file`: empty selector (`patch:x@npm%3A1#`) must not be bound. Add percent-encoded selector case.
- `tests/portals.rs`: test replaced portal when only a sibling's matching key exists.
- Check whether bare `./v` and `./v.tgz` need a `file:` prefix before lookup.
- Note that `patch:` is bound if any patch file is relative, root `resolutions` patch values are bound too, and existing `cache_ctx` portal replacement lookup can take a sibling's entry.
- `crates/luchta-cli/AGENTS.md` lines 71-73: `Binding` stores only `replacement`.

Open decisions with the user (raised at PR 3 delivery):
1. Add the `resolutions` replacement to every overridden record, including peers, before digests reach keys (PR 4).
2. Existing keys miss a selected dependency overridden by a relative root `patch:`; fixing it changes keys for those tasks.

### Verification log

- Baseline at `4a8fc89d`: 2379 passed, 3 skipped, 0 failed.
- PR 1 (T1): merged as `5cffb3f` (`afb1d5b5`: 2411 passed, 3 skipped).
- PR 2 (T2): merged as `6e615d6` (`a1499120`: 2448 passed, 3 skipped).
- PR 3 (T3): approved at `1eb10e46`. fmt, clippy, nextest (2522 passed, 3 skipped), `cargo xtask quality --base 626890e` pass.
