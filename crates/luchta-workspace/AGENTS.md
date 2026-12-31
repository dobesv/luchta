# luchta-workspace

Scoped invariants for workspace discovery and `PackageGraph` construction (`#1199`, `#1204`).
See root `AGENTS.md` for workspace-wide validation, `walkdir` error rules, and rustqual gates.

## PackageGraph entry points and manifest scope

- Production callers (`crates/luchta-cli/src/run.rs::prepare_workspace` and
  `crates/luchta-cli/src/watch/session.rs::build_reused_worker_run_context`) must
  use `PackageGraph::build_for_workspace(packages, workspace_root)` (or
  `build_with`). `PackageGraph::build` omits `workspace_root`, so root-relative
  `workspace:<path>` specifiers and root `resolutions` (including the `yarn.lock`
  walk) are skipped.
- Discovery and graph construction read `package.json` and `yarn.lock` through
  `ManifestSource` (`src/manifest_source.rs`). `YarnWorkspace::discover` and
  `PackageGraph::build_with` / `build_for_workspace` are thin wrappers passing
  `&FileSystemManifests`, while `YarnWorkspace::discover_from` and
  `PackageGraph::build_with_source` take `&dyn ManifestSource` (used by `--since`
  to read the base commit's git tree). Any new manifest or lockfile read in
  discovery, `package_graph.rs`, `resolutions`, `manifest_dependencies.rs`, or
  `lockfile_redirects.rs` must go through `source` rather than `std::fs`;
  direct filesystem reads silently leak HEAD's working tree into `--since` base
  comparisons.
- `WorkspaceTargets::new` normalizes workspace paths lexically via
  `normalize_path` (`src/dependency_spec.rs`, re-exported at crate root).
  Non-filesystem `ManifestSource` implementations must normalize path keys and
  lookups the same way so non-canonical `workspace_root` paths (for example
  `packages/../.`) still resolve root manifests and `resolutions`.
- `YarnWorkspace::discover_from(source, manifest_dirs, opaque_dirs)` fails
  discovery when any entry in `opaque_dirs` (such as base-tree git submodules)
  matches a workspace glob or when a non-negated glob could match strictly below
  it (`glob_could_match_below` in `src/discovery.rs`). Component-wise prefix
  matching treats `**`, brace groups containing `/`, any glob with an unescaped
  `[` (character class), and uncompilable glob components as potential matches,
  and skips `node_modules`. The `is_workspace_dir` pre-check decides whether
  the opaque directory itself matches the full workspace matcher and is
  required; `negations_exclude_subtree` only excludes paths strictly below it.
  A `!prefix/**` whose prefix matches the directory or an ancestor, or `!**`,
  excludes those paths. Partial exclusions still fail closed.
- Edges come only from `dependencies` and `devDependencies`
  (`PackageJsonDependencies` in `src/manifest_dependencies.rs`), not
  `peerDependencies` or `optionalDependencies`. A name also listed in
  `optionalDependencies` is dropped even from `dependencies`/`devDependencies`:
  Yarn marks it optional (`dependenciesMeta.<name>.optional`). A key in both
  `dependencies` and `devDependencies` takes the `devDependencies` range, as
  Berry's `WorkspaceResolver` does (`effective_dependencies`, shared with
  `cache_ctx.rs`). The lockfile walk also starts only from the remaining
  declared names, and only where the workspace's lockfile entry still records
  the manifest range (`ranges_match`, so `^1` equals `npm:^1`); a stale
  entry after a manifest edit adds nothing.
- A package never gets an edge to itself, whether through a redirect or a
  direct alias (`"self": "workspace:packages/app"` in `packages/app`).
- An `npm:` declaration that the root `yarn.lock` records as installed from
  outside the project adds no edge, even when its target names a workspace
  (`hf: npm:has-flag@^4` next to a local `has-flag@1.0.0`). The check is
  `Lockfile::resolves_outside_workspaces`. Yarn 1 records no locators, but it
  never writes workspaces to `yarn.lock` and always fetches `npm:` aliases
  (checked with 1.22.22), so `Yarn1Lockfile` answers yes whenever the entry
  exists. Without a lockfile entry the name match stands. `build_with` loads
  `yarn.lock` when a manifest uses `npm:` or root `resolutions` target a
  workspace.
