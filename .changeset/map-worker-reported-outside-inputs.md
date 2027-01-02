---
luchta: patch
---
# Accept worker-reported inputs outside the package

A worker can now return input paths and globs that start with `../` or go through `node_modules` in its resolve response. luchta rewrites each one to the workspace package it leads to (`../tsconfig/base.json` becomes `@org/tsconfig#base.json`), or to `#path` when only the repo root contains it. It follows `node_modules` links to workspace packages too.

This changes TypeScript tasks now, because the bundled TypeScript workers already report a tsconfig's `include` entries. A task whose `include` has an entry like `../shared/types/**/*` used to fail with a path escape error. It now runs, and is cached with those files as inputs. A config that the tsconfig extends from outside the package still isn't tracked, so keep listing it in the task's `inputs`.

Paths that lead outside the repo, to an installed package or into `.yarn` are dropped, and so are exclusions that start with `../`. An installed file that a worker reports by its literal path, such as `node_modules/@tsconfig/node20/tsconfig.json`, was tracked before and no longer is. Tasks with such an input miss the cache once. To keep tracking the file, list it in the task's own `inputs`.

Entries in your own `inputs` aren't rewritten, so a `../` path there still fails.
