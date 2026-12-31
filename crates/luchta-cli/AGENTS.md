# luchta-cli

Scoped invariants for dependency freshness in cache lookups and writes, and for
`--since` base-ref dependency-closure comparison (`#1204`). See root
`AGENTS.md` for workspace-wide validation and
`crates/luchta-workspace/AGENTS.md` for `ManifestSource`, `PackageGraph`, and
`cache_ctx.rs` resolution rules.

## Dependencies in cache lookups and writes (`graph_check.rs`, `lockfile_state.rs`, `run/dispatch/dependency_pairs.rs`)

- Tasks can edit `package.json` and `yarn.lock` while a run is in progress, but
  the package graph is built once. Read manifests for a dependency collection
  only through `CheckedManifests`: it fails when the root manifest, the
  lockfile or a manifest it returns no longer fits the graph. An empty graph
  fails too, because it has nothing to check against.
- A failed collection never fails the task. It runs with no lookup and leaves no
  record that can be reused. Cached tasks print
  `skipping cache lookup and write for task`, or `skipping cache write` with
  `--no-cache`; uncached tasks and connectors print nothing. An input pattern
  that leaves the repository still fails the task, as with known dependencies.
  `CacheWriteContext::pkg_dep_hash` is then `UNKNOWN_DEPENDENCIES`, which no
  real key contains.
- Failed runs and tasks with caching off always get a run record, even when the
  collection failed: `luchta logs`, `luchta await` and watch mode need it. It
  can't become a hit. The local lookup and the shared store both reject failed
  records, and the key covers whether caching is on.
- `RevalidatedLockfile::current` rereads `yarn.lock` every time and reparses it
  only when the bytes differ, including bytes that didn't parse. Don't replace
  the read with a size or mtime check: a version bump can leave both unchanged.
  Take one state per collection and use it throughout.
- Dependencies are collected once before a task runs, and the local lookup, the
  shared lookup and the write all use that result. After a successful run,
  `storable_after_run` collects them again and returns no write context when
  they differ or can't be collected. It has to run before
  `build_successful_run_record` and `write_run_record`, which publishes. It
  still registers the task's inputs with watch mode, so a source edit reruns
  it, and the output hash is still recorded for dependents.
- The second collection is skipped for `dependencies: []`, whose key has no
  dependencies in it, and for tasks with caching off.
- Collections read files, so they run on the decision pool or through
  `spawn_blocking`, never on the dispatch loop. Tasks without a cache lookup
  have their own `DecisionPermits`, so a slow remote cache can't hold them up.
- Watch mode builds its graph before the watcher starts.
  `watch/driver/startup.rs` rebuilds it if a manifest or the lockfile changed
  in between, retrying with a delay until the workspace loads and the watched
  directories match it. A lockfile that doesn't parse never triggers this: a
  rebuild can't fix it.
- `luchta await` reloads the workspace when the graph goes stale while it waits.
  An error on the first poll ends it at once. After that, `MAX_FAILED_POLLS`
  polls in a row that fail or reload end it.

## What a workspace dependency adds to a cache key (`workspace_identity.rs`)

`WorkspaceIdentities::pairs` gives the pairs for the workspaces that a task's
selected dependencies bind to, and everything those depend on. Its module doc
has the format. `cache_ctx::pairs_for_dependency_roots` merges its pairs with
the external ones, so run, shared cache, `luchta why`, `luchta await`, watch and
`--since` all get them, with or without a lockfile.

- Use one `WorkspaceIdentities` per `PackageGraph`. Remembered digests are
  checked against the manifest text and the lockfile, but not against the
  graph, so the two sides of `--since`, a watch iteration that rebuilt the
  graph, and a reload each need a new one. They live beside the graph in
  `DecisionContext` (run and watch), `WhyContext`, `AwaitContext`,
  `packages_with_changed_dep_closures` (one per side) and the watch lockfile
  snapshot.
- Peers matching the filter go to `pairs` only. They aren't roots of external
  pairs: a peer that a workspace doesn't provide adds nothing to the consumer.
- A digest names the workspaces its package depends on by path and never
  includes their digests. Folding those in would make it depend on where a
  cycle was entered, and remembered digests would then depend on task order.
- Read a package's manifest from disk before asking for its remembered digest.
  The read is what notices an edited dependency map. A remembered digest means
  the same text already passed `CheckedManifests::check`, so only a new text is
  checked.
- `Closures` remembers what the lockfile installs below each external package,
  for digests and for the pairs of tasks' own external dependencies. Without it
  a no-change run of 440 packages with large external closures took about 50%
  longer.
- In a Berry lockfile, look relative `file:`, `portal:`, `link:` and `patch:`
  ranges up only as `PackageGraph::locator_bound_range` spells them. Looked up
  as written, a missing entry is replaced by the root's or another package's.
