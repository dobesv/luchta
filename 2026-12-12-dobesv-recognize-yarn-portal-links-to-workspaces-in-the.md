# Recognize Yarn portal links to workspaces

Fix issue #1311: resolved Yarn Berry portals to registered workspaces must create dependency edges using workspace manifest names.

## Goal

Fix https://github.com/dobesv/luchta/issues/1311: direct and root-resolution Yarn Berry portals to registered workspaces create graph edges using workspace manifest names while preserving declared dependency keys. Resolve portal paths against the declaring locator; keep ordinary-directory portal behavior.

## Repository Knowledge

`WorkspaceTargets::classify` in `crates/luchta-workspace/src/dependency_spec.rs` omitted portal classification; `path_target` root-first semantics are correct for `workspace:` paths but unsuitable for portals. `manifest_dependencies::workspace_dependency_bindings` preserves declared keys. Root resolutions are classified with the workspace root, including parent-scoped entries. The existing lockfile parser handles bound portals and existing cache tests require ordinary-directory portals to retain external hashing. `--since` uses graph edges and declared bindings. Verified live Yarn 4.18.1 relative path behavior. Historical #1200 and #1265 define graph/cache and `--since` invariants; #1280 is related nonblocking malformed-manifest handling.

## Steps

1. [done] Research repository docs, current behavior, tracker/PR context and scoped history.
2. [done] Implement portal classification plus focused graph, cache, build-order and `--since` regressions; changeset and scoped instruction clarification.
3. [done] Run full root AGENTS verification pipeline (build, fmt, clippy, nextest, stress, quality, install and native-target Go worker build); obtain review approval.
4. [in progress] Reconcile durable knowledge; deliver branch; wait for PR stability.

## Tasks

No separate task items recorded; progress is tracked in the steps above.

## Decisions and learnings

### Root cause and live Yarn 4.18.1 semantics
- Direct `portal:` dependencies in a member `package.json` resolve relative to the declaring locator (`base_dir`), never falling back to the workspace root (verified with `yarn 4.18.1`: `portal:./packages/types-fork` inside `packages/app` resolves to `packages/app/packages/types-fork`, whereas `portal:../types-fork` resolves to `packages/types-fork`).
- Root `resolutions` entries (`portal:./packages/types-fork`, `portal:packages/types-fork`, `portal:./packages/types-fork/`, and parent-scoped `@example/app/@types/scoped`) bind to the root locator in `yarn.lock`, so their relative paths resolve against the workspace root.
- `portal:<path>` pointing to a non-workspace ordinary directory remains `SpecTarget::Alias(None)` with no workspace edge, even if the dependency key matches a workspace name.
- `Dialect::Classic` continues to ignore `portal:` in `yarn_classic::accepts_resolution_value`.

### Portal selector grammar and path anchoring
- `WorkspaceTargets::portal_target` splits raw `source#selector::bindings` (first raw `::`, then first raw `#` before bindings) before UTF-8 percent-decoding the selector once. Further raw `#` characters in the selector remain literal, and encoded `%23` / `%3A%3A` never act as grammar delimiters.
- Unbound relative paths keep the declaring-directory anchor. Explicit `::locator=...` bindings anchor against the bound workspace path relative to the workspace root, never silently falling back to the declaring directory; unknown, external, duplicate, or missing bound locators yield no workspace target.
- Empty selectors retain the declaring directory as required by Yarn.
- Original resolution replacement strings are preserved unmodified for lockfile consumers.

### Retaining installed portal identity and child traversal
- Directory identity alone does not establish installed dependency-closure identity: a workspace-targeting portal can carry parent-scoped child resolutions that differ from the target workspace's own dependencies.
- `resolutions.rs::Override::WorkspacePortal(target, replacement)` and `ResolutionOverride::WorkspacePortal { target, replacement }` retain both identities so manifest binding/scheduling consumes the registered workspace `target` while cache hashing consumes the installed `replacement` descriptor.
- Both root cache roots and transitive override callbacks traverse the installed portal alias (including optional root replacements, while optional declarations still add no graph edge).
- `lockfile_redirects.rs::RedirectWalk::expand` records the portal workspace target and also follows its installed non-workspace locator so alias-scoped child workspace resolutions remain prerequisites.

### Windows portable absolute path scope decision
- `portal_target` checks `Path::is_absolute` on the decoded selector, so Yarn's portable Windows `/C:/...` path form is not normalized.
- Accepted as a known out-of-scope limitation per user decision: ship without adding Windows portable absolute path normalization.
- Follow-ups noted for later if needed: normalize `/C:/...` drive paths in `dependency_spec.rs::portal_target` and validate `::bindings` syntax separately from `Path::is_absolute`.

### Pre-existing worker test flake diagnosis
- An isolated stress-run failure at `crates/luchta-worker/src/proxy.rs:1311` (`"first"` vs `"second"`) was diagnosed as a pre-existing sleep-based stdout ordering assumption in the delegate test fixture (200 ms / 50 ms shell sleeps vs 20 ms Tokio spawn delay without synchronization), unrelated to `luchta-workspace` or portal changes. Subsequent full workspace nextest and 5x stress runs passed cleanly.

### Verification summary
- Added `percent-encoding = "2.3.2"` directly to `crates/luchta-workspace/Cargo.toml` (already pinned in `Cargo.lock`).
- Regression tests added across `dependency_spec.rs`, `package_graph_alias_tests.rs`, `cache_ctx_resolution_tests.rs`, `crates/luchta-cli/tests/integration.rs`, and `crates/luchta-cli/tests/since_integration.rs` (sharing `crates/luchta-cli/tests/common/portal-workspace.lock`), plus `.changeset/yarn-portal-workspaces.md` and documentation updates in `README.md`, `crates/luchta-workspace/AGENTS.md`, `lib.rs`, and `package_graph.rs`.
- Full verification pipeline passed on the approved implementation: `cargo build --workspace`, `cargo fmt --all`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo nextest run --workspace` (2265 passed, 3 skipped), `cargo nextest run --workspace --stress-count=5` (5/5 passed), `cargo xtask quality` (0 added/worse), `cargo xtask install` (15 Rust binary crates + Go worker), `cargo xtask build-worker --target x86_64-unknown-linux-gnu`, and `git diff --check`.
