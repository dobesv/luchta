# `@dobesv/luchta-workers`: a TypeScript worker package shipped with each release

Date: 2026-12-28. Status: approved.

## Intent

A private application has built a large amount of luchta tooling in TypeScript: a
1,948-line `luchta-config.mts` and the application's luchta workspace package (nine
resident workers on a shared runtime). Much of it has nothing to do with
that application and would help any project that uses luchta with TypeScript,
node:test or jest. The maintainer wants those parts pulled up into the luchta repo as
reusable pieces that the app then consumes the same way any other luchta user
would.

This is three projects, done one at a time (no stacked pull requests):

1. **This design:** the worker runtime as an installable package, plus the
   config helpers as copy/paste snippets.
2. The test runner worker (jest and node:test), with hooks for the
   application-specific parts.
3. The eslint and clean workers.

Projects 2 and 3 get their own designs. This document only covers project 1,
but it sets up the package they will land in.

## Goals

- A luchta user can write a resident worker in TypeScript by installing one
  package and implementing a `Worker` object, without copying the wire
  protocol.
- The TypeScript runtime is tested against the Rust crate's protocol
  fixtures and against a real `luchta` binary, in the same repository, so a
  protocol change that breaks it fails CI here.
- The app can delete its own copy of the runtime and import this package
  instead, with no behaviour change.
- The reusable parts of the app's config script are available to copy, and
  are checked so they don't rot.
- Issue #6 (publish TypeScript types for the config) is closed by the
  snippets.

## Non-goals

- Moving any worker (test runner, eslint, clean, babel, graphql-codegen). Those
  are projects 2 and 3 or stay in the app.
- Changing runtime behaviour. This is a faithful move. In particular the
  runtime keeps answering every `resolveTask` with `accept`; a `resolve` hook
  on `Worker` is a later addition, made when a worker needs it.
- A config-helper library that projects install. Decided against: see
  Constraints.
- Publishing to npmjs.com. The same tarball could be published there later.
- Windows. Resident workers are Unix-only in luchta today.

## Anti-goals

- A package whose version can differ from the luchta binary it was released
  with. The package speaks the binary's protocol, so they ship together with
  one version.
- The application's conventions leaking into the package (CI timing, package names,
  file-suffix conventions).
- Config snippets that exist only as prose in the README and silently go
  stale.

## Constraints

- **Node won't strip types under `node_modules`.** Verified on Node 24.22.3:
  a `.ts` file under a `node_modules/` path fails with
  `ERR_UNSUPPORTED_NODE_MODULES_TYPE_STRIPPING`, including from Yarn PnP's
  cache zip. The app's workers run from `.ts` today only because they live in
  a workspace. So the published package ships compiled JavaScript and `.d.ts`
  files.
- **The config script runs under plain `node`, before `yarn install`.** Under
  Yarn PnP it can't resolve an installed package at all. That is why config
  helpers are snippets rather than a dependency.
- **The source of truth for the runtime is the app's merged subtasks work**
  (a pull request in the application, merged 2026-12-23). The copy to move is
  `<the app's luchta package>/src/runtime` and `src/sarif` on the app's default
  branch at the time of the move. A local app checkout may be stale; fetch first.
- **Repository rules** in `AGENTS.md` apply: a changeset file with the
  `luchta` key, the full verification pipeline, and `.mergify.yml`
  `merge_conditions` updated when a required CI job is added.
- The repository's JavaScript must not disturb the Cargo workspace: nothing
  under `crates/` or `xtask/` gains a Node dependency for
  `cargo nextest run --workspace`.

## Approaches

Three ways to get a built package to a project were considered.

1. **A tarball attached to each GitHub Release (chosen).** A release job
   compiles and packs the package and uploads `luchta-workers-v<version>.tgz`
   beside the platform archives. Projects depend on the release URL. It works
   with yarn, npm and pnpm and always carries the binary's version. The cost
   is that a version bump means editing a URL, which Renovate only does with a
   custom regex rule.
2. **Inside the platform archives, beside the binaries.** Nothing to install
   or bump and it can never mismatch the binary. But it isn't in
   `package.json`, so editors get no types, and workers would have to load
   jest and eslint from the project by hand.
3. **Published to npmjs.com.** The most conventional, and Renovate handles it
   natively. It needs an npm name and publish credentials, and the maintainer asked for
   GitHub.

The maintainer picked the tarball, "for now". Option 3 stays open because it would
publish the same tarball.

Two earlier forks were also settled in conversation:

