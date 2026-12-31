---
luchta: minor
---
# Track workspace packages in `dependencies` cache keys

`dependencies` filters now cover workspace packages as well as external packages from `yarn.lock`. A matched workspace package contributes a digest of its built-in entry-point and resolution `package.json` fields (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, and `dependenciesMeta`), its external dependencies' lockfile closures (including `devDependencies`), and the same recursively for every workspace package it depends on via `dependencies`, `devDependencies`, `optionalDependencies`, and workspace-bound `peerDependencies`.

- Unlisted fields such as `version`, `scripts`, and `description` are ignored, and reordering top-level keys or bumping an internal workspace range leaves the hash unchanged. Reordering nested keys (such as `exports` conditions) busts the cache.
- Workspace manifest fields are tracked even when there is no `yarn.lock`.
- `luchta why` and `--since` use the same workspace identity logic (`--since` now also selects `optionalDependencies` and workspace-bound `peerDependencies` consumers when an upstream package's entry points change). Watch mode does not yet recheck after an `exports`-only edit in a workspace dependency until the next `yarn.lock` change.
- **Relative root `patch:` overrides:** A selected dependency replaced by a relative root `patch:` entry in `resolutions` (for example `patch:x@npm%3A1.0.0#./x.patch`) is now read from `yarn.lock` and hashed into cache keys, even with an external-only filter. Editing the patch file triggers a rerun once `yarn install` updates the entry's hash (`resolution` / `checksum`) in `yarn.lock`.

**Expected impact after upgrading:**

- Tasks whose `dependencies` filter selects a workspace package, and tasks selecting a dependency replaced by a relative root `patch:`, will miss the cache once. Tasks using `[]`, unmatched filters, or external-only filters without such a patch keep their existing cache keys.
- Some tasks will rerun more often (for example, on upstream `exports` or `devDependencies` changes).
- To narrow a task that does not depend on workspace entry points or runtime dependencies (such as Babel, SWC, or a formatter), set `dependencies` to only the tool packages it uses (for example `["@babel/*"]`), or `[]` when it depends on none, and list its config files in `inputs`.
