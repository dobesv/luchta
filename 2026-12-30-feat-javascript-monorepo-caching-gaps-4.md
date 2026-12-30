# Close JavaScript monorepo caching gaps

## Summary

Make the `dependencies` filter cover workspace packages, and stop bundled workers losing or omitting inputs.

Luchta can restore a stale result when a workspace dependency's `package.json` or external packages change, because the package-dependency hash skips workspace packages. This plan makes the existing `dependencies` task filter cover workspace packages, recursively and by default. A task that doesn't care, such as a Babel transpile, opts out by narrowing the filter. The plan also fixes bundled workers that discard declared inputs or fail to report files they read, and documents how to configure common task types.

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
2. Sorted declaration records across all four dependency maps, preserving which map each declaration came from. Workspace targets record declared name and target path (no range; portals add the installed portal's sorted closure pairs). Externals record lockfile closure pairs, or declared name/range marked unresolved when missing from the lockfile. External peers record declared name and range. Root `resolutions` replacements are recorded as written on overridden records (approved PR 4 change).

#### Resolution

Applied in order to selected roots and nested declarations:
1. `resolutions` override to a workspace.
2. Portal to a workspace member (override or direct): target workspace plus installed portal's lockfile closure.
3. Any other replacement: external behaviour (PR 4 also resolves selected dependencies replaced by a relative root `patch:` in `yarn.lock`).
4. No override and `installed_from_registry`: external only.
5. Otherwise, workspace binding via `WorkspaceTargets::classify`.

Workspace-bound optional and peer dependencies are resolved on demand and never become graph edges.

#### Freshness & Reuse

- Each collection reads manifests via its `ManifestSource`, checking the root manifest, lockfile facts (dialect, alias targets, root `resolutions` replacements), and used manifests against the graph snapshot. Mismatches return an error so the task runs uncached without lookup or write.
- Lockfile state is revalidated against file bytes before each lookup and re-gathered after task success; mismatches or errors skip cache writes while keeping output hashes in memory for downstream tasks.
- `dependencies: []` skips the second gathering.
- Within a single graph/run, digests are memoized by package path, exact manifest text, and lockfile `Arc` identity (`Arc::ptr_eq`), never shared across `--since` sides or watch rebuilds. External lockfile closures are also memoized per lockfile `Arc` in `workspace_identity/closures.rs`.

#### Extended tsconfigs (PRs 8–9)

Workers report paths relative to their directory; the engine normalizes positive worker-added paths beginning with `../` or passing through `node_modules` or `.yarn` to `pkg#path` or `#path` relative to the workspace root, dropping paths that still escape or stay under `node_modules`/`.yarn`. User-written `../` inputs still fail with `PathEscape`.

#### Alternatives rejected

- Separate `manifests` filter: duplicates synchronization and misses upstream external versions.
- JSON-field inputs like `package.json#exports`: leaves defaults unsafe.
- Implicit `^^package.json` input: misses lockfile-only bumps and reruns on `version`/`scripts`.
- Ignoring upstream `devDependencies`: unsafe for `@types/*` dev dependencies.

## Tasks

- [x] T1 (PR 1): Canonical manifest bytes, resolution snapshot and declaration lookup — merged as `5cffb3f` (PR #1404).
- [x] T2 (PR 2): Compare dependency pairs before writing a record — merged as `6e615d6` (PR #1409).
- [x] T3 (PR 3): Build the recursive collector and memo — merged as `a3c2612` (PR #1419).
- [x] T4 (PR 4): Use workspace identities in every cache path (`cache_ctx.rs`, `run/dispatch.rs`, `live_cache_state.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`, `workspace_identity/closures.rs`, `cache_workspace_dependencies_e2e.rs`).
- [x] T5 (PR 4): Document the filter and per-task recipes (`README.md`, `crates/luchta-types/src/lib.rs`, `examples/luchta-config.mts`, `.changeset/workspace-dependencies-in-cache-keys.md`).
- [ ] T6 (PR 5): Include member manifests in the watch baseline.
- [ ] T7 (PR 6): Merge declared inputs with worker inputs (oxlint, ast-grep).
- [ ] T8 (PR 7): Report `package.json` as an input in both TypeScript workers.
- [ ] T9 (PR 8): Normalize worker-added inputs outside the package.
- [ ] T10 (PR 9): Report the whole `extends` chain from both TypeScript workers.
- [ ] T11 (PR 10): Add `dependencyPackageJsonFields`.

## Decisions and learnings

### User decisions

- Extend `dependencies` to workspace packages, include upstream `devDependencies` by default, ignore upstream `version` and `scripts`.
- Ignore unknown `package.json` fields; `dependencyPackageJsonFields` (PR 10) is add-only for the whole workspace (`!` reserved).
- Keep `^build` direct-only; `^^build` covers transitive outputs.
- PR 4 approved adjustments:
  1. Digest records include root `resolutions` replacement as written on every overridden record, separate from the locator-bound lookup string.
  2. External pairs resolve selected dependencies overridden by a relative root `patch:` (for example `patch:x@npm%3A1.0.0#./x.patch`). Tasks selecting such a dependency miss once; other external-only and `[]` filters keep prior hashes.

### PR 4 implementation & verification

- `cache_ctx::gather_pkg_dep_pairs`, `_from_source`, and `_filtered` take `IdentifiedGraph { package_graph, identities }` and merge `WorkspaceIdentities::pairs` with external pairs, including when `yarn.lock` is absent.
- `workspace_identity/closures.rs` memoizes full non-recursive BFS external closures per lockfile `Arc`, shared between workspace digests and tasks' own external pairs.
- A remembered digest skips `check_manifest` only on exact `(package, manifest_text, lockfile Arc)` hit; manifests are still read from disk on every collection.
- `locator_bound_range` also binds plain paths (`./`, `../`, `/`) as `file:` matching Yarn 4.18.1.
- Timing (440 packages in 8 layers, 1,500 lockfile entries, medians of warmed runs):
  - Large external closures: 868 ms before, 802 ms after (was 1,387 ms before adding `Closures`).
  - Small closures (25 runs): 720 ms before, 750 ms after.
- Verification: `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings` clean; `cargo nextest run --workspace --no-fail-fast` 2571 passed / 3 skipped; `cargo xtask quality` 0 added. All 8 README recipes tested in a scratch workspace (16/16 ran then 16/16 cached, 0 warnings); `knope release --dry-run` exited 0.

### Known untracked path dependencies (documented in README)

Confirmed with real Yarn 4.18.1 and Yarn 1.22.22; deferred as key-changing follow-ups:
1. Berry: relative root `patch:` below an external package (`~/` and absolute patches are tracked).
2. Berry: plain-path root `resolutions` values (`./`, `../`, `/`), both selected and below an external package (`file:` is tracked; Yarn 1 tracks both).
3. A package's own `file:` (Berry and Yarn 1), plain path (Berry), relative `patch:` (Berry), and packages installed below its own `portal:` (Berry).
4. Yarn 1: `file:` dependency of an upstream workspace (Yarn 1 records `file:./v.tgz` of `packages/lib` as `file:./packages/lib/v.tgz`, while digest lookup uses the declared range).

### Follow-ups carried to later PRs

- PR 5 (T6, watch): time a synchronous watch snapshot on a large workspace; move to `spawn_blocking` if it delays Ctrl-C.
- PR 10 (T11): wire `dependencyPackageJsonFields` into the five `WorkspaceIdentities::new(Vec::new())` call sites (`run.rs`, `why.rs`, `await_cmd.rs`, `dep_closure_diff.rs`, `watch/lockfile_watch.rs`). Consider one owned type replacing the `IdentifiedGraph` convention.
- Optional improvements: cache base-tree manifest text in `--since`; report why `--since` selects a package on closure error; review non-object `peerDependencies` handling; include `#` selector in `examples/luchta-config.mts` comment.