- Digest records of dependencies that root `resolutions` replaces include the
  replacement as the user wrote it, resolved or not. The locator-bound spelling
  is for lookups only.
- Today's external pairs bind only `patch:` replacements
  (`cache_ctx::recorded_replacement`). Binding `file:` or `portal:` ones there
  too would change existing keys.
- A workspace that `resolutions` put below an *external* package is left out;
  `Closures::installed_pairs` says why.

## `--since` base dependency closure (`base_workspace.rs`, `dep_closure_diff.rs`, `since.rs`)

- `packages_changed_by_paths_and_lockfile` (`src/since.rs`) compares two
  independent `ClosureSide`s (`lockfile`, `package_graph`, `manifests`) via
  `packages_with_changed_dep_closures` (`src/dep_closure_diff.rs`) and
  `cache_ctx::gather_pkg_dep_pairs_from_source`. Never compare base and HEAD
  `yarn.lock` bytes for a fast path: identical malformed lockfiles must still
  select all candidates, and identical lockfiles can resolve differently when
  `package.json` workspaces, `npm:` aliases, or root `resolutions` changed.
- `BaseWorkspace::load` (`src/base_workspace.rs`) builds the base
  `PackageGraph` and `TreeManifests` from the base commit's `gix::Tree` unless
  the base lockfile is `LockfileState::Failed`, which already selects all
  candidates. An `Absent` base lockfile still needs the graph because direct
  workspace edges are compared, so its manifests must read too. There is no
  special case for a base with no workspace yet (no root `package.json`, or no
  `workspaces` field): `read_base_graph` fails like any other unreadable base
  and every candidate is selected. `since.rs` unit fixtures therefore need a
  root manifest with `workspaces`, or the fallback masks what they test.
- `TreeManifests` collects only `package.json` blobs (`TreeManifest::Blob`),
  `package.json` symlinks (`TreeManifest::Symlink` ->
  `io::ErrorKind::Unsupported`), and submodule gitlinks (`submodules`, passed as
  `opaque_dirs` to `YarnWorkspace::discover_from`), skipping `node_modules`
  trees. Keys and `ManifestSource::read_to_string` lookups normalize paths via
  `luchta_workspace::normalize_path` to match `WorkspaceTargets::new`.
- `TreeManifests` returns `NotFound` for `yarn.lock`. `base_package_graph`
  passes `Some(lockfile)` to `PackageGraph::build_with_source` whenever the base
  lockfile parsed, so `Dialect::detect` and `load_root_lockfile` never fall back
  to reading `yarn.lock` through `TreeManifests`. It passes `None` only for an
  `Absent` base lockfile, where that `NotFound` matches the base tree.
- **Fail-closed base errors:** Any base-side manifest read/parse failure,
  workspace-glob-matched symlinked `package.json`, or submodule/gitlink a
  workspace glob could reach (unless negations exclude its whole subtree) makes
  `BaseWorkspace::load` print one warning to stderr, with control characters
  escaped, and settle the base lockfile state to
  `LockfileState::Failed`, selecting all non-root candidates while keeping
  `--json` stdout parseable. Unmatched symlinks/submodules and `node_modules`
  are ignored. This global fallback covers only failures to load the base
  workspace.
- **Per-package closure errors:** a manifest that builds into the graph can
  still fail the later closure read on either side. For example, a numeric
  `optionalDependencies` value passes graph parsing (`PackageJsonDependencies`
  ignores those values) but fails `gather_pkg_dep_pairs_from_source`. So does a
  member's working-tree manifest edited after the graph was built; an edited
  root manifest fails it for every candidate.
  `packages_with_changed_dep_closures` then selects that package and those that
  depend on it, whose closures read the same manifest, silently: no warning and
  no select-all.
- **One-sided packages and `Absent` lockfiles:** `ClosureSide::closure` returns
  `None` when a package is absent from that side's `PackageGraph`, and a
  candidate missing from the base graph is always selected. That covers a
  tracked package that joins the workspace only through a root `workspaces`
  change, which has no path diff and, with an `Absent` lockfile, no external
  pairs. A base graph with no packages selects every candidate. That
  happens when loading failed, and also when an unnamed root's `workspaces`
  globs match nothing, which loads cleanly with no warning. Base-only packages are
  excluded from `candidates` because they have no HEAD tasks to run. Each closure is the
  package's dependency pairs, external and workspace, plus the names of direct
  workspace dependencies from that side's graph and the declared-name-to-workspace
  bindings (`PackageGraph::workspace_dependency_bindings`). The edges are still
  compared because they include workspaces that `resolutions` put below an
  external package, which have no pairs. Both-`Absent` lockfiles compare the
  workspace pairs, so member manifests are read there too.