- *No build step, via a type-stripping load hook.* Spiked and it works under
  Yarn PnP, but the maintainer decided a build step is fine because releases are built
  and packaged anyway. Dropped.
- *Config helpers as an installable library or shipped beside the binaries.*
  The maintainer chose copy/paste snippets instead.

## Design

### The package

The maintainer decided: one tarball per release, installed by URL.

```json
{
  "devDependencies": {
    "@dobesv/luchta-workers": "https://github.com/dobesv/luchta/releases/download/luchta/v0.3.15/luchta-workers-v0.3.15.tgz"
  }
}
```

The rest of this section is my call unless marked.

- **Name (the maintainer decided).** `@dobesv/luchta-workers`, matching the maintainer's GitHub
  org, which is the scope they would publish under on npmjs.com. They do not
  control `@luchta` there.
- **Licence (the maintainer decided).** The app's runtime code is cleared to be
  published in the public repository under MIT. The repository declares MIT
  in `Cargo.toml` but has no licence file: add a `LICENSE` file at the
  repository root, set `"license": "MIT"` in the package, and include the
  licence text in the tarball.
- **Location.** A new top-level `packages/workers/` directory. One package
  rather than several, so that
  projects 2 and 3 add subpath exports instead of new tarballs. When jest and
  eslint arrive they will be optional peer dependencies, so a node:test-only
  project doesn't install jest.
- **Contents for this project.** The app's `src/runtime` and `src/sarif`,
  moved with their tests:
  - protocol types and message constructors, including subtask protocol v1;
  - `runWorker` and `runWorkerMain`, the heap-pressure limiter, idle purge
    and GC, the output guard, the job context, `spawnCaptured`, the line
    splitter, `relativizeOutputs`, target parsing, and the subtask plumbing;
  - the SARIF helpers `findRepoRoot` and `relativizeSarifUris`;
  - the subtask test driver (`testing/driveSubtaskWorker`), exported for
    worker authors' own tests because the app's test runner tests use it.
