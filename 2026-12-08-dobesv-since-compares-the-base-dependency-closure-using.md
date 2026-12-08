# --since: compute base dependency closure with base ref's package graph

Issue: `dobesv/luchta#1204`

## Goal

Fix #1204: `packages_with_changed_dep_closures` (`crates/luchta-cli/src/dep_closure_diff.rs`) previously computed base closures with HEAD's package graph, manifests, and resolutions. Build the base-side `PackageGraph` from the base ref (root manifest and workspace manifests read via git at `<ref>`) and compute base closures with it and the base lockfile. Unreadable or unparsable base inputs fail closed and treat candidates as changed (select all). Packages present on only one side compare against an empty closure.

## Tests

- Redirect example: base `app` depends on `leaf: ^1` from the registry; HEAD root `resolutions` redirects `leaf` to a workspace package -> `app` is selected.
- Manifest-only change from a plain range to an `npm:` alias pointing at a workspace -> selected.

## Decisions and learnings

- **ManifestSource seam (`crates/luchta-workspace`):** Added `ManifestSource` and `FileSystemManifests` (`src/manifest_source.rs`), parameterizing `YarnWorkspace::discover_from`, `PackageGraph::build_with_source`, `Redirects::read`, `Dialect::detect`, `load_root_lockfile`, `PackageJsonDependencies::read`, and `find_package_name_at` over `&dyn ManifestSource` while keeping existing filesystem APIs as thin wrappers.
- **Git-tree base loading (`crates/luchta-cli/src/base_workspace.rs`):** Added `TreeManifests` (reads `package.json` blobs from the base commit tree via `gix`, skipping `node_modules`) and `BaseWorkspace::load`. The base graph is only built when the base lockfile state is `Parsed` (an `Absent` base lockfile already gives empty base closures, and `Failed` already selects all candidates).
- **Root path normalization:** `TreeManifests` keys and lookups normalize the workspace root via `luchta_workspace::normalize_path` so non-canonical roots such as `a/../.` match `WorkspaceTargets::new` and still apply root `resolutions`.
- **Closure diffing (`crates/luchta-cli/src/dep_closure_diff.rs`):** `ClosureSide` pairs each side's lockfile state, `PackageGraph`, and `ManifestSource` and compares dependency closures by package name. Missing-side packages compare against an empty closure; base-only packages absent at HEAD have no tasks to run and are excluded from candidates.
- **Fail-closed error handling:** Any base tree, manifest, or graph error logs a single warning to stderr and converts the base lockfile state to `LockfileState::Failed` so `--since` selects every non-root candidate while keeping `--json` stdout valid.
- **Symlinks, submodules, and glob edge cases:** `TreeManifests` records symlinks/gitlinks encountered at `package.json` paths and `opaque_dirs` for submodule directories. `YarnWorkspace::discover_from` fails closed if a matched `package.json` is unsupported or if any non-negated workspace glob could match an opaque directory or anything below it (including `**`, brace groups spanning `/`, and uncompilable segments, while skipping `node_modules` and `!` negations). Known non-blocking residual: `globset` character classes such as `vendor[!.]*` can still cross `/`.
- **Fixture & helper alignment:** Updated `since.rs` test fixtures whose root `package.json` lacked `"workspaces"` (which previously worked only because base used HEAD's graph), made `gather_pkg_dep_pairs` delegate to `gather_pkg_dep_pairs_from_source`, and documented invariants in `AGENTS.md` and `README.md`.
