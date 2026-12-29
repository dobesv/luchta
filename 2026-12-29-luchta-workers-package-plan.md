# `@dobesv/luchta-workers` Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship the app's TypeScript worker runtime from this repository as `@dobesv/luchta-workers`, a tarball attached to each GitHub Release, and publish the reusable config helpers as a checked example config.

**Architecture:** A new `packages/workers/` npm package holds the runtime moved unchanged from the private application. Tests run from TypeScript source under `node --test`; a `tsc` build emits `dist/` only for packing. `cargo xtask pack-workers` builds, stamps the Cargo workspace version and writes the tarball; CI and the release workflow both call it.

**Tech Stack:** TypeScript 5.9 (erasable syntax, `.ts` import extensions), Node 24 for development with `node:test`, npm, Rust `xtask` (clap), GitHub Actions.

**Spec:** `2026-12-28-luchta-workers-package-design.md`, published beside this plan.

## Global Constraints

- Package name `@dobesv/luchta-workers`; licence MIT; tarball name `luchta-workers-v<version>.tgz`.
- `packages/workers/package.json` in git has `"version": "0.0.0"`. The Cargo `[workspace.package] version` is the only real version. `knope.toml` does not change.
- The runtime has no runtime dependencies: Node built-ins only. `devDependencies` are `typescript` and `@types/node` only.
- Faithful move: no behaviour change to moved code. The only source edits allowed are import paths, the fixture path, the header comment in `protocol.ts`, the three optional type fields in Task 1, and type annotations needed to satisfy the compiler.
- Nothing under `crates/` or `xtask/` may need Node for `cargo nextest run --workspace`.
- No application names anywhere in this repository's new files: no application package scope, CI system name or package paths.
- Source of the move: the application's checkout at `origin/master`. Read it with `git -C`; never commit, push or leave files in that repository, except the throwaway worktree in Task 7.
- Published `engines`: `"node": ">=22"`.
- Work on the current branch `dobesv/typescript-utilities`. Commit after each task. Commit messages are plain sentences with no AI attribution footer.
- `npm ci` and `npm install` need `registry.npmjs.org`. If the sandbox blocks it, re-run the command with that host allowed; do not work around a refusal.
- New Rust code must pass `cargo xtask quality` (rustqual). Read "Code quality gate" in `AGENTS.md` before writing `xtask/src/pack_workers.rs`.

## Review Focus

1. A consumer's `tsc` with `moduleResolution: nodenext` must type-check against the installed tarball (the emitted `.d.ts` files must not point at `.ts` paths). Pinned in Task 2.
2. The tarball must contain only `package.json`, `LICENSE` and `dist/`, with no `*.test.*` files and no fixtures. Pinned in Task 2.
3. Packing must leave the git working tree clean and `package.json` at `0.0.0`, while the packed `package.json` carries the Cargo version. Pinned in Task 2.
4. A stray `console.log` in a worker loaded from the installed package must not put non-JSON lines on the protocol stream. Pinned in Task 2.
5. A release tag whose version differs from the Cargo version must fail the release job instead of uploading a misnamed tarball. Pinned in Task 5.

---

### Task 1: Package scaffold and the runtime move

**Files:**
- Create: `LICENSE` (MIT text, copyright holder taken from `authors` in the root `Cargo.toml`)
- Create: `packages/workers/package.json`, `packages/workers/package-lock.json`, `packages/workers/tsconfig.json`
- Create: `packages/workers/src/runtime/**` and `packages/workers/src/sarif/**` (moved)
- Create: `packages/workers/src/index.ts`, `packages/workers/src/sarif/index.ts`, `packages/workers/src/testing/index.ts`
- Test: `packages/workers/src/index.test.ts`, plus the moved `*.test.ts` files
- Modify: `.tool-versions` (add `nodejs 24.22.3`), `.gitignore` (add `node_modules/` and `/packages/workers/dist/`)