- The graph asks the lockfile only about `npm:` declarations. A plain range
  that names a workspace (`has-flag: ^4` next to a local `has-flag@1.0.0`)
  keeps its edge even when Yarn installs the registry package. That
  over-orders but never misses a rebuild. Don't widen the check to plain
  ranges by lockfile-entry presence: a Yarn 1 lockfile has no locators, and
  a stale entry for a range that now links the workspace would drop a real
  edge. A fix needs locators (Berry) or a workspace-version check. Cache
  keying in `cache_ctx.rs` does ask for every non-local specifier, since
  there an extra hashed entry is harmless and a missing one is a stale cache.

## Single declarations and staleness checks

- `src/manifest_identity.rs` turns manifest text into what a dependent's cache
  key needs. `canonical_manifest_bytes` encodes the built-in fields plus
  caller-supplied ones and fails only when the manifest isn't an object or one
  of those fields can't be read. It doesn't look at the dependency maps unless
  asked to. `manifest_declarations` reads all four maps, with no precedence
  between them, and fails when any isn't an object of strings, including
  `optionalDependencies` and `peerDependencies` values that graph construction
  accepts.
- `PackageGraph::declared_workspace` applies only the declaration's own rules
  (`WorkspaceTargets::dependency_target`). Callers check root `resolutions`
  and the lockfile first. `file:` and `link:` bind by declared name, whatever
  the path. It also finds a root without a `name`, which has no graph node;
  `WorkspaceTargets::with_unnamed_root` adds that after edges are built,
  because an edge to it would fail construction.
- The graph keeps what each manifest said when it was built
  (`src/package_graph/snapshot.rs`). `check_manifest`, `check_root_manifest`
  and `check_lockfile` return `WorkspaceError::ChangedSinceGraph` when what they
  cover differs from what the graph was built from. All three are needed: the
  first per package, the others once. `CheckedManifests` in
  `crates/luchta-cli/src/graph_check.rs` runs them for the CLI. Construction
  must take the snapshot from the same read it parses, so read manifests
  through `ManifestReads`.
- Discovery reads the manifests before graph construction does. Its
  `PackageNode`s carry the root `name` and `workspaces` it read
  (`PackageNode::discovered_from`; node equality ignores it). If either had
  changed when construction read the root again, or a package's `name` had,
  that manifest is recorded as `RecordedManifest::Inconsistent`, which no later
  content matches. Those are the only fields compared, because discovery goes
  by no others that affect resolution. The comparison itself never fails a
  build. Nodes made with `PackageNode::new` skip it, and a workspace where
  discovery found no packages has no node to carry the record. A new package
  directory that the globs already match isn't noticed.
- `check_lockfile` covers what applies to every package: the Yarn dialect and
  the `npm:` replacements in root `resolutions`
  (`src/resolutions/lockfile_facts.rs`). It finds the dialect the way
  construction did. A Yarn version in root `packageManager` wins. Otherwise
  it's the parsed format when a lockfile was supplied, else the first 4 KiB of
  text: the two can disagree, and an unchanged lockfile must never count as
  changed.
- `check_manifest` also covers the `npm:` aliases that package declares, so a
  flip between registry and workspace elsewhere doesn't matter to it. It
  checks the ones construction asked the lockfile about: effective
  `dependencies` and `devDependencies` entries that name a workspace,
  self-links included. That holds for a graph built without a root too, if the
  caller supplied a lockfile; with neither, nothing was asked, so no lockfile
  can contradict it. It skips aliases to external packages, ones a root
  `resolutions` entry replaces, optional and peer ones, and anything a root
  without a `name` declares.
- In these checks `None` for the lockfile means there is none. A lockfile that
  can't be read or parsed must be a failure before it gets here.
- Known limit: no check notices a lockfile change that moves edges from the
  lockfile redirect walk. Workspaces reached only through an override below an
  external package aren't part of a dependent's identity.
