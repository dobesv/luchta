# luchta-cli

Scoped invariants for `--since` base-ref dependency-closure comparison (`#1204`).
See root `AGENTS.md` for workspace-wide validation and
`crates/luchta-workspace/AGENTS.md` for `ManifestSource`, `PackageGraph`, and
`cache_ctx.rs` resolution rules.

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
  still fail the later closure read on either side. For example, with a
  parsed lockfile, a numeric `optionalDependencies` value passes graph
  parsing (`PackageJsonDependencies` ignores those values) but fails
  `gather_pkg_dep_pairs_from_source`. `packages_with_changed_dep_closures`
  then selects just that package, silently: no warning and no select-all.
- **One-sided packages and `Absent` lockfiles:** `ClosureSide::closure` returns
  `None` when a package is absent from that side's `PackageGraph`, and a
  candidate missing from the base graph is always selected. That covers a
  tracked package that joins the workspace only through a root `workspaces`
  change, which has no path diff and, with an `Absent` lockfile, no external
  pairs. A base graph with no packages selects every candidate. That
  happens when loading failed, and also when an unnamed root's `workspaces`
  globs match nothing, which loads cleanly with no warning. Base-only packages are
  excluded from `candidates` because they have no HEAD tasks to run. Each closure is the external pairs,
  the names of direct workspace dependencies from that side's graph, and the
  declared-name-to-workspace bindings
  (`PackageGraph::workspace_dependency_bindings`), so a root `resolutions`
  retarget from one workspace to another, or a swap of two dependencies'
  targets, selects the dependent. Both-`Absent` lockfiles compare only those
  workspace edges and bindings; `--since` doesn't read manifests for external
  pairs there.