**Interfaces:**
- Produces: the three entry modules below. Later tasks and the app import only through them.
  - `src/index.ts` value exports, exactly: `accept`, `done`, `encodeResponse`, `log`, `parseMessage`, `progress`, `prune`, `reject`, `relativizeOutputs`, `report`, `resolved`, `runWorker`, `runWorkerMain`, `spawnSubtasks`, `splitArgs`, `subtaskDone`, `subtasksOffered`, `targetFromRequest`, `targetFromResolve`.
  - `src/index.ts` type exports: every exported type of `runtime/protocol.ts`, plus `Worker`, `JobContext`, `JobSubtasks`, `RunResult`, `SpawnOpts`, `RunWorkerOptions`, `Target`.
  - `src/sarif/index.ts`: `findRepoRoot`, `relativizeSarifUris`.
  - `src/testing/index.ts`: `driveSubtaskWorker` (named re-export of the module's default) and type `DriveSubtaskWorkerOptions`.
- Produces: npm scripts `typecheck` (`tsc --noEmit -p tsconfig.json`) and `test` (`node --disable-warning=ExperimentalWarning --test 'src/**/*.test.ts'`).

- [ ] **Step 1: Scaffold.** Write `package.json` with `"name": "@dobesv/luchta-workers"`, `"version": "0.0.0"`, `"type": "module"`, `"license": "MIT"`, `"engines": {"node": ">=22"}`, the two scripts above, and dev dependencies `typescript@~5.9.3` and `@types/node@^24`. Write `tsconfig.json` with `module` and `moduleResolution` `nodenext`, `target` `ES2022`, `strict`, `noUncheckedIndexedAccess`, `noUnusedLocals`, `verbatimModuleSyntax`, `erasableSyntaxOnly`, `allowImportingTsExtensions`, `noEmit`, `types: ["node"]`, `skipLibCheck`, including `src`, `e2e` and `scripts`. Run `npm install` in `packages/workers` to create the lockfile.

- [ ] **Step 2: Write the failing export test** in `src/index.test.ts`:

```ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as root from './index.ts';
import * as sarif from './sarif/index.ts';
import * as testing from './testing/index.ts';

test('root exports exactly the public runtime values', () => {
  assert.deepEqual(Object.keys(root).sort(), [
    'accept', 'done', 'encodeResponse', 'log', 'parseMessage', 'progress',
    'prune', 'reject', 'relativizeOutputs', 'report', 'resolved', 'runWorker',
    'runWorkerMain', 'spawnSubtasks', 'splitArgs', 'subtaskDone',
    'subtasksOffered', 'targetFromRequest', 'targetFromResolve',
  ]);
});

test('subpath entry points export their helpers', () => {
  assert.deepEqual(Object.keys(sarif).sort(), ['findRepoRoot', 'relativizeSarifUris']);
  assert.deepEqual(Object.keys(testing).sort(), ['driveSubtaskWorker']);
});
```

- [ ] **Step 3: Run it.** `cd packages/workers && npm test`. Expected: FAIL, cannot find `./index.ts`.

- [ ] **Step 4: Move the code.** From the repository root:

```bash
APP=<app checkout>; SRC=<the app's luchta package>/src
git -C "$APP" archive origin/master "$SRC/runtime" "$SRC/sarif" \
  | tar -x --strip-components=4 -C packages/workers/src
rm packages/workers/src/runtime/<the CI timing recorder>.ts
rm -r packages/workers/src/runtime/testing/fixtures
```

Then:
- In `src/runtime/subtaskProtocol.test.ts`, point `fixtureDir` at `path.join(import.meta.dirname, '../../../../crates/luchta-worker/tests/fixtures/subtasks')` and replace the "byte-for-byte copies" comment with one saying the tests read the Rust crate's fixtures in place.
- In `src/runtime/protocol.ts`, change the header comment to say the shapes mirror `crates/luchta-worker/src/lib.rs` in this repository, and add three optional fields: `inputs?: string[]` and `outputs?: string[]` on `WorkerRequest`, and `toolVersion?: string` on the `modify` arm of `ResolveResult`.
- Write the three index modules to match the Interfaces block.

- [ ] **Step 5: Add a test for the new type fields** in `src/runtime/protocol.test.ts`: `parseMessage` of a `run` line carrying `"inputs":["src/**"],"outputs":["dist/**"]` returns an object whose `inputs` and `outputs` equal those arrays, and `encodeResponse(resolved('t', { decision: 'modify', toolVersion: '1.2.3' }))` round-trips through `JSON.parse` with `result.toolVersion === '1.2.3'`.

- [ ] **Step 6: Make it pass.** Run `npm run typecheck` and `npm test`. Expected: both pass, and the test count is the moved suite plus the three new tests. If `strict` reports an error whose fix would change behaviour, turn off that one strict sub-option in `tsconfig.json` with a comment naming the file, rather than editing logic.

- [ ] **Step 7: Check for leaks.** A case-insensitive search of `packages/workers/src` and `LICENSE` for the application's name and its CI system's name prints nothing.

- [ ] **Step 8: Commit** `LICENSE`, `.tool-versions`, `.gitignore` and `packages/workers` (not `node_modules`): "Add the TypeScript worker runtime as packages/workers". Put the app commit the code came from in the message body.

---

### Task 2: Build, `cargo xtask pack-workers`, and the tarball smoke test

**Files:**
- Create: `packages/workers/tsconfig.build.json`, `packages/workers/scripts/smoke-tarball.mjs`
- Create: `xtask/src/pack_workers.rs`
- Modify: `packages/workers/package.json` (`exports`, `files`, scripts `build` and `smoke`), `xtask/src/main.rs` (register the subcommand)

**Interfaces:**
- Consumes: the entry modules from Task 1.
- Produces: `cargo xtask pack-workers [--out-dir <dir>]`. Default output directory `target/workers`. It prints the tarball's path as its last stdout line and exits non-zero on any failure. The file is `luchta-workers-v<workspace version>.tgz`.
- Produces: `npm run smoke -- <tarball path>`, exit 0 when the tarball is usable.
- Produces: `pack_workers::tarball_file_name(version: &str) -> String` and `pack_workers::stamp_version(package_json: &str, version: &str) -> Result<String, String>`.

- [ ] **Step 1: Write failing Rust unit tests** in `xtask/src/pack_workers.rs`:
  - `tarball_file_name("0.3.15") == "luchta-workers-v0.3.15.tgz"`.
  - `stamp_version(r#"{"name":"@dobesv/luchta-workers","version":"0.0.0","type":"module"}"#, "0.3.15")` parses to JSON whose `version` is `"0.3.15"` and whose `name` and `type` are unchanged.
  - `stamp_version("not json", "0.3.15")` is an `Err`.

- [ ] **Step 2: Run them.** `cargo nextest run -p xtask pack_workers`. Expected: FAIL to compile.

- [ ] **Step 3: Implement the build config and the subcommand.**
  - `tsconfig.build.json` extends `tsconfig.json`, sets `noEmit: false`, `outDir: dist`, `rootDir: src`, `declaration: true`, `rewriteRelativeImportExtensions: true`, includes `src`, excludes `**/*.test.ts`.
  - `package.json`: `"build": "tsc -p tsconfig.build.json"`, `"smoke": "node scripts/smoke-tarball.mjs"`, `"files": ["dist", "LICENSE"]`, and an `exports` map with `types` and `default` conditions for `"."` (`dist/index`), `"./sarif"` (`dist/sarif/index`) and `"./testing"` (`dist/testing/index`).
  - `pack-workers`: run `npm ci` then `npm run build` in `packages/workers`; copy `package.json` (through `stamp_version` with the workspace version), `dist/` and the root `LICENSE` into a temporary staging directory; run `npm pack --pack-destination <out-dir>` there; rename the result to `tarball_file_name(version)`. Read the workspace version from the root `Cargo.toml` `[workspace.package]`. Staging is what keeps the working tree's `package.json` at `0.0.0`.

- [ ] **Step 4: Run the Rust tests.** `cargo nextest run -p xtask pack_workers`. Expected: PASS.

- [ ] **Step 5: Write the smoke script** `scripts/smoke-tarball.mjs <tarball>`. It fails with a message and exit 1 on the first failed check:
  1. `tar -tzf` lists only `package/package.json`, `package/LICENSE` and paths under `package/dist/`; no path contains `.test.` or `fixtures`; `package/dist/index.js` and `package/dist/index.d.ts` are present. (Review Focus 2)
  2. The packed `package.json` has a version that is not `0.0.0`. (Review Focus 3)
  3. In a fresh temporary directory, `npm install <tarball>` succeeds.
  4. A worker file there imports `runWorkerMain` from `@dobesv/luchta-workers`, and its `run` calls `console.log('stray')`, then `ctx.stdout('hello')`, and returns 0. Feed it one `run` request line on stdin, then close stdin. Every stdout line parses as JSON; one is `{"type":"log","stream":"stdout","line":"hello",...}`; the last is a `done` with `exitCode` 0; the process exits 0. (Review Focus 4)
  5. Importing `@dobesv/luchta-workers/sarif` and `@dobesv/luchta-workers/testing` succeeds.
  6. A `consumer.ts` there that imports `type Worker` and `runWorkerMain` and defines a worker type-checks with this package's own `tsc` binary, using `--noEmit --module nodenext --moduleResolution nodenext --strict` and **without** `--skipLibCheck`. (Review Focus 1)

- [ ] **Step 6: Run the real thing.**

```bash
cargo xtask pack-workers
npm --prefix packages/workers run smoke -- "$(ls target/workers/luchta-workers-v*.tgz)"
git status --short packages/workers
```

Expected: the tarball path printed, the smoke script exits 0, and `git status` shows no change to `packages/workers/package.json`. (Review Focus 3)

- [ ] **Step 7: Quality gate.** `cargo clippy -p xtask --all-targets -- -D warnings` and `cargo xtask quality`. Expected: no new findings.

- [ ] **Step 8: Commit:** "Add cargo xtask pack-workers and a tarball smoke test".

---

### Task 3: End-to-end test against a real `luchta` binary

**Files:**
- Create: `packages/workers/e2e/fixtureWorker.ts`, `packages/workers/e2e/luchtaWorkspace.ts`
- Test: `packages/workers/e2e/worker.e2e.test.ts`
- Modify: `packages/workers/package.json` (script `test:e2e`: `node --disable-warning=ExperimentalWarning --test 'e2e/**/*.test.ts'`)

**Interfaces:**
- Consumes: `runWorkerMain`, `targetFromRequest`, `Worker` from `../src/index.ts`.
- Produces: `luchtaBin(): string` in `luchtaWorkspace.ts`, which returns `process.env.LUCHTA_BIN` or `<repo root>/target/debug/luchta` and throws `Error("luchta binary not found at <path>; run cargo build -p luchta-cli or set LUCHTA_BIN")` when the file is missing. It never skips.
- Produces: `createWorkspace(options: { tasks: Record<string, object>; workerCommand: string }): Promise<{ dir: string; luchta(args: string[]): Promise<{ code: number; stdout: string; stderr: string }>; cleanup(): Promise<void> }>`. It builds a temporary git repository with a root `package.json` (`"workspaces": ["packages/*"]`), one package `packages/a` with a `package.json` and one tracked source file, and an executable `luchta-config.sh` printing the config. Model it on `Fixture::new` in `crates/luchta-cli/tests/worker_subtasks_e2e.rs`. `luchta` runs with a scrubbed environment: `PATH`, a temporary `HOME`, and no inherited `LUCHTA_*` variables, so a developer's shared-cache settings can't change the result.
- Produces: `fixtureWorker.ts`, a worker on this runtime whose behaviour is chosen by the task's `command`:
  - `plain`: `ctx.stdout('fixture plain ok')`, return 0.
  - `fail`: `ctx.stderr('fixture failure detail')`, return 3.
  - `report`: `ctx.report('note.txt', 'text/plain', 'fixture report body')`, return 0.
  - `subtasks`: when `ctx.subtasks` exists, spawn keys `one` and `two` at weight 1, log `granted <key>` for each grant, call `done` for each, return 0 after both; when it doesn't exist, log `no subtasks offered` and return 0.

- [ ] **Step 1: Write the failing tests** in `worker.e2e.test.ts`. Each test builds a workspace whose worker command is `node <absolute path to fixtureWorker.ts>` and whose tasks have `"worker": "fx"` and `"cache": {}`:
  - `plain run succeeds and its output is in the logs`: `luchta run plain` exits 0, and `luchta logs plain` output contains `fixture plain ok`.
  - `a failing run fails the build and shows its stderr`: `luchta run fail` exits non-zero and its combined output contains `fixture failure detail`.
  - `a report is stored and retrievable`: after `luchta run report`, `luchta logs report --file note.txt` prints `fixture report body`.
  - `subtasks are granted and settled`: after `luchta run subtasks`, the task's logs contain both `granted one` and `granted two`, and the run exits 0.

  Check `luchta logs --help` on the built binary for the exact argument order before fixing the invocations.

- [ ] **Step 2: Run them.** `cargo build -p luchta-cli && npm --prefix packages/workers run test:e2e`. Expected: FAIL, `fixtureWorker.ts` missing.

- [ ] **Step 3: Implement** `luchtaWorkspace.ts` and `fixtureWorker.ts` to the Interfaces block.

- [ ] **Step 4: Run them again.** Expected: 4 tests pass. Then run with `LUCHTA_BIN=/nonexistent`; expected: every test fails with the "luchta binary not found" message.

- [ ] **Step 5: Commit:** "Test the TypeScript worker runtime against the luchta binary".

---

### Task 4: The example config

**Files:**
- Create: `examples/luchta-config.mts`
- Test: `packages/workers/e2e/exampleConfig.e2e.test.ts`

**Interfaces:**
- Consumes: `luchtaBin` and the temporary-workspace approach from Task 3.
- Produces: `examples/luchta-config.mts`, executable, shebang `#!/usr/bin/env -S -u NODE_OPTIONS node`, Node built-ins only, printing a config for an imaginary Yarn TypeScript monorepo.

The example is generalised from the application's `luchta-config.mts` at `origin/master`. Each section starts with a banner comment `// === <title> ===` and can be copied on its own. Sections, in order:

1. **Config types**: `DependsOn`, `EnvSpec`, `TaskDefinition`, `WorkerDefinition`, `LuchtaConfig`, and the input/output pattern reference comment (app lines 95–268).
2. **`propagateEnv`** (app lines 278–306), with its doc comment.
3. **`findFiles`** (app lines 22–36).
4. **`workerCommand`**: the app's `luchtaWorkerCommand` (lines 436–530) with the hard-coded bin map replaced by a `script` parameter holding a workspace-relative path to the worker's entry file, plus `pnpNodeOptions()` (the app's `workspaceNodeOptions` without `--use-openssl-ca`).
5. **Automatic `#yarn-install`** dependency for yarn-worker tasks (app lines 1935–1946).
6. **`#check-luchta-version`** (app lines 853–859).
7. **An assembled config** that uses every helper above: workers `yarn`, `bash`, `tsc` (`luchta-yarn-filter -- luchta-tsc-worker`), and one TypeScript worker built with `workerCommand` pointing at `tools/my-worker/main.ts`; tasks `#yarn-install`, `#check-luchta-version`, `build:types`, `build`, `test` and `lint`.

- [ ] **Step 1: Write the failing tests** in `exampleConfig.e2e.test.ts`:
  - `the example prints a config with the expected shape`: run the file with `node` inside a temporary git repository; stdout parses as JSON; `workers` has keys `yarn`, `bash`, `tsc` and the TypeScript worker; `tasks['build:types'].worker === 'tsc'`; every task whose `worker` is `yarn`, other than `#yarn-install`, has `#yarn-install` in `dependsOn`.
  - `luchta check accepts the example`: copy the file to a temporary workspace as `luchta-config.mts`, with one package that has `build`, `test` and `lint` scripts, a `tsconfig.json`, and a `tools/my-worker/main.ts` that is a minimal accept-everything worker on this runtime. Run `luchta check` with `PATH` set to the binary's directory, then a directory holding a `luchta-tsc-worker` shell stub that `exec`s `node` on Task 3's `fixtureWorker.ts`, then the inherited `PATH`. Expected: exit 0. The stub exists because the Go worker is not built in this job; the other worker binaries come from `cargo build --workspace`. `luchta-lazy-worker` answers `resolveTask` itself, so `check` never starts the `node` worker and the workspace needs no `.pnp.cjs`.
  - `the example carries no project-specific names`: the file's text matches none of a short list of words that identify the application.

- [ ] **Step 2: Run them.** `npm --prefix packages/workers run test:e2e`. Expected: the three new tests FAIL, file missing.

- [ ] **Step 3: Write `examples/luchta-config.mts`** to the section list, and `chmod +x` it.

- [ ] **Step 4: Run them again** after `cargo build --workspace`. Expected: PASS. Also run `npm --prefix packages/workers run typecheck` after adding `../../examples/luchta-config.mts` to that `tsconfig.json`'s `include`; expected: PASS.

- [ ] **Step 5: Commit:** "Add a checked example luchta-config with reusable helpers".

---

### Task 5: CI, release and Mergify

**Files:**
- Modify: `.github/workflows/ci.yml`, `.github/workflows/release.yaml`, `.mergify.yml`

**Interfaces:**
- Consumes: `cargo xtask pack-workers`, and npm scripts `typecheck`, `test`, `test:e2e`, `smoke`.
- Produces: CI job id `workers`, display name `Workers package`; release job id `workers`.

- [ ] **Step 1: Add the CI job** `workers` to `ci.yml`, on `ubuntu-latest`, using the same checkout, Rust toolchain and cargo cache actions and versions as the existing `test` job, plus `actions/setup-node` with `node-version-file: .tool-versions`. Steps, in order: `cargo build --workspace`; `npm ci`, `npm run typecheck`, `npm test`, `npm run test:e2e` in `packages/workers`; `cargo xtask pack-workers`; `npm run smoke -- <the tarball>`; and a final step that fails if `git status --porcelain` is non-empty.

- [ ] **Step 2: Add the release job** `workers` to `release.yaml`, outside the matrix, with `permissions: contents: write`. It repeats the existing "Check tag" logic to get `version` and `rc`, then:
  - on a tag build, fails with an `::error::` annotation unless `v<Cargo workspace version>` equals the tag's version (Review Focus 5);
  - runs `cargo xtask pack-workers --out-dir dist`;
  - on a tag build, uploads `dist/luchta-workers-*.tgz` with `softprops/action-gh-release` using the same version of the action, `draft: false` and the same `prerelease` expression as the archive step;
  - otherwise uploads it with `actions/upload-artifact` under the name `luchta-workers`.

- [ ] **Step 3: Require the job.** Add `- check-success=Workers package` to `merge_conditions` in `.mergify.yml`.

- [ ] **Step 4: Verify.** Both workflow files parse as YAML (`python3 -c "import yaml,sys; [yaml.safe_load(open(f)) for f in sys.argv[1:]]" .github/workflows/ci.yml .github/workflows/release.yaml`), and `actionlint` passes if it is installed. Run the CI job's commands locally, in order, from a clean tree; expected: all exit 0. Run the version comparison from Step 2 by hand with a deliberately wrong tag value; expected: non-zero exit.

- [ ] **Step 5: Commit:** "Build and publish the workers package in CI and releases".

---

### Task 6: Documentation and changeset

**Files:**
- Modify: `README.md`, `AGENTS.md`
- Create: `.changeset/typescript-workers-package.md`

- [ ] **Step 1: README.**
  - Replace the long "Example `luchta-config.ts`" code block (it starts near line 381) with a link to `examples/luchta-config.mts` and one sentence listing what its sections provide. Keep the short `#check-luchta-version` sketch and the per-field reference that follows the block.
  - Under "Workers", add "Writing a worker in TypeScript": the `package.json` install line from the design with the placeholder version written as `<version>` in both places; a minimal worker of about ten lines using `runWorkerMain`; the `Worker` and `JobContext` contract (what `run` may return, `purge`, `shutdown`, `maxConcurrency`, `ctx.report`, `ctx.subtasks`); the `sarif` and `testing` subpaths; and a note that the package must match the luchta binary's version.
  - Add a Renovate `customManagers` regex rule that bumps the version in the tarball URL from this repository's GitHub releases (datasource `github-releases`, package `dobesv/luchta`, extracting the version from tags shaped `luchta/v<version>`), with a sentence saying to group it with the `luchta` entry in `.tool-versions`. Validate the JSON with `python3 -m json.tool`.
  - Add `packages/workers` to "Crate Layout" and `cargo xtask pack-workers` to "Project Automation".

- [ ] **Step 2: AGENTS.md.** Add `packages/workers` to Project Structure with its commands (`npm run typecheck`, `npm test`, `npm run test:e2e`, `cargo xtask pack-workers`, `npm run smoke`); state that the package's tests are not part of `cargo nextest` and run in the `Workers package` job; state that a protocol change in `crates/luchta-worker` must update `packages/workers/src/runtime/protocol.ts` and the shared fixtures in the same change; state that `package.json` stays at `0.0.0` because `pack-workers` stamps the workspace version; add `Workers package` to the list of required checks in the Mergify paragraph.

- [ ] **Step 3: Changeset** `.changeset/typescript-workers-package.md` with front matter `luchta: minor`, a single-`#` heading, and two or three sentences for users: what the package is, how to install it, and where the example config is.

- [ ] **Step 4: Verify.** Every relative link added to the README resolves to a file in the tree. A case-insensitive search of `README.md`, `AGENTS.md`, `.changeset`, `examples` and `packages/workers` for the application's name and its CI system's name lists nothing added by this branch (compare with `git diff main --name-only`).

- [ ] **Step 5: Commit:** "Document the workers package and the example config".

---

### Task 7: Prove the app's switch locally (nothing is committed there)

**Files:** none in this repository. A throwaway worktree of the application's checkout.

- [ ] **Step 1:** Create a detached worktree of the app at `origin/master` outside its main checkout, and note its path.
- [ ] **Step 2:** In that worktree's `<the app's luchta package>/package.json`, add `"@dobesv/luchta-workers": "file:<absolute tarball path from Task 2>"` to `dependencies`, and run `yarn install`.
- [ ] **Step 3:** Delete `src/runtime` except `<the CI timing recorder>.ts`, delete `src/sarif`, and repoint every import of `../runtime/*` and `../sarif/*` (any depth) to `@dobesv/luchta-workers`, `@dobesv/luchta-workers/sarif` or `@dobesv/luchta-workers/testing`. `driveSubtaskWorker` becomes a named import.
- [ ] **Step 4:** Run `yarn workspace <the app's luchta package> build` (type-check) and `yarn workspace <the app's luchta package> test`. Expected: both pass. A failure caused by a name missing from the package's exports is a defect in Task 1: fix it there, re-pack, and repeat.
- [ ] **Step 5:** Run one real task through a TypeScript worker with the worktree's pinned luchta, for example `luchta run depcheck -p <the app's luchta package>`. Expected: exit 0. This also proves the package loads under Yarn PnP.
- [ ] **Step 6:** Record what ran and the results for the final report, then remove the worktree. Confirm `git -C <app checkout> status --short` is unchanged from before Step 1 and no branch was created.

If `yarn install` cannot reach the registry from the sandbox, stop this task, say exactly which steps did not run, and leave the decision to the maintainer. Do not substitute a weaker check and call it proven.

---

## After the last task

Delivery follows the `dobesv-dev-workflow` skills, not this plan: the full verification pipeline in `AGENTS.md` (`cargo build --workspace`, `cargo fmt --all`, clippy, `cargo nextest run --workspace`, the stress run, `cargo xtask quality`), independent review, knowledge reconciliation, squash, push, and a compare link. The squashed commit references issue #6.

The app's switch is a separate pull request in the private application after the first release that carries the tarball.

## Decisions and learnings

Written from the planning and implementation conversation, the branch's commits and diff, the per-task and whole-branch review reports, and the independent review. The application's name, paths and package names are replaced with generic descriptions throughout this plan and its design.

### Decisions

- **Ship compiled JavaScript and declarations, not TypeScript sources.** Shipping `.ts` and relying on Node's type stripping was considered, and a load hook that strips types was spiked and worked under Yarn PnP. The developer decided a build step is fine because releases are already built and packaged. Node refuses to strip types under `node_modules` on every version tried.
- **Config helpers ship as a copyable example, not as an installable dependency.** The developer decided. A config script runs under plain `node` before dependencies are installed, so it cannot import an installed package.
- **Distribute as a tarball attached to each GitHub Release, installed by URL.** Publishing to the npm registry was the alternative. The developer chose the tarball "for now"; the registry stays open for later.
- **Name the package `@dobesv/luchta-workers`.** The `@luchta` scope was considered; the developer does not control it.
- **One version: the Cargo workspace version.** `package.json` stays at `0.0.0` in git and `cargo xtask pack-workers` stamps the version into a staged copy. The agent proposed it in the design and the developer approved; it keeps `knope.toml` unchanged.
- **Move three protocol fields into the TypeScript types during the move** (`inputs` and `outputs` on the run request, `toolVersion` on the modify decision). A design reviewer found the TypeScript mirror had drifted from the Rust protocol; the agent added them as optional fields.
- **Leave locating an installed worker's entry file from the config to the next project.** A design reviewer pointed out it cannot be done before dependencies are installed. Deferred by the agent with the developer's approval of the design.
- **The example's `#yarn-install` task has no `cache`,** unlike the application's config. The implementing agent chose this so a shared-cache hit can never skip an install; a reviewer confirmed dependents still see a recorded output hash. The cost is that `yarn install` runs on every build.
- **The Renovate note tells readers to check whether the lockfile was updated and what to do if not,** instead of saying Renovate never updates it. A reviewer asked for the stronger statement; the implementing agent showed from Renovate's source that Yarn's lockfile is regenerated by a separate step even after a regex-manager edit, and the agent ruled for the neutral wording.
- **The release job that attaches the tarball waits for the platform builds and fails unless the release already holds a platform binary.** The whole-branch reviewer found the job as planned would finish first and create a release with no binaries, which `scripts/install.sh` would then pick as the latest. The agent added the ordering and the guard.
- **The tag-versus-Cargo version check moved from workflow shell into `cargo xtask pack-workers --expect-version`.** The whole-branch reviewer noted the shell version had no automated test. Decided by the agent so the check has unit tests.
- **The test asserting the example carries no application names was deleted.** The plan asked for it, but a guard has to name what it guards against, which broke the plan's own rule that no such names appear in new files. Decided by the agent on the whole-branch reviewer's finding.
- **The README's sentence about an omitted `command` was corrected in this change** although it predates it, because the new example beside it says the opposite. Decided by the agent after the reviewer confirmed the old sentence against the code.
- **Deferred: the test runner worker (jest and node:test), then the eslint and clean workers,** each as its own project. Decided with the developer during planning.
- **Deferred: switching the application to the package.** It needs a release that carries the tarball first. It was proven locally in a throwaway worktree: type-check, the package's tests and a real `luchta run` under Yarn PnP all passed with no change to the package.

### Learnings

- Node's refusal to strip types depends on the file's location, not the Node version: it applies to anything under `node_modules`, including a package inside Yarn PnP's cache zip.
- `tsc` with `rewriteRelativeImportExtensions` rewrites `.ts` specifiers in emitted JavaScript but not in declaration files. TypeScript 5.0 or later resolves those, so the README states that floor.
- A package with only an `exports` map needs the consumer's `moduleResolution` to be `node16`, `nodenext` or `bundler`; `node10` resolution cannot find it.
- Knope only pushes the tag. The GitHub Release is created by whichever release job publishes first, so a fast job added to the release workflow changes what `releases/latest` points at while the cross builds run.
- A step with an explicit `shell: bash` runs with `pipefail`, so `cargo xtask pack-workers | tee log` still fails the step when packing fails. The independent review flagged this as a masked failure; it is not.
- A worker's task `env` is not applied to the worker's own `process.env`, and `ctx.spawn` passes only what the caller gives it. A worker has to pass `env` from `targetFromRequest(req)` to the programs it starts, or they run without values luchta has hashed into the cache key.
- `luchta check` did not finish within 60 seconds when the program behind `luchta-yarn-filter` was missing. Reading the code suggests the filter cannot exit while luchta holds its stdin open, because its `main` drops the tokio runtime while a blocking stdin read is pending. Not confirmed and not fixed here; it needs its own issue.
- The workflows could only be parsed and dry-run locally. Their first real run is on the pull request (CI) and on the first tag (release); a manual run of the Release workflow on the branch exercises everything except the tag check and the publish step.
- Renovate's `asdf` manager does not know a `luchta` entry in `.tool-versions`, so grouping the tarball bump with the binary's bump needs a second custom manager. The rules were written from Renovate's documentation and tested as regexes, not run in Renovate.