- `PackageGraph::path_in_workspace` is the form of a package path that may go
  into a cache key: relative to the root, with `/` separators. It's `None`
  outside the root and for a graph built without one; don't fall back to the
  absolute path, which differs between checkouts.
- `PackageGraph::locator_bound_range` spells a declared path range the way
  Berry's lockfile keys it, plain `./dir` and `/dir` paths (keyed as `file:`)
  included. The rules and the expected values in its tests come from
  Yarn 4.18.1 and lockfiles it wrote.

## Alias and `resolutions` precedence

- **Root `resolutions` first (`src/resolutions.rs`):** The root manifest
  fields it reads (`name`, `resolutions`, `packageManager`), `Dialect` and
  `OrderedEntries` live in `src/resolutions/root_manifest.rs`. Entries are
  parsed in manifest declaration order (`OrderedEntries`, never a hash map);
  a repeated key keeps its first position and last value, like
  `JSON.parse`. The first matching
  entry replaces the declared dependency outright: `Override::Workspace` adds
  the edge, `Override::External` (an outside replacement) adds none and
  shadows later, broader workspace rules. A redirect back to the declaring
  package drops the edge without falling back to the declared dependency.
- **`**/name` depends on the Yarn version (`Dialect`):** Yarn 1 applies it;
  Yarn Berry ignores it (YN0057), so the parser drops it and a later plain
  entry wins. Yarn 1 also reads `name@range` and `parent@ref/name` as
  literal package names that never match, so the parser drops any pattern
  with a range or parent reference there. Yarn 1 matches `parent/name`
  against the whole request path, which for a workspace dependency starts
  with a virtual `workspace-aggregator-<uuid>`, so only `**/parent/name`
  applies there and the parser drops the form without `**/`. That parent
  segment is a minimatch glob (`ParentGlob`: `*`/`?` stop at `/`, braces
  expand) matched against the trailing segments of the parent's name, so
  `**/@scope/a*/x` matches under `@scope/app`. The dialect comes from root
  `packageManager`, else `Lockfile::format()` of a lockfile passed to
  `PackageGraph::build_with`, else a `__metadata` block in the first 4 KiB
  of `<root>/yarn.lock` (read as bytes), else Yarn 1 (see `Dialect::detect`
  for why not a union).
- **Classic drops values Yarn 1 rejects (`src/yarn_classic.rs`):** Yarn 1
  keeps an entry only when its value is a semver range or a specifier one of
  its exotic resolvers handles (git, GitHub shorthand, tarball URLs,
  `file:`/`link:`, `npm:`). Others, such as `latest`, `workspace:` and
  `portal:`, are dropped as if absent. Berry keeps them. Port changes from
  `ResolutionMap.parsePatternInfo` and keep the tests in step with Yarn
  1.22.22 behavior.
- **`npm:` replacements in root `resolutions`** keep their workspace target
  only if the lockfile doesn't record them as installed from outside
  (`Redirects::confirm_alias_targets`). `portal:` replacements resolve against
  the root locator (unless pre-bound via `::locator=...`) and add an edge as
  `Override::WorkspacePortal` when the path names a registered workspace. Any
  other non-`workspace:`
  replacement, including a plain version such as `1.0.0`, is
  `Override::External` (`WorkspaceTargets::replacement_target`): no edge,
  even when Yarn would link a local workspace of that name and version.
- **Parent-scoped selectors:** `parent[@reference]/name[@range]` matches the
  parent's resolved locator, as Yarn does. A workspace parent is
  `<name>@workspace:<path>` (`Redirects::target_for_workspace`); in the
  lockfile walk the parent is the installed package (`ext@npm:1.0.0`), not
  the alias that reached it. A parent reference must equal the resolved one
  exactly, so `middle@^1.0.0/x` never matches. Yarn 1 lockfiles have no
  locators, so a Yarn 1 parent is `name@version`.