- **Left behind in the app:** the CI timing recorder (specific to the application's CI) and every
  worker.
- **Exports.** The root export is the runtime; `@dobesv/luchta-workers/sarif` and
  `@dobesv/luchta-workers/testing` are subpaths. The exported names must cover
  everything the app's remaining workers import from `../runtime` and
  `../sarif` today, so the app's switch is an import-path change only.
- **No runtime dependencies.** The runtime uses Node built-ins only and that
  must stay true.
- **Source and build.** Source stays TypeScript with `.ts` import
  extensions, erasable syntax only, so tests run straight from source with
  `node --test`. The build is `tsc` emitting ESM JavaScript and declarations
  to `dist/`, rewriting the `.ts` import extensions. Only `dist/`,
  `package.json` and the licence text go in the tarball.
- **Package manager for the repo's JavaScript:** npm with a committed
  `package-lock.json`, scoped to `packages/workers/`. Dev dependencies are
  `typescript` and `@types/node`. Renovate picks them up with the existing
  config.
- **Node version.** Pin a Node version in `.tool-versions` for development
  and CI. The published `engines` field states the lowest Node the compiled
  output supports; the builder determines that.

### One version

The Cargo workspace version is the only version. `package.json` in git
carries a placeholder, and the pack step stamps the workspace version into
the copy it packs. Knope's config does not change. The tarball name is
`luchta-workers-v<version>.tgz`, matching the platform archives'
`luchta-v<version>-<triple>` pattern.

Packing is one command that CI, the release workflow and a developer all
run the same way. The repo's convention for that is an `xtask` subcommand
(compare `cargo xtask build-worker`), so: `cargo xtask pack-workers`, which
installs, builds, stamps the version and writes the tarball. The exact
flags and output directory are the builder's call.

### Release

`release.yaml` gains one job, outside the platform matrix, that runs the
pack command and uploads the tarball to the same GitHub Release with the
same action the archives use. It follows the existing rules for release
candidates and for `workflow_dispatch` runs, where it uploads a workflow
artifact instead.

### Tests

- **Unit tests** move with the code and run under `node --test`.
- **Shared protocol fixtures.** The app's runtime tests carry copies of
  `crates/luchta-worker/tests/fixtures/subtasks/*.json`. Delete the copies;
  the TypeScript tests read the Rust crate's fixture files in place. A change
  to a fixture then has to pass both sides. My call: this project shares
  only the seven subtask fixtures that exist. The rest of the protocol
  (`run`, `log`, `report`, `progress`, `done`) is covered by the end-to-end
  test against the real binary. Shared fixtures for the whole protocol, with
  Rust tests asserting them, are a follow-up.
- **Type drift to fix in the move.** The app's `protocol.ts` says it mirrors
  the Rust types exactly but lacks fields the Rust side has: `inputs` and
  `outputs` on the run request, and `toolVersion` on the `modify` resolve
  decision (`crates/luchta-worker/src/lib.rs`). Add them as optional fields.
  This is a type-only change; runtime behaviour stays the same.
- **One end-to-end test** in which a real `luchta` binary runs a task
  against a small worker written on this runtime, covering a plain run, a
  report, and a run that spawns subtasks. It lives on the JavaScript side so
  `cargo nextest run --workspace` keeps needing no Node. It fails, rather
  than skips, when the binary is missing in CI.
- **A packed-tarball smoke test:** install the tarball into a scratch
  project and start a worker from it, which proves the `exports` map and the
  compiled output work from under `node_modules`.

### CI

A new `ci.yml` job, `Workers package`, on Ubuntu: build the `luchta`
binary, install, type-check, run the unit and end-to-end tests, check the
example config (below), pack, and run the tarball smoke test. Add it to
`merge_conditions` in `.mergify.yml`.

### Config snippets

The maintainer decided: config helpers ship as code people copy into their own
config, not as a dependency.

My call on the form: one runnable example, `examples/luchta-config.mts`,
written for an imaginary Yarn TypeScript monorepo and organised in clearly
separated, individually copyable sections. The README's long embedded
example config is replaced by a short sketch and a link, so the types live
in one place. The CI job runs the example with `node` and feeds it to the
real binary's config loader, so a snippet that stops producing a valid
config fails CI.

Sections, each generalised from the app's config with application names
removed:

- the config types (`DependsOn`, `EnvSpec`, `TaskDefinition`,
  `WorkerDefinition`, `LuchtaConfig`) and the input/output pattern reference
  comment;
- `propagateEnv`, for whitelisting environment variables as cache inputs or
  as config-only;
- `findFiles`, a dependency-free file lookup through `git ls-files`;
- a worker command builder that composes the yarn filter, file-exists
  filter, extra resolve worker, lazy worker, watcher and `node` flags
  (the app's `luchtaWorkerCommand`), including the precomputed Yarn PnP
  `NODE_OPTIONS`;
- adding `#yarn-install` to every yarn-worker task automatically;
- the `#check-luchta-version` prerequisite (already in the README; it
  moves here);
- a Renovate rule that bumps the tarball URL together with the `luchta`
  line in `.tool-versions`. This one is JSON for `renovate.json`, so it goes
  in the README next to the install instructions rather than in the example.

### Documentation

- README: a section on writing a worker in TypeScript (install line, a
  minimal worker, the `Worker` and `JobContext` contract, subtasks), the
  snippet pointer, and the Renovate rule.
- `AGENTS.md`: the new package in the project structure, its test and pack
  commands, and the rule that protocol changes in `luchta-worker` must update
  the TypeScript side in the same change.
- A `minor` changeset.

### The app's switch (follow-up, separate repository)

After the first release that carries the tarball, a pull request in
the private application adds the dependency, deletes `src/runtime` and `src/sarif`
apart from the CI timing recorder, and repoints imports. It is not part of this
repository's pull request.

Before this repository's pull request is pushed, prove the switch locally:
pack the tarball, install it into an app worktree by file path, repoint the
imports, and run the app's luchta package tests and a real `luchta run`
of a task that uses a TypeScript worker. Do not commit or push anything in
the app as part of this project.

## Risks to check early

- **Two copies of types in the app's graph.** The app's remaining workers
  will mix their own code with this package's `JobContext` type. The local
  proof above is what catches a mismatch.

## Deferred to project 2

- **Locating an installed package's worker bin from the config script.**
  The app hard-codes bin paths inside its own workspace, which works on a
  fresh checkout. An installed package's bin does not exist until
  `yarn install` has run, and the app runs `yarn install` as a luchta task,
  so the config script can't resolve the path when it is evaluated. The
  answer is probably to resolve at worker start, behind `luchta-lazy-worker`.
  Project 1 ships no bin, so it publishes no snippet for this; project 2
  ships the first bin and has to settle it, including whether workers are
  exposed as `bin` entries or importable subpaths.

## Left to the builder

- File layout inside `packages/workers/`, the `tsconfig` split between
  type-checking and emitting, and lint or format setup for the package.
- How `pack-workers` stamps the version and where it writes the tarball.
- The end-to-end test's harness and how it finds the binary.
- The wording and order of the example config's sections.
- The lowest supported Node version for `engines`.