- `src/package_graph/overrides.rs` exposes the same decision to other crates
  as `ResolutionOverride::{Workspace, WorkspacePortal, Replacement}`:
  `PackageGraph::resolution_override` takes a graph package name,
  `PackageGraph::resolution_override_at` a directory, which also matches the
  workspace root (path-normalized) when it has no `name` and so no node.
  Parent-scoped entries name that root by its ident: the manifest `name`, or
  Berry's `root-workspace-0b6124` without one (`Redirects::root_ident`).
  `PackageGraph::dependency_override` answers the same question for a
  dependency of an installed (non-workspace) package, given the parent's
  locator; the CLI's cache walk calls it for every edge below the
  dependency it hashes.
- **Explicit aliases beat keys (`src/dependency_spec.rs`):**
  `npm:<name>[@range]`, `workspace:<path>`, `portal:<path>`, and
  `workspace:<name>@<range>`
  decide the target on their own, even if the dependency key names another
  workspace (`"@example/a": "npm:lodash@4"` adds no edge). Non-alias specifiers
  (`^1.0.0`, `workspace:*`, `npm:^1.0.0`, `npm:<dist-tag>` unless the bare word
  names a workspace, `file:`) fall back to the key.
- **Portal paths:** `portal:<source>#<selector>::<bindings>` splits the raw range
  at the first `::`, then the first `#` before those bindings. Source and bindings
  are optional. Only then are the selector's percent escapes decoded once, so
  `%23` and `%3A%3A` stay literal path characters. Unbound paths resolve relative
  to the declaring package (the root for root `resolutions`, including scoped
  selectors). Explicit `locator` bindings instead anchor relative paths to that
  workspace locator; unknown/external anchors add no workspace edge. Native
  absolute paths (`Path::is_absolute`) don't need a local anchor; Yarn's
  portable Windows `/C:/...` form is not normalized. Member declarations never
  try a root-relative
  fallback. An empty selector names the anchor directory, as in Yarn. Ordinary
  directories add no workspace edge, even if their dependency key names a
  workspace. Keep the original replacement unchanged for lockfile lookup.
- **`workspace:` lookup vs range heuristic:** `WorkspaceTargets::classify`
  matches known workspace names and paths before checking `looks_like_range`, so
  workspaces named or located like versions (`7zip-bin`, `1/fork`, `v1/fork`)
  resolve. `is_v_version_range` treats `v<digits>` as a range only for bare
  version cores, whitespace/comparator tails, or `-/+` after `major.minor.patch`
  — keeping names like `v8-compile-cache` and `v8+fork` out of range parsing.

## Lockfile redirect walk

- When root `resolutions` target at least one workspace,
  `lockfile_redirect_edges` (`src/lockfile_redirects.rs`) walks
  `<root>/yarn.lock` from each workspace through external packages until
  hitting a redirected dependency or another workspace. An outside replacement
  is followed through the replacement's own entry; a branch whose entry is
  missing ends quietly.
- Stopping at workspace boundaries relies on `Lockfile::workspace_path`
  (`crates/luchta-lockfiles/src/lib.rs`). Only `YarnBerryLockfile` implements it;
  `Yarn1Lockfile` keeps the default `Ok(None)` (and lacks workspace entries in
  `yarn.lock`), so Yarn 1 has no third-party `resolutions` walk. A portal to a
  registered workspace adds that workspace target but continues through the
  installed portal locator. Its alias ident can match parent-scoped child
  resolutions that don't apply to the target's workspace locator. Any new
  lockfile backend that records workspaces must implement `workspace_path`.

## Cross-crate CLI coupling

- `crates/luchta-cli/src/cache_ctx.rs` hashes the dependencies a task selects.
  Workspaces go through `workspace_identity.rs` (see
  `crates/luchta-cli/AGENTS.md`); the rest of this item is about external ones.
  It asks `PackageGraph::resolution_override_at` (with the directory of the
  workspace that declared the dependency, which differs from the task's
  package for `^`/`^^` patterns, or the root directory for `#` patterns even
  when the root has no `name` and so no graph node; root tasks get the graph
  too) whether root `resolutions` apply: a `workspace:` or `link:`
  replacement is skipped, and other replacements (`file:` tarballs and all
  `portal:` targets included) are looked up in the lockfile by the replacement
  first, then the declared range (`Lockfile::resolve_replaced`). A relative
  `patch:` replacement is looked up under the root's locator. Portals to
  registered workspaces report `WorkspacePortal`: scheduling uses the target,
  but hashing still walks the installed portal's children. Its alias locator
  can have different parent-scoped child resolutions from the workspace's own
  locator, so workspace outputs cannot replace that hash input. This also
  applies to optional root portal replacements: they hash without adding
  optional scheduling edges. Berry keys the installed entry by the replacement, and Yarn 1.22.22 installs the replacement's entry even beside
  a separate declared-range entry; the fallback covers a
  lockfile written before the resolution. The transitive closure below a
  hashed dependency (`Lockfile::transitive_dependencies_with`) asks
  `PackageGraph::dependency_override` about every edge (`walk` in
  `luchta-cli/src/workspace_identity/closures.rs`): a real workspace target is
  skipped and replacements (including workspace portals) are looked up before
  the declared range, so `"ext/leaf"` or Classic `**/ext/leaf` entries reach the
  hash. The walk differs from direct dependencies in two ways. It doesn't skip
  `link:` replacements, which can cause extra rebuilds, and it doesn't bind a
  relative `patch:` to the root, so under Berry such a patch never reaches the
  hash. Neither binds plain-path replacements (`./`, `../`, `/`). Berry binds
  `file:` keys to the declaring locator (`…::locator=…`);
  `YarnBerryLockfile::resolve_package` finds them by prefix, preferring the
  root's locator and otherwise taking only a unique match. Without an
  override, `should_skip_dependency_spec` uses `explicit_npm_alias_target` and
  `npm_alias_target` to skip aliased local workspaces, unless
  `resolves_outside_workspaces` shows the alias came from the registry. It
  reads `optionalDependencies` too, and checks `resolves_outside_workspaces`
  for every specifier that isn't `workspace:`, `link:`, `portal:` or `file:`,
  plain ranges included. The graph checks only `npm:` declarations (see
  above); keep the rest of the classification in step with
  `manifest_dependencies.rs`. `gather_pkg_dep_pairs` wraps
  `gather_pkg_dep_pairs_from_source` (`&dyn ManifestSource`), which `--since`
  uses for both base and HEAD dependency closures.
- `--since` builds the base commit's `PackageGraph` and `TreeManifests` via
  `crates/luchta-cli/src/base_workspace.rs` and diffs `ClosureSide`s in
  `dep_closure_diff.rs`. Each side's closure reads
  `PackageGraph::dependencies_of` and `PackageGraph::workspace_dependency_bindings`
  (declared dependency name to workspace, manifest-declared only: the edges
  `lockfile_redirect_edges` adds below third-party packages have no declared
  name and are excluded; `BTreeMap`-ordered by key). See
  `crates/luchta-cli/AGENTS.md` for base-tree read, submodule/symlink
  fail-closed, and one-sided package rules.
- `crates/luchta-cli/src/watch/watcher.rs::IgnoreFilter::is_package_graph_input`
  marks in-place edits to root `package.json`, root `yarn.lock` and each
  current or former member's `package.json` as `structural`, so
  `watch/driver.rs` rebuilds `PackageGraph` before `lockfile_state.advance`
  and dependent expansion run. The driver also reruns packages whose direct
  workspace edges differ from the graph before the rebuild. That pre-rebuild
  graph (`graph_baseline`) survives recovery retries, which rebuild again. When
  `begin_cycle_if_caught_up` requeues a batch, the packages it had already
  selected (`requeued_affected`) are carried into the retry, because the rewire
  and dependency diffs that picked them are used up. The watcher learns the
  member directories from the session's `PackageNode`s at `spawn_watcher` and
  again in `reconcile_watch_roots` after each rebuild, canonicalized like the
  workspace root so they match backend event paths. It keeps former members: a
  manifest that is only briefly missing drops its package from a rebuild, and
  has to bring it back when it's written again. Other nested
  `package.json` files (fixtures, `node_modules`, directories outside the
  workspace globs) stay non-structural. Root and member manifest edits also
  rerun the comparison of dependency pairs (`LockfileWatchState::recheck_for`),
  since `resolutions` can swap the lockfile entry a range resolves to, and
  `exports` changes a consumer's cache key, without touching edges.
