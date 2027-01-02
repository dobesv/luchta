# Luchta

Luchta is a Rust-based alternative to Microsoft's Lage build system, specifically designed for JavaScript/TypeScript (yarn) monorepos. The project is named after Luchta, the Irish god of woodwork, reflecting its role in crafting and assembling complex software projects.

**Status:** Early-stage / Work-in-Progress (WIP).

## Overview

Luchta optimizes monorepo workflows by:
- Discovering yarn workspace packages.
- Building a **Package Graph** for dependency topology.
- Constructing a **Task Graph** (e.g., `ui#build`) for granular execution.
- Executing tasks in topological order with **weight-based concurrency** to manage resources like RAM.

## Installation

### ASDF

You can use `asdf` to install luchta binaries:

```
asdf plugin add luchta https://github.com/dobesv/asdf-plugins.git
asdf set luchta latest
asdf install
```

### Install script

For a fast, automated installation, use the standalone installer scripts. They detect your OS and architecture, download the latest release, and extract all available binaries to `~/.luchta/bin` (on Unix) or `%USERPROFILE%\.luchta\bin` (on Windows).

**Unix / macOS (recommended: download, inspect, run):**
```bash
curl -fsSLO https://raw.githubusercontent.com/dobesv/luchta/main/scripts/install.sh
less install.sh   # review
bash install.sh
```

**Windows PowerShell (recommended: download, inspect, run):**
```powershell
Invoke-WebRequest https://raw.githubusercontent.com/dobesv/luchta/main/scripts/install.ps1 -OutFile install.ps1
notepad .\install.ps1   # review
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

**Convenience option (pin to a release tag):**

Replace `<version>` with a released version whose tag includes these installer
scripts (available from the first release cut after they land, e.g. `0.1.14`):
```bash
curl -fsSL https://raw.githubusercontent.com/dobesv/luchta/luchta/v<version>/scripts/install.sh | bash
```

```powershell
irm https://raw.githubusercontent.com/dobesv/luchta/luchta/v<version>/scripts/install.ps1 | iex
```

**Security note:** Piping a script straight into a shell executes whatever bytes are served at that URL. For safest use, download the script, inspect it, and run it locally. For reproducible automation, replace `main` with a pinned release tag that includes these scripts (e.g. `luchta/v0.1.14`).

After installation, add the install directory to your `PATH` if the script tells you it is missing.

Luchta discovers workers (like `luchta-tsc-worker`, `luchta-yarn-worker`, etc.) via your `PATH`. Because the installer bundles all workers in the same directory as the `luchta` binary, adding that directory to your `PATH` ensures all workers are automatically resolved without additional configuration.

### Manual download

If you prefer to install manually, download the appropriate archive for your platform from the [GitHub Releases](https://github.com/dobesv/luchta/releases) page.

1. Extract the archive (e.g., `luchta-v<version>-x86_64-unknown-linux-musl.tar.gz`).
2. Move the extracted binaries to a directory of your choice.
3. Add that directory to your `PATH`.

**Note:** The archive contains the `luchta` binary along with all standard worker binaries. They should be kept together in the same directory to ensure they are correctly resolved at runtime.

### From source

To build and install Luchta from source, you will need the Rust toolchain (workspace MSRV is 1.100) and Go 1.26+ (for the TypeScript worker).

```bash
# Ensure submodules are initialized
git submodule update --init
# Build and install all binaries to your cargo bin directory
cargo xtask install
```

See the [Project Automation (xtask)](#project-automation-xtask) section for more details on building the Go-based workers.

## Crate Layout

The project is organized into a multi-crate Cargo workspace under `crates/`:

- `luchta-types`: Shared types such as `PackageName`, `TaskId`, and `TaskDefinition`.
- `luchta-lockfiles`: `Lockfile` trait abstraction and Yarn v1 / Yarn Berry implementations.
- `luchta-workspace`: Workspace discovery and Package Graph construction.
- `luchta-engine`: Task Graph construction and the weighted task executor.
- `luchta-cli`: Entry point, `clap` CLI, and executable config script loading.

`packages/workers` is an npm package, not a crate: the TypeScript runtime for
writing workers, published as `@dobesv/luchta-workers`. See
[Writing a worker in TypeScript](#writing-a-worker-in-typescript).

Project automation lives in the `xtask/` crate (the standard Rust `xtask`
pattern), invoked via the `cargo xtask` alias.

## Development

### Building and Testing

To build the entire workspace:
```bash
cargo build --workspace
```

Tests run via [cargo-nextest](https://nexte.st/). Install it once with
`cargo install cargo-nextest --locked`, then:
```bash
cargo nextest run --workspace
```

It is recommended to run the suite **5 times** to catch flaky tests before
opening a PR:
```bash
cargo nextest run --workspace --stress-count=5
```

To build and run the CLI:
```bash
cargo build -p luchta-cli
./target/debug/luchta --help
```

### Project Automation (`xtask`)

Repetitive project tasks live in the `xtask` crate, run through the
`cargo xtask` alias. To install all workspace binary crates in one step:
```bash
cargo xtask install          # Install all workspace binary crates (including the Go worker)
cargo xtask build-worker     # Build the TypeScript Go worker standalone (requires Go 1.26+)
cargo xtask pack-workers     # Build and pack the @dobesv/luchta-workers npm tarball (requires Node and npm)
cargo xtask quality          # Fail on rustqual findings a change adds or makes worse
cargo xtask rustqual <path>  # Run the pinned rustqual with the workspace's settings
```
`install` discovers every workspace member with a binary target via `cargo
metadata` and runs `cargo install --path` for each, so it stays correct as
crates are added. `install` also builds the Go worker for the host and
places `luchta-tsc-worker` in the cargo bin directory alongside the Rust
binaries, so it requires Go 1.26+ and an initialized `vendor/typescript`
submodule (`git submodule update --init`).

`pack-workers` builds `packages/workers` and writes
`luchta-workers-v<version>.tgz`, stamped with the Cargo workspace version, to
`target/workers`. `--out-dir <dir>` changes the directory. It runs `npm ci`
first, which needs access to the npm registry. `--expect-version <version>`,
which the release workflow passes, makes it fail before building unless the
workspace has that version; a leading `v` is ignored.

#### Building the TypeScript Worker

The TypeScript worker (`luchta-tsc-worker`) is written in Go and is built using `xtask`.

1. **Prerequisites:** Install [Go 1.26+](https://go.dev/doc/install) and ensure git submodules are initialized:
   ```bash
   git submodule update --init
   ```
2. **Build:**
   ```bash
   cargo xtask build-worker --target <rust-triple>
   ```
   Optional: `--out-dir <dir>` overrides the default output directory.
3. **Output:** The binary is placed at `target/<triple>/release/luchta-tsc-worker` (or `.exe` on Windows).

#### Patch Maintenance

The worker uses a vendored `vendor/typescript` (git submodule) tracking
[`microsoft/TypeScript`](https://github.com/microsoft/TypeScript). The
previous upstream, `microsoft/typescript-go`, is **archived** — it was the
staging repo for the TypeScript 7.0 native port, and that port is complete —
so there is no going back to it.

Two patches apply in sequence on top of the pinned commit, and they have
different maintenance stories:

- **`patches/upstream-pnp.patch`** — Yarn PnP support, lifted mechanically
  from upstream pull request
  [microsoft/TypeScript#63919](https://github.com/microsoft/TypeScript/pull/63919).
  **This file is generated and must never be hand-edited.** If it needs to
  change, the change belongs either in `patches/luchta.patch` or upstream in
  the PR itself. Regenerate it with:
  ```bash
  scripts/refresh-upstream-pnp-patch.sh
  ```
  The script derives the base commit itself (see below), refuses to run
  against a dirty `vendor/typescript` worktree, and verifies the regenerated
  patch applies with zero conflicts — at the base commit it was just diffed
  from — before leaving it in place; a failed run leaves the checked-in
  patch untouched. That check catches a malformed diff, not drift between
  the base and `vendor/typescript`'s current pin — see below for how those
  two relate.
- **`patches/luchta.patch`** — everything that is actually ours: the
  `luchta-tsc-worker` binary and its `internal/luchta/` package, a small
  manifest-caching layer on top of the PnP support (`InitPnpApiCached` and
  friends, since the worker is long-lived and re-parsing `.pnp.cjs` on every
  compile is waste), and a handful of small upstream-file edits. This one is
  hand-maintained; edit it directly when Luchta's own code needs to change.
  To edit the Go worker code and regenerate the patch, run from the repo root:
  ```bash
  # Commit upstream-pnp on the pinned base so it becomes the diff baseline.
  git -C vendor/typescript checkout --detach e26b8d24bee09bf66d59941912166c5aa7975d20
  git -C vendor/typescript apply ../../patches/upstream-pnp.patch
  git -C vendor/typescript add -A
  git -C vendor/typescript -c user.email=x -c user.name=x commit -qm base
  git -C vendor/typescript apply ../../patches/luchta.patch
  # Edit files under vendor/typescript, then stage and regenerate:
  git -C vendor/typescript add -A
  git -C vendor/typescript -c core.abbrev=10 diff --cached --binary > patches/luchta.patch
  ```
  The `core.abbrev=10` is load-bearing: it reproduces the checked-in patch's
  10-character blob hashes in `index` lines. Using the default abbreviation
  (typically 7 characters) would churn every `index` header even with no
  actual content changes. The redirect path is repo-root-relative because the
  shell (not `git -C`) resolves it.

Apply them **in order** — `upstream-pnp.patch` first, then `luchta.patch` —
exactly as `cargo xtask build-worker` does:
```bash
git -C vendor/typescript apply ../../patches/upstream-pnp.patch
git -C vendor/typescript apply ../../patches/luchta.patch
```

**The base commit is not `main`'s tip.** `vendor/typescript` is pinned to the
merge-base of `microsoft/TypeScript` `main` and PR #63919 — i.e. the commit
the PR actually targets, currently `e26b8d24bee09bf66d59941912166c5aa7975d20`.
At `main`'s tip, applying the PR needs three-way conflict resolution on four
files that upstream and the PR both touched since that merge-base; those
resolutions would end up baked into `patches/luchta.patch`, which is exactly
the coupling this two-patch split exists to avoid. Pinning to the merge-base
keeps `upstream-pnp.patch` a clean, mechanical diff. This also gives the pin a
*rule* instead of a judgment call: the base is always whatever #63919
currently targets, and `scripts/refresh-upstream-pnp-patch.sh` derives it
fresh each run rather than trusting a hard-coded value. Moving the pin itself
(after refreshing the patch) is a deliberate step — see the script's output
for the exact commands — because it can change what `patches/luchta.patch`
needs to apply on top of.

**Do not expect PR #63919 to merge soon.** It is CI-green but blocked on
process, not code: it is filed against issue
[microsoft/TypeScript#63769](https://github.com/microsoft/TypeScript/issues/63769)
("Yarn PnP", open since March 2025), and the TypeScript team has not accepted
that issue. If it ever merges, `upstream-pnp.patch` simply disappears and
`luchta.patch` no longer needs to name it as a prerequisite.

**Important:**
- The repository uses `core.autocrlf=input`. `.gitattributes` marks both
  `patches/upstream-pnp.patch` and `patches/luchta.patch` `-text` to ensure
  CRLF line endings survive checkout. Maintainers MUST preserve this
  attribute on any new patch file — staging one without it silently corrupts
  the file through CRLF normalisation.
- A scheduled workflow (`patch-drift.yaml`) applies both patches in sequence
  and opens a maintenance issue naming whichever one no longer applies.
- **`git apply` succeeding does not mean a patch is still correct.** The PnP
  threading passes a `PnpApi()` accessor through the host interfaces
  (`module.ResolutionHost`, `compiler.CompilerHost`, `tsc.System` and others).
  A call site upstream *adds* produces no conflict — it simply compiles with a
  missing argument and quietly builds a host with no PnP support on that path.
  Only an incidental change to a constructor's arity has ever caught this in
  practice. That threading now lives in `upstream-pnp.patch` rather than in
  ours, which is the main reason that file is regenerated and never
  hand-edited: resolving a conflict there by hand reintroduces exactly this
  hazard. If you ever must, grep for new call sites of `NewCompilerHost` /
  `NewCachedFSCompilerHost` / `createCompilerHost` and check each passes the
  PnP argument — do not rely on conflicts alone.
- The vendored Go test suite compiles and runs at the pinned commit: 65
  packages pass. `internal/astnav` fails because its node helper needs
  `npm ci` inside the submodule, which the worker build does not require.
  (This is an improvement on the archived typescript-go pins, where the suite
  did not compile at all and no automated gate was available.)

### Verification

`cargo nextest run --workspace` is canonical test command for this workspace. Some tests call `require_nextest()` because they touch process-global state like cwd or real environment variables and rely on nextest's per-test process isolation. Plain `cargo test` will make those tests panic with guidance instead of failing nondeterministically.

Nextest also wraps each test in a hermetic environment. Ambient Luchta settings
such as `LUCHTA_SHARED_CACHE` are removed so a developer's shell or CI runner
cannot silently change test behavior. The wrapper preserves only process
essentials, Cargo/nextest metadata and binary paths, dynamic-loader and coverage
settings, and the intentional `LUCHTA_TEST_RCLONE` opt-in used by the remote
cache suite.

Before committing, run full pipeline (see `AGENTS.md` for details):

```bash
cargo build --workspace
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace --stress-count=5
cargo xtask quality    # rustqual: no new or worse findings
```

`cargo xtask quality` runs [rustqual](https://github.com/SaschaOnTour/rustqual)
on the change and on its merge base with `origin/HEAD`, and fails on any
finding the change adds or makes worse. Existing findings don't count against
a change. rustqual is pinned in `xtask/rustqual` and built on first use, and
its settings are in `rustqual.toml`. See `AGENTS.md` for how to read and
suppress findings.

### Releasing

Releases are managed by [knope](https://knope.tech/) and driven by changeset
files in `.changeset/`. Add a changeset for every user-visible change.

The front-matter key is always `luchta` — the whole workspace shares one
version (`version.workspace = true`), so individual crate names are not valid
keys and will cause `knope release` to error. The bump level determines the
section in `CHANGELOG.md`:
- `patch` → **Fixes**
- `minor` → **Features**
- `major` → **Breaking Changes**

#### Format

**Simple:**
```markdown
---
luchta: patch
---
Fix oxfmt output truncation when buffer is full.
```

**Multi-line:**
```markdown
---
luchta: minor
---
# Support for custom build targets

Allow users to specify `--target` in the configuration file.
```

> [!IMPORTANT]
> When using a header, use a single `#`. Knope automatically re-levels it for
> the changelog. Do not use `####`.

To cut a release, run the **Prepare Release** GitHub Action (or `knope release`
locally); knope bumps the version, updates `CHANGELOG.md`, and pushes a
`luchta/v<version>` tag. The tag push triggers the **Release** workflow, which
cross-builds platform binaries for Linux, macOS, and Windows and attaches the
archives to the GitHub Release. It also attaches the `@dobesv/luchta-workers`
tarball. The Release workflow can also be run on demand (`workflow_dispatch`) to
build the binaries and the tarball without cutting a version.

## Usage Sketch

Luchta is configured via an executable script at the workspace root matching `luchta-config.*` (e.g., `.ts`, `.js`, `.sh`, `.py`). 

The script **must** have a shebang line and print its configuration to `stdout` as a JSON object with `camelCase` fields. Luchta executes the script directly and parses this JSON to load the pipeline definition. It sets `LUCHTA_VERSION` to its own version in the config script's environment, overriding any inherited value.

To keep builds reproducible, pin `luchta` in the workspace-root `.tool-versions` file (for example, `luchta 0.3.8`). For tasks that require strict version equality, such as bundled formatters and linters, attach an uncached prerequisite:

```typescript
const config = {
  workers: {
    bash: { command: "luchta-bash-worker" },
    oxfmt: { command: "luchta-oxfmt-worker" },
    oxlint: { command: "luchta-oxlint-worker" },
  },
  tasks: {
    "#check-luchta-version": {
      worker: "bash",
      command: 'grep -Fx -- "luchta $LUCHTA_VERSION" .tool-versions',
      env: { LUCHTA_VERSION: { value: process.env.LUCHTA_VERSION } },
    },
    format: {
      worker: "oxfmt",
      tools: ["luchta"],
      dependsOn: ["#check-luchta-version"],
      cache: {},
    },
    lint: {
      worker: "oxlint",
      tools: ["luchta"],
      dependsOn: ["#check-luchta-version"],
      cache: {},
    },
  },
};

console.log(JSON.stringify(config));
```

`grep -Fx` requires an exact canonical line: `luchta 0.3.8` matches, while `luchta 0.3.80` does not. Keep that line free of inline comments, extra whitespace, or fallback versions. Capturing the injected `LUCHTA_VERSION` in `env.value` preserves the identity of the binary that loaded the config.

The prerequisite omits `cache` so every protected run checks the pin, even after a successful cached run. It omits `inputs` so it remains runnable as a top-level prerequisite under `--since`.

A mismatch fails the prerequisite and blocks its dependents; graph queries such as `luchta list` and unrelated build tasks remain available. This lets CI use a newer binary to build baseline screenshots from an older revision. Avoid aborting config evaluation on a mismatch: that blocks every command that loads the config. Older revisions with an eager assertion retain that behavior until their baseline includes the updated config.

For a complete config to copy from, see [`examples/luchta-config.mts`](examples/luchta-config.mts). Its sections cover the TypeScript types for the config along with an input/output pattern reference, passing environment variables and `.env` values to tasks (`propagateEnv`), finding files by name (`findFiles`), starting a worker written in TypeScript (`workerCommand`), making tasks wait for `#yarn-install`, the `#check-luchta-version` task above, and a config that uses all of them.

The top-level `tasks` map defines the pipeline. Each task may set:
- `dependsOn`: dependency list (see syntax below).
- `weight`: relative cost for the weighted scheduler (defaults to `1`).
- `command`: explicit command line for the task's `worker` to run. When omitted,
  the worker is given the task name. A `command` without a `worker` is a
  configuration error.
- `worker`: name of a long-lived worker (from the `workers` map) that should
  execute this task. The named worker **must** be defined or the run fails.
- `cache`: opt-in build cache. Provide an object (e.g. `cache: {}`) to enable change-detection skips for successful prior runs; omit the field to disable. Set the `nonce` field (e.g. `cache: { nonce: "v1" }`) to force-bust this task's cache. See [Cache Nonce](#cache-nonce-force-busting-stale-cache) for details.
- `inputs`: relative input paths/globs, including `!` exclusions. Glob patterns are resolved against the git-tracked file listing, so `.gitignore` is respected; literal (non-glob) paths are hashed directly and are included even when git-ignored. See [Input Pattern Prefixes](#input-pattern-prefixes) and [Glob Syntax](#glob-syntax).
- `tools`: exact names of entries in the workspace-root `.tool-versions`, e.g. `tools: ["luchta", "nodejs"]`. Defaults to `[]`. Like `dependencies`, this is version-based, not a file-content input. Under `--since`, changed versions select the declaring task's package (and its transitive dependents), or the declaring top-level task. This field doesn't replace `dependencies` or change cache hashing. A missing entry warns once per name and doesn't fail the run.
- `outputs`: relative output paths/globs, including `!` exclusions. These are checked on disk, so missing/deleted outputs invalidate cache entries even if ignored by git. See [Glob Syntax](#glob-syntax).
- `dependencies`: optional filter selecting which dependencies' resolved versions and workspace manifests feed the task's cache hash. Reuses the [Input Pattern Prefixes](#input-pattern-prefixes) grammar (`^`, `^^`, `pkg#`, `#`, globs). Its globs match dependency **names**, so they follow [Name globs](#name-globs-are-different).
    - **Default:** `["**/*"]` (conservative; includes all direct dependencies and their closures).
    - **Semantic difference:** `dependencies` selects package manifests and resolved versions (not arbitrary files), `dependsOn` selects task outputs, and `inputs` selects files.
    - **Workspace and external closures:** Each selected external dependency contributes its transitive `yarn.lock` closure, with a few [untracked path dependencies](#untracked-path-dependencies). Each selected workspace dependency contributes its entry-point and resolution `package.json` fields (ignoring `version`, `scripts`, `description`, and unlisted fields), its external dependencies including `devDependencies` (by declared range for peers and for anything `yarn.lock` has no entry for), and the same recursively for every workspace package it depends on. See [`dependencies` Filtering and Recipes](#dependencies-filtering-and-recipes).
- `env`: environment variables for the task. See [Environment Variables](#environment-variables) for details on scopes and resolution modes.

### Input Pattern Prefixes

`inputs`, including the ones a worker reports, support package/root prefixes in addition to bare package-relative paths:

| Prefix | Resolves against | Semantics |
| --- | --- | --- |
| `#path` | repo root | literal → absent if missing; glob → wildcard |
| `@scope/pkg#path` / `pkg#path` | named package | literal → absent if missing; glob → wildcard |
| `^path` | direct upstream packages | always wildcard; never errors on no match |
| `^^path` | transitive upstream packages | always wildcard; never errors on no match |
| bare `path` | own package | literal → absent if missing; glob → wildcard |
| `!path` | every base above | global exclusion filter; takes no prefix |

Notes:
- `^` and `^^` are wildcard-only even when the suffix looks like a literal path.
- A `!` negation is not a prefix form: it filters everything the other patterns resolved, from every base dir. See [Negation](#negation).
- Inter-package `outputs` are not supported; prefixes apply to cache inputs only.
- Cross-package glob inputs obey the target package's `.gitignore` / git-tracked file view because resolution happens relative to each target base directory (literal paths are still taken as-is).
- Missing named packages or path escapes fail hard. Paths that a worker adds to a task's `inputs` are [mapped or dropped](#worker-reported-inputs) instead.

### Glob Syntax

Luchta has two families of glob. **Path globs** match files: `inputs`, `outputs`, `cacheFiles`, the `workspaces` globs in the root `package.json`, watch patterns, and `luchta-file-exists-filter`. **Name globs** match package and task names: `-p`, task arguments, and the `dependencies` filter. They share a grammar, but differ in how `*` treats `/` and in whether `!` negates. Path globs are described first; see [Name globs](#name-globs-are-different) for the differences.

Path globs are compiled by [`globset`](https://docs.rs/globset) with `literal_separator` enabled, matching what `.gitignore`, Turborepo, and lage all do. Patterns are matched against paths relative to a base directory (the package directory, or the repo root for `#`-prefixed patterns), always written with `/` separators.

| Pattern | Matches |
| --- | --- |
| `*` | zero or more characters **within one directory level** |
| `?` | exactly one character, never `/` |
| `**` | zero or more directories, as a leading `**/`, a trailing `/**`, a middle `/**/`, or the whole pattern `**` |
| `{a,b}` | `a` or `b`, where each branch is itself a glob |
| `[ab]`, `[a-z]` | one character from the set |
| `[!ab]` | one character not in the set |
| `!pattern` | **excludes** everything matching `pattern` (see below) |
| `[*]`, `\*` | the literal metacharacter |

Recursion is explicit: `src/*.ts` matches `src/a.ts` but not `src/deep/a.ts`, and you need `src/**/*.ts` for the latter. Patterns are anchored at the base directory, so a bare `*.ts` matches only top-level files — unlike `.gitignore`, where a slash-free pattern matches at any depth.

#### Negation

A pattern starting with `!` removes files instead of adding them:

```js
inputs: ["src/**", "!src/**/*.test.ts"],
outputs: ["dist/**", "!dist/**/*.map"],
```

Rules:

- **Negations always win, and order does not matter.** A file is selected when at least one normal pattern matches it and no negation does. This differs from `.gitignore`, where the last matching line wins and a later rule can re-include something excluded earlier.
- **A negation is a global filter across every base directory.** In a task's `inputs`, one `!**/*.test.ts` applies to files resolved from your own package, from `#` root patterns, and from every `^` / `^^` upstream package, each matched relative to its own base. It does not fan out into one exclusion per package.
- **Negations carry no package prefix.** `!shared#**` is not "exclude from the `shared` package" — the `shared#` is just part of the pattern text. Write the path shape you want to exclude.
- **Negation applies to literal paths too.** Listing `src/secret.ts` and `!src/secret.ts` together yields nothing.
- **A negation alone selects nothing.** There is no implicit "everything" to subtract from.
- To match a file whose name really starts with `!`, escape it: `\!important.txt`.

#### Details worth knowing

- **Alternates are comma-separated, not pipe-separated.** `{a,b}` works; `{a|b}` is not an alternate at all, it matches the literal text `a|b`. An empty branch (`{a,}`) is dropped rather than matching the empty string. Nesting braces is not supported by globset — avoid it even where it appears to work.
- **Dotfiles are not special.** `*` matches `.env`, unlike most shells.
- **Matching is case-sensitive**, on every platform.
- **A misplaced double-star is not an error.** `a**b` is accepted and behaves like `a*b`. An unclosed `{` or `[` *is* a hard error and fails the run.
- **Escaping works the same on every platform.** `\*`, `\!`, and the character-class form `[*]` all work on Windows too, because luchta forces globset's `backslash_escape` on for path globs. Name globs keep the default, where backslash escapes are Unix-only.

Whether a pattern counts as a glob at all is decided by a plain scan for `*`, `?`, `[`, or `{`. That distinction drives `.gitignore` handling for `inputs`: globs resolve against the git-tracked file listing, literals are hashed as given. See [Build Cache](#build-cache).

#### Name globs are different

`-p` package filters, task-name arguments, and the `dependencies` filter match package and task **names**, not paths, and are compiled with globset's *default* options. The pattern table above still applies — `{a,b}`, `[ab]`, case sensitivity, and the `{a|b}` trap are all the same — but three things differ:

- **`*` and `?` cross `/`.** That is deliberate: `@scope/pkg` contains a slash, so `-p '*'` still matches scoped packages and `-p '@repo/*'` matches every package in a scope. The "recursion is explicit" rule above is about path globs only.
- **`!` is not negation.** `-p '!@repo/app'` is not an error — it compiles to a pattern matching a package literally *named* `!@repo/app`, so it silently selects nothing. To narrow a run, list the packages you want.
- **Backslash escapes are Unix-only.** Name globs do not force `backslash_escape`, so globset disables it on Windows where `\` is a path separator. Use the character-class form (`[*]`) if a pattern must be portable.

`**` rarely adds anything to a name glob, since `*` already crosses `/`: `**/*` and `*` select the same names. It differs only beside a slash, where it makes that slash optional — `**/pkg` matches a bare `pkg` while `*/pkg` does not.

#### Two exceptions

- `.oxfmtrc` patterns read by the oxfmt worker (`ignorePatterns`, and `files` / `excludeFiles` inside `overrides`) use full **gitignore** semantics via the `ignore` crate: `!` negates with last-match-wins, a leading `/` anchors to the directory holding the config file, a trailing `/` matches directories only, and a slash-free pattern matches at any depth.
- The ast-grep worker's `languageGlobs` keep globset's defaults, so `*.vue` there matches at any depth, mirroring ast-grep upstream.

### Task Key Formats

The `tasks` map defines how tasks are applied across the workspace:

- `task` (e.g., `build`): Default definition for all non-top-level packages. Does **not** apply to the workspace root.
- `pkg#task` (e.g., `web#build`): Specific definition for package `pkg`.
- `#task` (e.g., `#build`): A top-level task that runs at the workspace root. Only `#`-prefixed keys run at the top level.

### Running Tasks

- `luchta run build`: Runs package `build` tasks. Top-level tasks are never included.
- `luchta run -T build` (or `--top-level`): Runs the top-level `#build` task.
- `luchta run -p <PATTERN> build`: Selects tasks by package **name** (not path). Supports glob wildcards (e.g. `@repo/*`, `pkg-*`). Repeatable.
- `luchta run --since <GIT_REF> build`: Restricts goal tasks to packages changed since `GIT_REF`, plus their transitive dependents, including changes matched by declared `inputs` or `tools`.
- `luchta run 'test*'`: Task arguments also support glob wildcards (e.g. `test:*`, `build*`). Package and task patterns match **names**, so they follow [Name globs](#name-globs-are-different), not the path-glob rules used by `inputs` and `outputs`.
- `luchta run -T -p app build`: Runs both `@repo/app#build` and the top-level `#build` task (`-T` is additive to `-p`).
- `luchta run --continue build`: Keep building after a failure — independent tasks still run; only the failed task's transitive dependents are skipped. Exits non-zero if anything failed.

Luchta uses a **Goal-not-filter** selection model. Filters select the entry-point goals you want to reach; transitive prerequisites of those goals always run, even if they live in packages or have task names that do not match the filter. Luchta ensures everything needed for your targets is built.

`--since <GIT_REF>` checks for package-folder changes from committed history (`GIT_REF..HEAD`), staged changes, unstaged changes, and untracked files that are not gitignored. A package also counts as changed when its dependency closure changes between the base ref's tree and the working tree — either because `yarn.lock` changes the resolved version, resolution, or checksum of an external dependency (including `devDependencies`), or because a workspace dependency (including `optionalDependencies` and workspace-bound `peerDependencies`) changes a built-in manifest field such as `exports` or `types`, with or without `yarn.lock`. Unlisted fields such as `version`, `scripts`, and `description` do not change the closure (though editing a dependency's manifest still selects that dependency by path and its graph dependents). Each side's closure uses that side's own workspace list, package manifests and root `resolutions`, so a package also counts as changed when a dependency switches between the registry and a workspace, or from one workspace to another (for example through a new `resolutions` entry or `npm:` alias), even if `yarn.lock` agrees; that includes two dependencies swapping which workspaces they resolve to. A package that's new to the workspace in the working tree is always selected, including a tracked package that joins only because the root `workspaces` field changed. An unreadable or unparseable lockfile at the base ref or in the working tree, or a base-ref workspace manifest that can't be read or parsed (including a base ref with no root `package.json` or no `workspaces` field), selects all non-root packages; base-ref manifests are read even when the base ref has no `yarn.lock`. So does a symlinked `package.json` or a git submodule at the base ref where a workspace glob could match it or a directory inside it, since the base tree doesn't hold those packages. A submodule is only skipped when `!` negations exclude it and everything below it (such as `!vendor/**`), and any workspace glob with a `[...]` character class is assumed to reach every submodule. When the base-ref workspace is the cause, a warning on stderr says why. The affected set is `changed packages ∪ transitive dependents`, then normal dependency expansion still runs prerequisites needed by those goals. If no packages are affected, `luchta run` exits 0 immediately and prints that nothing will run — **unless** top-level mode (`-T`) is requested.

Changed files outside every workspace package are matched against each task's declared `inputs` (with the same pattern grammar and `!` negations the build cache uses): a match on a package task's inputs marks that package (and its dependents) affected, so root files like `#tsconfig.base.json` now invalidate the tasks that declare them. A match on a top-level `#task`'s inputs marks that task affected. Consequently, a top-level task that declares `inputs` is filtered by `--since` like package tasks — it runs only when one of its inputs or declared tool versions changed — while a top-level task without declared inputs keeps the historic bypass and always runs under `-T`, regardless of whether the affected set is empty or non-empty. A top-level task whose inputs expand to no positive include — only `!` negations, or `^`/`^^` patterns when the workspace root has no upstream packages — also keeps the bypass; when the root `package.json` is a named package with workspace dependencies, `^`/`^^` inputs do resolve and the task is filtered normally. Root edits that match no declared input anywhere (e.g. an undeclared `README.md`) remain a clean no-op.

When any task declares a non-empty `tools` list, `--since` also compares the workspace-root `.tool-versions` at `GIT_REF` with the working-tree file. With no tool declarations, `--since` skips these reads and doesn't validate the file for tool-version selection. If any entry named by a task's `tools` list changes, that task's package and its transitive dependents are selected. All tasks in those packages pass the `--since` filter, including siblings that don't declare `tools`; cache checks still apply. A declaring top-level task is selected directly. `luchta list --since` uses the same selection. Versions are opaque tokens: changing any fallback version or their order, adding an entry, or removing one counts as a change. Comments, whitespace, and a leading UTF-8 BOM don't. For duplicate tool names, the first entry wins; later entries are ignored. An absent file is an empty entry map. When the comparison is enabled, existing files on both sides must be regular UTF-8 files; symlinks, directories, and non-UTF-8 content are errors naming the path. A declared name missing from the working-tree file warns once per name without failing the command.

To re-select formatters, linters, transforms, or tsc tasks when upgrading bundled workers, pin the release in the workspace-root `.tool-versions`:

```text
luchta 0.3.8
```

Then opt those tasks into version-based selection in `luchta-config.*` and attach the uncached `#check-luchta-version` prerequisite from the [Usage Sketch](#usage-sketch):

```ts
tasks: {
  format: {
    worker: "oxfmt",
    tools: ["luchta"],
    dependsOn: ["#check-luchta-version"],
    cache: {},
  },
  lint: {
    worker: "oxlint",
    tools: ["luchta"],
    dependsOn: ["#check-luchta-version"],
    cache: {},
  },
}
```

A `luchta 0.3.7` → `luchta 0.3.8` bump now selects their packages under `luchta run format lint --since main`, even with no source changes. `tools` controls `--since` selection, while the prerequisite enforces the running version only when protected tasks execute. Keep the prerequisite free of `cache` and `inputs` so a previous success cannot hide a mismatch and `--since` can still run it. Graph queries and unrelated tasks can run with a different pin.

`tools` doesn't add `.tool-versions` to cache hashes; worker-reported tool versions already invalidate cached results once tasks are selected. If a worker does not report `tool_version`, `--since` selects the task but its cache key is unchanged, so a cache-enabled task can reuse old outputs. To bust the cache reliably, read the pinned version from `.tool-versions` in the config script and pass it to [`cache.nonce`](#cache-nonce-force-busting-stale-cache) or an [`env`](#environment-variables) `value`. Listing `"#.tool-versions"` in [`inputs`](#input-pattern-prefixes) only works if the worker preserves declared inputs instead of replacing them at resolve time, as the bundled workers do. Tool-version selection applies to `--since`, not watch mode.

Additional targeting rules:
- **AND Logic**: Filters across dimensions are combined, including `--since` (e.g. `-p pkg --since main build` matches goals where package name matches `pkg`, task name matches `build`, and package is in affected set).
- **Mandatory Tasks**: At least one task argument is required; `luchta run -p pkg` is an error.
- **Error Reporting**: If no matches are found, Luchta provides a clear error distinguishing between "no packages matched the pattern" and "no tasks matched within the selected packages".

### Awaiting Task Readiness

Use `luchta await build` as a passive barrier when another `luchta run` or
`luchta watch` process is responsible for building. It snapshots task selection
and configuration at startup, then checks the selected targets and their full
dependency subgraph once per second. Package globs, `-T` / `--top-level`,
`--workspace-root`, and implicit package selection work the same way as for
`run`:

```bash
luchta await build
luchta await -p '@repo/*' build test
luchta await -T build
```

`await` never executes a task and never restores outputs from the shared cache.
It succeeds only after local run records and filesystem outputs show that the
whole selected subgraph is current. It waits for an active build cycle to
release the repository build lock before inspecting state, then releases the
lock between polls so a watch process can build. `yarn.lock` is reread on every
check. If an edit to the `package.json` of a package it knows, or to
`yarn.lock`, changes how dependencies resolve while `await` waits, it reloads the
workspace and configuration and keeps waiting. It doesn't look for new packages.
Ctrl-C cancels either the lock wait or the one-second delay cleanly and exits
with status 0.

`await` exits non-zero instead of waiting if a selected task is invalid or its
cache state cannot be inspected on the first check. Later on, a `package.json` or
`yarn.lock` may just be half-written, so `await` only gives up after ten checks in
a row, about ten seconds, that failed or had to reload the workspace.

Unlike `run`, `await` cannot make progress by itself. Unlike `watch`, it does not
monitor files or start rebuilds. Unlike `run --dry-run`, it checks actual local
readiness instead of printing an execution plan. There is no timeout: if no
matching builder is running, or builds keep failing, it waits indefinitely. That
includes a cached task that succeeds but changes its own package dependencies,
because its result isn't cached. Run the build again to finish the wait.

#### Progress output

With the default output mode, an interactive terminal with terminal control
support (`TERM` is not `dumb`) gets one live status line that refreshes ten times
per second. Task output, warnings, and diagnostics clear that line before they
are printed, and progress resumes below them. Long running-task lists adapt to
the available terminal width, keeping complete task names that fit and
summarizing the remainder. Compact lists omit an npm scope shared by their
visible tasks and factor a shared package prefix at a word boundary when that
does not increase the width. The unparenthesized running-task list is always the
final status segment, after elapsed time, memory usage, wave progress, and any
warnings. When stderr is redirected or piped, or `TERM=dumb`, Luchta retains
append-only status records every five seconds so logs remain readable and
deterministic. Running-task groups are ordered by their oldest member, members
are ordered from oldest to newest, and tasks running longer than five seconds
include their elapsed time in the same parentheses as any worker progress.
`--output summary` suppresses progress in either environment and prints only
the final summary.

`--output plain` keeps the append-only form even on a terminal that could
redraw in place. Reach for it when a process supervisor sits between Luchta and
your terminal. Overmind, Foreman, and Hivemind each run a process in a pty and
then forward its bytes to a line-buffered reader, so a status line that is
rewritten with a carriage return and never terminated by a newline is buffered
instead of shown, and a long build appears to print nothing at all. Setting
`TERM=dumb` also works, but it reaches every task Luchta spawns and turns off
color; `--output plain` changes only how Luchta itself renders.

The mode can also be set with the `LUCHTA_OUTPUT` environment variable, which
accepts the same names as the flag. This is convenient in a `Procfile`, where
the flag would have to be repeated for every entry:

```
luchta: LUCHTA_OUTPUT=plain luchta watch build
```

The flag wins when both are given. An unrecognized value is an error rather
than a silent fallback.

#### Failed Task Output

When a task fails during `luchta run`, its output is replayed to the console wrapped in a clear header and footer block.

To prevent extremely large logs from flooding the terminal, `luchta run` truncates output that exceeds 100 lines. It preserves the first 30 lines and the last 70 lines, inserting a placeholder that points to the exact `luchta logs` command needed to view the full output.

```text
──▶ app#build
...
(first 30 lines)
...
… 150 lines hidden — run `luchta logs -p app build` for full output
...
(last 70 lines)
...
──◀ app#build (1200ms)
```

#### Stop-on-failure behavior

By default, `luchta run` uses an aggressive fast-stop strategy. On the first task failure:
1. New task dispatch stops immediately.
2. In-flight workers are terminated via SIGTERM, followed by SIGKILL after a 2-second grace period.
3. The process exits promptly with a non-zero code.

Use the `--continue` flag to keep building independent tasks after a failure. In this mode, only the failed task's transitive dependents are skipped. The run still exits non-zero if any failures occurred.

Failed tasks are displayed in the status line and final summary as `× <count> (<names>)`. The final summary (showing run, skipped, and failed counts) is printed on both success and failure.

#### Memory-pressure backpressure

`luchta run` pauses dispatching **new** tasks while the operating system reports
that memory is under pressure. In-flight tasks keep running to completion.

This is a safety net against thrashing, not a memory governor: a paused build
stalls immediately and visibly on every run that meets the trigger, while
running low on memory is occasional and usually recoverable. Luchta would
rather keep dispatching well past the point where a machine feels slow than
pay that cost early, so the defaults below only pause on sustained, severe
pressure.

- `--no-mem-pressure` / `LUCHTA_NO_MEM_PRESSURE`
  - Disables backpressure entirely — the escape hatch for a machine whose
    pressure signal misbehaves, or a build that must not stall behind an
    unrelated hog.
  - Default: backpressure is on.

Luchta asks the OS rather than guessing from its own memory use — a build using
60% of RAM on an idle machine is fine, while one using 20% on a machine that is
already swapping is not. Each platform publishes a different kind of signal, so
each gets its own tuning knob rather than a shared sensitivity ladder:

| Platform | Indicator | Pauses when | Tuning |
| --- | --- | --- | --- |
| Linux | Pressure Stall Information — the current cgroup's `memory.pressure`, falling back to `/proc/pressure/memory` | `full avg10` (share of time *every* non-idle task was stalled on reclaim at once — the kernel's definition of thrashing) exceeds the threshold | `LUCHTA_MEM_PSI_THRESHOLD` (percent, default `60`) |
| macOS | `kern.memorystatus_vm_pressure_level` | level reaches the configured minimum | `LUCHTA_MEM_MACOS_LEVEL` (`warning` or `critical`, case-insensitive; default `critical`) |
| Windows | `LowMemoryResourceNotification` | signalled — a single bit, nothing to tune | none |

macOS raises *warning* routinely as an advisory to release cached memory, not
as a sign the machine is struggling, so the default only pauses at `critical`.
Set `LUCHTA_MEM_MACOS_LEVEL=warning` for the more sensitive behavior if your
workload wants it.

An unparseable value for either tuning variable is a startup error naming the
variable and what it accepts, not a silent fallback to the default — the point
is to fail loudly if you think you tuned something and didn't.

Behavior: luchta re-checks pressure four times a second and resumes dispatch
on its own as soon as the OS reports memory is available again. There is no
timeout that force-resumes while pressure persists, so if it never clears the
build waits indefinitely; use Ctrl-C to abort, or run with `--no-mem-pressure`
if an unrelated process is holding the machine under pressure.

If the indicator cannot be read — a Linux kernel built without `CONFIG_PSI`, or
one needing the `psi=1` boot parameter — luchta dispatches normally and says
nothing. Backpressure is simply inactive.

Status line: while paused, periodic progress output appends
`❗ memory pressure (stalled 23%)`, naming the platform's own reading.

The same check gates new [worker subtask](#worker-subtasks)
acquisitions, except while a job has no subtask running.

#### Concurrency weight override

- `--max-weight <WEIGHT>` / `LUCHTA_MAX_WEIGHT`
  - Overrides the global maximum cumulative task weight allowed to run at once.
  - Accepts a positive integer. `0` or empty values are rejected.
  - Default: `concurrency.maxWeight` from config, or available parallelism.

Precedence: flag > env var > config `concurrency.maxWeight` > default.

Worker [subtasks](#worker-subtasks) draw from the
same budget: a worker task that announces subtasks gives back its own weight
and each subtask is queued for its weight in FIFO order with ordinary tasks.

#### Progress output mode

- `--output <MODE>` / `LUCHTA_OUTPUT`
  - Selects how much progress `run` and `watch` print. One of `default`,
    `plain`, or `summary`.
  - `default` draws one live status line on a capable terminal and falls back
    to append-only lines every five seconds when stderr is redirected or
    `TERM=dumb`.
  - `plain` forces the append-only form everywhere, for process supervisors
    that read our output line by line.
  - `summary` prints only the final summary.
  - An unrecognized environment value is rejected rather than ignored.

Precedence: flag > env var > default.

#### Cache Nonce override

- `LUCHTA_CACHE_NONCE`
  - An independent global nonce that is read once per run and busts ALL task caches.
  - Combines with (does not override) any nonces defined in the configuration files.
  - Use this to quickly force-bust the entire workspace cache from a CI script or local shell.


#### Disable cache

- `--no-cache` / `LUCHTA_NO_CACHE`
  - Disables task skipping and shared cache interaction for `run` and `watch`.
  - Every task always runs; local skip logic is bypassed and the shared cache is neither read nor written.
  - Local workspace cache metadata is still written after each task, so subsequent normal runs can skip unchanged tasks as usual.
  - Provides a simpler, explicit alternative to the `LUCHTA_CACHE_NONCE` workaround for forcing a fresh execution.
  - The environment variable accepts `1`, `true`, or `on` (case-insensitive).

### Viewing Logs

By default, `luchta run` suppresses the output of successful tasks to keep the console clean. You can view the full stdout, stderr, and execution metadata for any previously run task using the `luchta logs` command.

All executed tasks—even those that are not opt-in for caching—persist their run records and logs locally.

#### Examples

- `luchta logs`: View logs for all tasks from the most recent runs.
- `luchta logs build`: View logs for all tasks named `build`.
- `luchta logs -p '@scope/*' build`: View logs for `build` tasks in packages matching `@scope/*`.
- `luchta logs --failed`: View logs only for tasks that failed in their last run.
- `luchta logs --show-outputs`: Include metadata for all task outputs.

#### Logs CLI Options

| Flag | Description |
|---|---|
| `tasks` (positional) | Task names to match; supports glob wildcards (e.g. `b*`). |
| `-p, --package <PKG>` | Match package name globs (not paths). Repeatable. |
| `-T, --top-level` | Match tasks defined at the workspace root instead of package tasks. |
| `--time-taken <MS>` | Filter to tasks that took at least this many milliseconds. |
| `--failed` | Filter to tasks that failed (`succeeded == false`). |
| `--show-inputs` | Show the stored effective input patterns (globs, marked `detected` or `declared`) plus input file metadata (path, size, mtime, hash) for each task. |
| `--show-outputs` | Show the stored effective output patterns (globs, marked `detected` or `declared`) plus output file metadata for each task. |
| `--show-cache-nonce` | Show the resolved nonce string persisted for the task. |
| `--file <NAME>` | Raw byte-exact passthrough of named report files (repeatable). |

`luchta logs` always displays the full, non-truncated output for every matching task.

#### Attached Reports

By default, `luchta logs` surfaces all reports attached by workers after stdout/stderr. If a report's MIME type has a native renderer, it is pretty-printed; otherwise, it is dumped verbatim.

Native MIME renderers:
- `application/sarif+json`: SARIF format. Prints IDE-clickable `[LEVEL] message --> path:line:col` lines.
- `application/vnd.ctrf+json`: CTRF format. Prints a pass/fail/skip summary plus details for each failed test.

Dispatch is based on **MIME type only**, ignoring filename/extension. Pretty-printing automatically disables coloring when piped or when `NO_COLOR` is set.

To retrieve the raw, unformatted content of specific reports (e.g., for mechanical consumers like `reviewdog`), use the `--file` flag:
```bash
luchta logs build --file sarif.json
```
The `--file` flag uses union task selection: a task is included if it has at least one of the named files. If no tasks match any of the requested files, the command exits with a non-zero error code.

### CI Integration with reviewdog

Luchta workers can attach diagnostic reports in [SARIF format](https://sarifweb.azurewebsites.net/) (`application/sarif+json`). You can use [reviewdog](https://github.com/reviewdog/reviewdog) in CI pipelines to parse these SARIF reports and post lint or static analysis findings directly to pull requests as inline comments or check runs.

While individual raw reports can be retrieved using `luchta logs --file <NAME>`, Luchta stores all execution records and attached reports on disk under `.luchta/`. In CI workflows, you can search `.luchta` directly for `*.sarif` files, aggregate them across tasks, and submit them to reviewdog.

#### Aggregating SARIF Reports and Submitting to GitHub

When running tasks across multiple workspace packages, each worker emits its own SARIF report. The script below uses `jq` to concatenate the `runs` array from every `.sarif` file found under `.luchta/` into a single SARIF 2.1.0 document (filtering out empty runs), then sends it to reviewdog.

```bash
# Map these placeholders to your CI provider's own variables.
# (e.g. in GitHub Actions: PULL_NUMBER -> github.event.number,
#  BUILD_SHA -> github.event.pull_request.head.sha, etc.)
export CI_PULL_REQUEST="${PULL_NUMBER}"
export CI_REPO_OWNER="${REPO_OWNER}"
export CI_REPO_NAME="${REPO_NAME}"
export CI_COMMIT="${BUILD_SHA}"
export CI_BRANCH="${BUILD_BRANCH}"
export REVIEWDOG_GITHUB_API_TOKEN="${GITHUB_TOKEN}"
export REVIEWDOG_SKIP_DOGHOUSE=true

# Merge all SARIF reports luchta wrote (concatenate every file's `runs` array)
# into a single SARIF 2.1.0 report, then submit via reviewdog under one check name.
COMBINED_SARIF="${ARTIFACTS:-.}/lint.sarif"
if [ -d .luchta ] && find .luchta -name '*.sarif' -print0 \
     | xargs -0 jq -s '{version: "2.1.0", "$schema": "https://json.schemastore.org/sarif-2.1.0.json", runs: [(.[].runs // [])[] | select((.results // []) | length > 0)]}' \
    > "$COMBINED_SARIF" ; then
  reviewdog <"$COMBINED_SARIF" -f sarif -reporter=github-pr-check -name reviewdog/lint-check -filter-mode=nofilter || echo "Warning: failed to submit reviewdog report via github-pr-check"
  reviewdog <"$COMBINED_SARIF" -f sarif -reporter=github-pr-review -name reviewdog/lint-review -filter-mode=file || echo "Warning: failed to submit reviewdog report via github-pr-review"
else
  echo "Warning: failed to create aggregated SARIF report, skipping reviewdog submission"
fi
```

#### Key Parameters & Reporter Modes

- **Environment variables:**
  - `CI_PULL_REQUEST`, `CI_REPO_OWNER`, `CI_REPO_NAME`, `CI_COMMIT`, `CI_BRANCH`: Supply repository and pull request context to reviewdog.
  - `REVIEWDOG_GITHUB_API_TOKEN`: GitHub token with permission to post PR reviews and check runs (`pull-requests: write` / `checks: write`).
  - `REVIEWDOG_SKIP_DOGHOUSE=true`: Directs reviewdog to post directly to the GitHub API without contacting Doghouse servers.
- **SARIF aggregation:** Multiple workers each produce separate reports. The `jq` command merges all `.sarif` files under `.luchta/` into a single SARIF 2.1.0 document and excludes runs that contain no results.
- **Reporter modes:**
  - `-reporter=github-pr-check`: Submits all findings as a single GitHub Check Run (`-name reviewdog/lint-check`). Using `-filter-mode=nofilter` ensures findings outside changed lines are still reported in the check summary.
  - `-reporter=github-pr-review`: Posts inline pull request comments (`-name reviewdog/lint-review`). Using `-filter-mode=file` restricts inline comments to files modified in the pull request.

#### GitLab Support

reviewdog also supports GitLab Merge Requests. Reuse the same SARIF aggregation step (`$COMBINED_SARIF` above) and swap in a GitLab token and reporter. Pass `REVIEWDOG_GITLAB_API_TOKEN` (a Personal or Project Access Token) and use a GitLab reporter — `gitlab-mr-discussion` (inline MR comments) or `gitlab-mr-commit` (commit discussion) — alongside the standard GitLab CI environment variables (e.g. `CI_MERGE_REQUEST_IID` and `CI_PROJECT_PATH`), which GitLab CI sets automatically:

```bash
export REVIEWDOG_GITLAB_API_TOKEN="${GITLAB_TOKEN}"

reviewdog <"$COMBINED_SARIF" -f sarif -reporter=gitlab-mr-discussion -name reviewdog/lint-review -filter-mode=file || echo "Warning: failed to submit reviewdog report to GitLab"
```

### Explaining Task Execution (`why`)

To understand why a task ran in the past or why it would run/skip now, use the `luchta why` command. This is useful for debugging unexpected cache misses or confirming which files triggered a rebuild.

For each matched task, `luchta why` reports three facts:

1.  **Pruning:** Whether the task was excluded from the current run (e.g., filtered out via `--package` or not in the requested subgraph). Pruned tasks receive no further analysis.
2.  **Last Run:** Reports `last ran: {reason}` based on the `run_reason` persisted in the task's cache record. This explains why the task last actually executed (e.g., "input changed", "no prior run", "dependency output changed"). If no readable prior record exists — always the case for pre-Postcard `meta.bincode` records, or records from before schema V4 persisted `run_reason` — it shows `not recorded`.
3.  **Current Decision:** Reports `now: {status}`—a live assessment of what would happen if you ran it now: `would run: {reason}` if it would execute, or `up to date (local cache hit)` / `up to date (shared cache hit)` if it would skip. This is computed fresh without executing the task.

#### Examples

- `luchta why build`: Explain the status of all `build` tasks.
- `luchta why -p app build`: Explain only the `@repo/app#build` task.
- `luchta why -p app build --show-inputs`: Show which specific input files changed compared to the last cached run.

#### `why` CLI Options

The `why` command mirrors the selection flags of `luchta logs`.

| Flag | Description |
|---|---|
| `tasks` (positional) | Task names to match; supports glob wildcards. |
| `-p, --package <PKG>` | Match package name globs (not paths). Repeatable. |
| `-T, --top-level` | Match tasks defined at the workspace root instead of package tasks. |
| `--show-inputs` | Show indented per-file detail for changed inputs. |
| `--show-outputs` | Show indented per-file detail for changed outputs. |

### `dependsOn` Syntax

Luchta supports flexible dependency definitions:

- `^task`: Direct upstream packages' task.
- `^^task`: Transitive upstream packages' task.
- `task`: Same-scope task. Inside a package task, targets the same package; inside a `#task`, targets the top-level.
- `pkg#task`: Specific package and task.
- `#task`: Specific top-level (workspace root) task.

Upstream (`^`/`^^`) edges follow `dependencies` and `devDependencies` (not
`peerDependencies` or `optionalDependencies`), including `npm:`/`workspace:`/`portal:`
aliases and root `resolutions` redirects to local workspaces. Redirects inside
third-party packages are traced through `yarn.lock` for Yarn Berry workspaces
(Yarn 1 handles direct manifest dependencies only).

### `dependencies` Filtering and Recipes

Three fields control different parts of a task's cache key:

- **`dependencies`** decides which packages' **manifests and resolved versions** count.
- **`dependsOn`** decides which **task outputs** count (and run order).
- **`inputs`** decides which **files** count.

`dependencies` defaults to `["**/*"]`, which selects every dependency declared in the package's own `dependencies`, `devDependencies`, `optionalDependencies`, and workspace-bound `peerDependencies`. Each matched root brings its full transitive closure:

- For an **external** dependency, its transitive `yarn.lock` closure, except for a few [untracked path dependencies](#untracked-path-dependencies).
- For a **workspace** dependency, a digest of these built-in `package.json` fields (`name`, `type`, `main`, `module`, `browser`, `react-native`, `exports`, `imports`, `types`, `typings`, `typesVersions`, `sideEffects`, `bin`, `browserslist`, `peerDependenciesMeta`, and `dependenciesMeta`), its external dependencies' lockfile closures (including `devDependencies`), the declared ranges of its external `peerDependencies` and of external dependencies `yarn.lock` has no entry for, and the same recursively for every workspace package it depends on (via `dependencies`, `devDependencies`, `optionalDependencies`, and workspace-bound `peerDependencies`). A portal to a workspace also tracks the installed portal's lockfile closure.

Rules and limits:

- **What changes the hash:** Reordering nested keys (such as `exports` conditions) and swapping which workspace two dependency names bind to both change the key. So do changing a workspace dependency's `name`, the range of one of its external peers, or the range of any of its external dependencies that `yarn.lock` has no entry for (all of them when there is no lockfile). Bumping `version`, editing `scripts`, `description`, or unlisted fields, reordering top-level keys, and bumping an internal workspace range (while it still binds to the same workspace) do not. Workspace manifest fields are tracked even when there is no `yarn.lock`.
- **Selectors pick declarations, not the named package:** `["lib"]` covers `lib` and everything `lib` depends on, not other workspaces. `lib#**/*` selects what `lib` *declares*, **not** `lib` itself. Likewise, for `app` → `lib` → `deep`, `^^**/*` selects what upstream packages declare — it covers `deep`, but not `lib`'s own `exports`.
- **Opting out:** `dependencies: []` or an external-only filter (such as `["@babel/*"]`) keeps workspace packages out of the hash. A selected dependency replaced by a relative root `patch:` in `resolutions` (for example `patch:x@npm%3A1.0.0#./x.patch`) still hashes its `yarn.lock` entry (version, resolution hash, and checksum), even with an external-only filter.
- **What `dependencies` doesn't cover:** Shared config files and dependency source files aren't covered — list them in `inputs`. A task's own `package.json` isn't added implicitly; list `package.json` in `inputs` unless its worker does. Watch mode follows the same rules: an `exports` edit in a workspace dependency reruns its consumers, and a `version` edit only reruns tasks with that `package.json` in `inputs`. A package that's new to the workspace, or renamed, isn't run right away, since it usually needs an install first. It waits for the next change to `yarn.lock` or the root `package.json`, or, in a workspace without a `yarn.lock`, until its dependencies change.
- <a id="untracked-path-dependencies"></a>**Untracked path dependencies:** Changes to these don't change the hash, or the closures that `--since` and watch mode compare, even after `yarn install` updates `yarn.lock`. List the patch or vendored files in `inputs` instead (for example `#patches/x.patch`).
    - Yarn Berry: a relative root `patch:` in `resolutions` that applies below an external package. One written with `~/`, as `yarn patch-commit -s` does, or with an absolute path is tracked, as is any root `patch:` for a dependency the task selects itself.
    - Yarn Berry: a root `resolutions` value that is a plain path (`./`, `../`, or `/`) and replaces a dependency that the task selects itself or one below an external package. Written as `file:./vendor/x`, it is tracked.
    - A dependency that a package declares itself as `file:`, or with Yarn Berry as a plain path or relative `patch:`, and the packages installed below its own `portal:` dependency to a directory that isn't a workspace. (A `portal:` to a registered workspace is tracked.) These are tracked for the workspace packages a task depends on, except `file:` with Yarn 1.
- **Errors and mid-run edits:** A pattern naming an unknown package (such as `nosuch#x`) fails collection and runs the task uncached with a warning, with or without a lockfile. Editing `name`, a dependency map, root `resolutions`, `workspaces`, or `packageManager` during a run makes tasks starting later run uncached with a warning; the next invocation caches again.

#### Per-task recipes

| Task | `dependencies` | Also declare |
|---|---|---|
| Babel, SWC, formatter | Tools only, e.g. `["@babel/*"]` | Config files; `package.json` where the tool reads it |
| Task using a workspace preset | Tools plus the preset's name | The preset's files as inputs, or its build task |
| ESLint without types | Tools and shared config package | Config files; `^package.json` if import rules resolve packages |
| graphql-codegen | `graphql`, codegen and plugins | The schema and document files it names, e.g. `@org/schema#schema.graphql` |
| tsc, typed ESLint using built `.d.ts` | Default | `dependsOn: ["^^types"]`; `package.json` unless the worker adds it, as the bundled TypeScript workers do |
| Jest, Vitest, bundler using built output | Default | `dependsOn: ["^^build"]`, `package.json`, tool config |
| Any of those using dependency source | Default | `^^src/**` input (this also picks up upstream tests under `src`) |
| Packaging that embeds versions | `[]` | `package.json`, `^package.json` |


### Environment Variables

Environment variables can be declared at three scopes, with the following precedence:
**Task > Worker > Global**. A variable defined in a more specific scope overrides the same variable name from a broader scope.

Each variable in an `env` map follows one of four modes based on the fields provided:

| Mode | Configuration | Description | Cache-Relevant? |
| --- | --- | --- | --- |
| **Set** | `value: "..."` | Use the exact provided value. | Yes |
| **Inherit** | *(neither `value` nor `default`)* | Inherit from the ambient environment of the `luchta` process. | Yes |
| **Set Default** | `default: "..."` | Use ambient environment if present, otherwise fall back to the default. | Yes |
| **Cache Ignore** | `input: false` | Inherit from ambient environment, but exclude from the build cache hash. | No |

**Notes:**
- An empty string (`value: ""`) counts as a present value and does not fall through to a default.
- `luchta check` will report an error if both `value` and `default` are set for the same variable in a single scope.
- The build cache hash uses the **effective** resolved value (including the `default` fallback).

#### Strict Mode & Passthrough Whitelist

Luchta executes task subprocesses in a **strict environment**. The ambient environment is cleared, and only the following are injected:
1. Resolved variables declared in your `luchta-config`.
2. A built-in **passthrough whitelist** of essential variables.

Variables in the passthrough whitelist are provided to the subprocess but **do not affect the build cache hash**, ensuring that caches remain portable across different machines.

**Passthrough Whitelist:**
`PATH`, `PATHEXT`, `LD_LIBRARY_PATH`, `DYLD_FALLBACK_LIBRARY_PATH`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `USERPROFILE`, `APPDATA`, `PROGRAMDATA`, `SystemRoot`, `SYSTEMDRIVE`, `WINDIR`, `ProgramFiles`, `ProgramFiles(x86)`, `TMPDIR`, `TMP`, `TEMP`, `TERM`, `COLORTERM`, `FORCE_COLOR`, `NO_COLOR`, `LANG`, `LC_ALL`, `TZ`, `SSL_CERT_FILE`, `SSL_CERT_DIR`, `CI`, `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, `http_proxy`, `https_proxy`, `no_proxy`.

Declared variables always override whitelist variables on name collision.
### Workers
For tools with heavy startup costs (Yarn PnP, Babel, ESLint, Jest), Luchta can
route tasks to **stay-resident worker processes** instead of spawning a fresh
process per task. Workers are lazily spawned on first use and reused across
jobs, then shut down cleanly when the run completes.

Workers are defined in the top-level `workers` map, keyed by name. They can be
defined as a bare string (command only) or an object (command + dependencies):

```typescript
workers: {
  // Bare string form: command only
  bash: "luchta-bash-worker",
  // Object form: command and optional dependencies
  yarn: {
    command: "luchta-yarn-worker",
    dependsOn: ["#prep"]
  }
}
```

Then point a task at a worker with its `worker` field. Luchta ships several
standard worker binaries and a set of composable filters.

#### Workers that don't answer
Before it builds the task graph, Luchta asks each worker how to handle its tasks
(the `resolveTask` message). If a worker sends nothing at all for 120 seconds
while a task waits for that answer, Luchta stops the worker, and the command
fails with an error naming the worker and the task. If the limit is longer than
10 seconds, it prints a warning after the first 10.

The clock starts when Luchta sends the request, and starts over whenever the
worker writes a protocol message to stdout, whichever task the message is for. A
worker that answers a long queue slowly isn't stopped. Output on stderr doesn't
count.

Set `LUCHTA_RESOLVE_TIMEOUT_SECS` to a positive whole number of seconds to change
the limit for all workers:

```bash
LUCHTA_RESOLVE_TIMEOUT_SECS=300 luchta check
```

Luchta ignores any other value and uses 120 seconds.

The variable doesn't reach workers behind `luchta-yarn-filter`,
`luchta-file-exists-filter`, `luchta-command-filter` or
`luchta-extra-resolve-worker`. These give the worker they wrap a fixed 30 seconds
to answer each `resolveTask`, and log messages from that worker don't extend it.

Running a task has no time limit.

#### Stopping workers
Luchta runs each worker in a process group of its own. It stops a worker when the
command ends or is interrupted, when a task fails and `luchta run` stops early,
and when the worker breaks the protocol or doesn't answer. `luchta watch` keeps
its workers from one cycle to the next and stops them when it exits.

Stopping a worker, or a worker exiting for any other reason, also stops every
process left in its group: they get SIGTERM, and SIGKILL if they are still there two
seconds later. That includes a server that a task started with `server &`, even if
the task succeeded, unless the worker runs its tasks in groups of their own. To
keep such a process running, start it in a new session, and don't let it hold on
to the task's output:

```bash
setsid server >server.log 2>&1 &
```

macOS has no `setsid` command; use a service manager there, or a script that calls
`setsid()`.

The worker behind a wrapper such as `luchta-command-filter` runs in another
process group, which luchta doesn't signal itself. The wrapper passes the SIGTERM
on, kills what is left of that group after at most 0.8 seconds, and then exits.
This works through a chain of wrappers too. A worker that ignores SIGTERM is only
sure to be killed behind up to about seven of them, because each wrapper has to
give up a little sooner than the one around it.

When only its stdin closes, a wrapper sends SIGTERM to its worker's whole group
but waits only for the worker itself. A background process that ignores SIGTERM
can be left running. A wrapper that crashes or is killed can't stop anything; its
worker only sees its stdin close.

#### Worker `dependsOn` and `dependencies`
Workers can declare their own dependencies in the configuration.
`workers.<name>.dependsOn` uses the same syntax as task `dependsOn` (see below).
These dependencies are automatically appended (engine-side) to every task that
uses that worker.

Injected worker dependencies are:
- Deduped against existing task dependencies.
- Persistent even if the worker's `resolve` protocol message tries to modify
  task dependencies.
- Tolerant of pointing at pruned or missing tasks.

**Worker Overrides:** A worker's `Modify` decision (during the `resolve` protocol phase) may include `dependsOn` or `dependencies` (raw pattern strings) which **fully replaces** the task's static definition for that run. This mirrors how workers can override other task fields like `command` or `weight`. Omitting a field in the `Modify` decision leaves the static filter unchanged.

#### Worker-reported inputs

A worker's `Modify` decision may also include `inputs`, which **replaces** the task's `inputs` for that run. The resolve request carries the declared list in `inputs`, so a worker that only wants to add files returns that list plus its own.

The entries a worker adds use the same [prefixes](#input-pattern-prefixes) as the config. They may also be paths or globs relative to the task's package that start with `../` or pass through `node_modules` or `.yarn`, as the paths of extended configs and imported files often do. luchta resolves links in the part before the first glob segment and then rewrites the entry:

| Reported for `packages/app` | Tracked as |
| --- | --- |
| `../tsconfig/base.json` | `@org/tsconfig#base.json` |
| `../../tsconfig.json` | `#tsconfig.json` |
| `node_modules/@org/tsconfig/base.json`, a link to a workspace package | `@org/tsconfig#base.json` |
| `../tsconfig/presets/*.json`, before `presets` exists | `@org/tsconfig#presets/*.json` |
| `node_modules/typescript/package.json`, an installed package | dropped |
| a path outside the repo root, or under `.yarn` | dropped |
| an exclusion that starts with `../`, such as `!../tsconfig/*.json` | dropped |

These entries are patterns, so escape glob characters in a literal file name (`../app/\[id\]/a.json`), or `[id]` is read as a character class. Whether a path is under `node_modules`, `.yarn` or outside the repo is decided after links are resolved, so a path through `node_modules` or `.yarn` that links to a workspace file is tracked as that file.

When packages are nested, the innermost one that contains the path is used. Entries that are already in the task's own `inputs` are never rewritten, so a `../` in your config still fails. So does a path that leaves the package without starting with `../`, such as `./../tsconfig/base.json`.

An exclusion a worker returns applies to every input of the task, just like one in the config (see [Negation](#negation)), and that includes the rewritten entries. Each file is matched by its path within the package it was found in, so `!dist/**` also removes `lib#dist/index.d.ts`, which the worker reported as `../lib/dist/index.d.ts`.

#### Reporting tool versions for cache invalidation

Workers can embed upstream tools (such as SWC, oxc, ast-grep, or tsc). These embedded tool versions are invisible to the target project's `package.json` and `yarn.lock`. Without explicit version reporting, updating a worker binary or bumping an embedded tool does not invalidate cached task outputs until an unrelated change forces a rebuild.

To solve this, a worker may return `tool_version: Some(String)` in its resolve-time `TaskModification` (or `toolVersion` in the JSONL `resolved` message). The engine folds this string into `task_spec_hash`, invalidating both local and shared caches when the tool version changes. Tasks without a reported version keep their existing cache keys.

- **How to report in Rust workers:**
  Add `luchta-lockfile-version` to `[build-dependencies]`. In `build.rs`, call `luchta_lockfile_version::emit_and_read("<crate-name>")` to read the version or git rev from `Cargo.lock`, set `cargo::rustc-env=LUCHTA_TOOL_VERSION=...`, and read it at resolve time via `env!("LUCHTA_TOOL_VERSION").to_owned()`. For workers embedding multiple tools, sort the pairs by name and join with commas (e.g. `styled_components=18.0.0,swc_core=80.0.0`).
- **How to report in Go workers:**
  Inject the tool or submodule commit SHA at build time via `-ldflags -X` (e.g. `-X 'github.com/microsoft/TypeScript/tsc/internal/luchta.LuchtaToolVersion=<sha>'`), then emit it in the resolve response. The tsc worker appends `-luchta.<workerRevision>` to this SHA. Bump `workerRevision` in `tsc/internal/luchta/protocol.go` (in `patches/luchta.patch`) when worker changes require cache invalidation without an upstream commit change.
- **When NOT to use:**
  Workers whose output depends only on declared task inputs or `package.json` dependencies (like `luchta-yarn-worker`) do not need this. Package-dependency filtering already handles cache invalidation for them.
- **Observability:**
  Shared cache entries record the reported version in `SnapshotEntry.tool_version` for inspection and debugging (GitHub #364).

#### Worker progress

The engine negotiates transient worker-level progress by adding `"progress": true`
to a `run` request when a progress-aware execution sink is attached. Workers must
remain silent when the field is absent or false, which keeps newer bundled workers
compatible with older engines.

While a negotiated job is running, a worker may emit absolute snapshots:

```json
{"type":"progress","id":"pkg#task","completed":5,"skipped":1,"running":2,"pending":8}
```

- Every message replaces the previous snapshot; counters are never deltas.
- Counters are non-negative. Omitted counters deserialize as zero.
- `completed` counts all terminal items, including `skipped`; `skipped` is a
  displayed subset for intentionally bypassed inputs.
- An all-zero snapshot clears the task annotation.
- Progress is live display telemetry only. It is not cached, added to reports or
  task results, or used to determine the exit status.
- Progress responses are intermediate. Protocol proxies and watchers forward
  them without completing or removing the in-flight `run` request.

Periodic status lines retain their existing deterministic grouping while adding
snapshots to the individual members, for example:
`{auth(✔ 5 ⏩ 1 ⌛ 2 🏃 1),main(⌛ 2 🏃 1)}#test` or
`auth#{lint(✔ 50 ⌛ 100 🏃 16),test(⌛ 2)}`. Zero counters are omitted.

#### Worker subtasks

A resident worker that runs one task as many independent units (one Jest
project per unit, one tsc project per unit) can draw those units from Luchta's
shared concurrency budget instead of keeping its own local queue. Other tasks
in the run then start as soon as the units free capacity, instead of waiting
behind the whole parent task's weight.

The current subtask protocol version is 2. It adds
[held runs](#held-runs-version-2) to version 1 and changes nothing else, so
everything outside that section applies to both versions. The shapes of a
released version are frozen: later releases only add optional fields, or bump
the version for anything else, and the engine keeps accepting version 1 from
workers that announce it.
The canonical examples live in
[`crates/luchta-worker/tests/fixtures/subtasks/`](crates/luchta-worker/tests/fixtures/subtasks/).

##### Offer

The offer is per `run` request. The engine adds `"subtasks": 2` to every worker
`run`: the highest subtask protocol version it supports.

```json
{"type":"run","id":"pkg#build","command":"tsc -b","cwd":"/repo/pkg","env":{"NODE_ENV":"production"},"subtasks":2}
```

Without the field, subtasks aren't offered. That happens with
`--no-worker-subtasks` (on `luchta run` and `luchta watch`) or
`LUCHTA_NO_WORKER_SUBTASKS`, the switch for rolling back without changing
workers. The variable counts only when it is `1`, `true` or `on` (any case,
surrounding spaces ignored); any other value, `0` and `false` included, leaves
subtasks offered. Either the flag or the variable turns the offer off, so the
variable can't override the flag. The offer is also missing behind middleware
that predates the field and drops it when it re-encodes the request. A worker
that doesn't see an offer must keep running the task on its own, with the
parent's weight held for the whole task as before.

A worker or wrapper that predates the field and rejects unknown fields when it
decodes `run` will fail on the offer. Set the switch until it is updated.

The bundled wrappers and `luchta-worker-watcher` clamp the offer to the highest
version they understand (`luchta_worker::SUBTASK_PROTOCOL_VERSION`) before they
forward `run`, since they re-encode the frames that follow with their own
types. They drop an offer of `0`, so no subtasks are offered. A worker behind a
wrapper built for version 1 is offered version 1 even by a newer engine, so it
must not send the version 2 frames.

Custom middleware has to do the same: lower the offer to the highest version
whose frames it relays in both directions, or drop the field if it relays
none. The engine trusts the offer it made. If a wrapper passes a version 2
offer through and relays `runHeld` and `runReady` but drops `resumeRun`, the
run waits forever while the engine holds its weight. `runSubtask` and
`resumeRun` belong to a run the worker already has, so send them straight to
the process that has it, without filtering or resolving them as new work.

##### Frames

When offered, the worker announces its units, as often as it likes while the
job runs. `version` is the protocol version the worker speaks, between `1` and
the offered version:

```json
{"type":"spawnSubtasks","id":"pkg#build","version":1,"subtasks":[{"key":"project-a","weight":1},{"key":"project-b","weight":3}]}
```

Keys must be unique within the attempt. On the first non-empty `spawnSubtasks`
the engine releases the parent's weight; the parent is not charged again. An
empty `subtasks` list is a no-op: the job keeps its own weight, but the frame
still needs a valid `version`. Each frame's `version` is checked on its own, so
one attempt may in principle mix versions within the offer; workers should use
one. Each subtask is then queued at the shared semaphore in FIFO order
alongside ordinary tasks, one pending acquisition per job at a time. When a
unit's weight is granted the engine sends:

```json
{"type":"runSubtask","id":"pkg#build","key":"project-b","weight":3,"grant":42}
```

`weight` is the granted weight, clamped to `maxWeight` like a task's weight; the
worker must not run more than that. A weight of `0` is dispatched at once
without an acquisition. `grant` identifies this one grant: a JSON integer from
1 to 2^53−1 (so JavaScript's `JSON.parse` keeps it exact), unique for the
lifetime of the engine process. When the unit's work has settled, whatever its
test outcome, the worker echoes the grant and the engine releases its weight:

```json
{"type":"subtaskDone","id":"pkg#build","key":"project-b","grant":42}
```

`log`, `report` and `progress` messages keep the parent's `id`. Subtasks are
not graph nodes: they have no cache records, logs or results of their own.

##### Held runs (version 2)

A worker or wrapper that accepts a `run` but can't start it yet, because it is
waiting for other work to finish, can give the run's weight back while it
waits. Otherwise the waiting run keeps weight that the work it waits for may
need. The frames are legal only when the `run` it received offered version 2
or later.

When it queues the run, it sends `runHeld` and the engine releases the run's
weight:

```json
{"type":"runHeld","id":"pkg#build"}
```

Once it can start the run, it sends `runReady`. The engine queues for the
run's full weight in FIFO order with everything else, and the memory-pressure
check doesn't apply:

```json
{"type":"runReady","id":"pkg#build"}
```

When the weight is granted, the engine sends `resumeRun`:

```json
{"type":"resumeRun","id":"pkg#build"}
```

Only then may the run start or finish successfully: after `runReady` the worker
must wait for `resumeRun`. Between `runHeld` and `resumeRun` the run is charged
nothing, so it must not do any work. After `resumeRun` it's an ordinary run
holding its own weight: it can announce subtasks, finish, or be held again.

- `runHeld` is legal only before the run announces subtasks, and not while the
  run is already held. `runReady` is legal once per hold.
- A non-empty `spawnSubtasks` is illegal until `resumeRun`.
- `done` with code `0` fails the job with a protocol error if the run is still
  held. Don't rely on this to catch a worker that sends `runReady` and then
  `done` with code `0` without waiting for `resumeRun`. If the weight is
  granted before the engine reads that `done`, the engine accepts it, so the
  outcome depends on timing. A non-zero `done` is allowed at any point: it
  cancels the pending acquisition and fails the task as usual.
- If the worker crashes, or `resumeRun` can't be written to it, the job goes
  down the crash path: the retry acquires the full weight before `run` is sent
  again and isn't held until the worker says so.

`luchta-worker-watcher` holds runs that arrive while it waits for its old
delegate to finish before a reload. No other bundled worker or wrapper holds
runs itself, but the wrappers relay the three frames for a worker behind them.

##### Completion contract

A worker must send `subtaskDone` for every grant it received before it sends
the job's `done`, whatever the exit code, and only after that unit's work has
actually stopped. Today the engine enforces this only for `done` with code `0`;
a later release may enforce it for non-zero codes too, and workers that follow
the contract won't notice. Until then the engine doesn't wait for a failed
job's units to stop before it frees their weight; see [Known gaps](#known-gaps).

##### Legal and illegal cases

- `done` with code `0` succeeds only if every announced key was dispatched and
  settled with `subtaskDone`. Otherwise the job fails with a protocol error.
- `done` with a non-zero code cancels queued subtasks, releases granted
  weight and fails the task as usual. This is not a protocol violation.
- These are protocol errors: `spawnSubtasks` when the run wasn't offered
  subtasks, a `spawnSubtasks` without `version` (or with `"version": null`), a
  `version` from `0` to `4294967295` that is outside `1..=offered`, a duplicate
  key, and a `runHeld`, `runReady` or `spawnSubtasks` that breaks the [held-run
  rules](#held-runs-version-2). The worker is terminated and handled like a
  crash (sibling jobs are retried once, the offending job is not) and all of
  the job's weight is released.
- Any other `version` (negative, above `4294967295`, written with decimal or
  exponent notation such as `1.0` or `1e0`, or not a number) makes the frame
  undecodable. The engine treats an undecodable worker
  line like a lost connection: every job on that worker, the sender included,
  goes down the crash path and is retried once. `luchta-worker-watcher` logs
  the line and drops it.
- `subtaskDone` releases weight only if its `id`, `key` and `grant` match a
  dispatched, unsettled grant of the job's current run. An unknown, stale,
  duplicate or mismatched `subtaskDone` (for example one left over from an
  earlier run of the same task on the same worker process) logs a warning,
  releases nothing and is otherwise ignored.
- A failed task is never a cache hit and its dependents don't run. Outputs and
  the cache record are published only after `done` with code `0`.
- Ctrl-C and fast stop release everything. On a worker crash retry the attempt's
  subtask state is dropped, the parent's weight is re-acquired, `run` is resent
  and the worker announces its subtasks again.

On failure paths weight is released when the engine-visible job ends, so work
the worker started can outlive it; see [Known gaps](#known-gaps).

Memory pressure: before each new subtask acquisition the engine waits for
memory pressure to clear (see [Memory-pressure backpressure](#memory-pressure-backpressure)),
except when the job has no subtask running, so a job can always make progress.
Releases and `subtaskDone` are never held back. `--no-mem-pressure` turns the
check off.

The bundled wrapper workers (`luchta-worker-watcher`, `luchta-lazy-worker`,
`luchta-yarn-filter`, `luchta-command-filter`, `luchta-file-exists-filter`,
`luchta-extra-resolve-worker`) forward these frames unchanged, `version` and
`grant` included. The one exception is `resumeRun` for a run the watcher holds
itself: it starts that run. In the Rust SDK, `JobContext::subtasks_offered()`,
`spawn_subtasks(..)` (sends the version negotiated from the offer: the lower of
the offer and `SUBTASK_PROTOCOL_VERSION`), `next_subtask_grant()` and
`subtask_done(&grant)` (echoes the grant) implement the worker side; the SDK
drops subtask frames a job writes after its `done`. The SDK has types for the
held-run frames but no `JobContext` support for holding a run, and ignores a
`resumeRun` that reaches it. The TypeScript runtime does the same, and
announces its subtasks as version 1.
`luchta_worker::SUBTASK_PROTOCOL_VERSION` and `MAX_SUBTASK_GRANT` hold the
version and the grant bound.

If `luchta-worker-watcher` can't write a `runSubtask` grant, a `resumeRun` or
any request to its delegate, it fails the job with `done(1)`, but a `done` the
watcher already received or reads within 500 ms of the failed write still wins
(output still in the OS pipe past that cap can be lost); see
[its README](crates/luchta-worker-watcher/README.md#3-output-after-a-failed-stdin-write-is-kept-for-at-most-500-ms)
for exactly what is and isn't delivered.

##### Known gaps

The weight budget only counts what the engine grants. Resources a worker uses
outside its grants aren't counted:

- Processes a unit starts on its own, such as the worker processes of a
  per-package Jest run, run under the unit's weight however many there are.
  Pick unit weights that cover them.
- Services a resident worker starts once and shares between jobs, such as a
  Mongo or Redis instance for integration tests, hold no weight at all.

Weight can also be released before the work it paid for has stopped. When the
engine stops a worker, it first waits until the worker's process group is empty,
but that doesn't cover everything a worker starts. In the other cases it frees a
job's outstanding grants as soon as the job ends from its point of view:

- `done` with a non-zero exit code while grants are still unsettled. The
  completion contract above still requires `subtaskDone` for each of them
  first, but the engine doesn't enforce it for non-zero codes yet.
- A worker crash, a protocol violation in `spawnSubtasks`, `runHeld` or
  `runReady`, fast stop after the first failure on `luchta run` without
  `--continue`, Ctrl-C on `luchta run`, or a second Ctrl-C on `luchta watch`.
  The engine [stops the worker](#stopping-workers) and waits for its process
  group before it frees the weight or retries the job. What it doesn't wait for
  are children a worker detaches (Jest children started in a new session, for
  example), a process that is still there 5 seconds after SIGKILL, and, if a
  wrapper worker crashes, the worker behind it.
- `done(0)` with unsettled subtasks, or while the run is held, fails the job
  without signalling the worker, and frees any grants it had. On `luchta run`
  without `--continue` the fast stop that follows signals it; with
  `--continue`, and on `luchta watch`, the worker keeps running.
- A failed cycle on `luchta watch`. Watch shares its workers across cycles, so
  it signals nothing and the workers keep running into the next cycle. The
  first Ctrl-C on `luchta watch` closes the workers' stdin and waits up to 5 s
  for them to exit before signalling.
- A `luchta-worker-watcher` stdin failure: when a write to its delegate fails,
  it forwards what the delegate already wrote (for at most 500 ms), ends the
  generation's remaining jobs with `done(1)` and terminates the delegate,
  while units the delegate started may still be running.

In each case the freed weight goes to other tasks, which can overlap with the
processes that are still running. After a crash, so can the job's own retry.
Workers that settle every grant before `done` and exit on stdin close or
`SIGTERM` keep the overlap short.

A `luchta-worker-watcher` reload can still stall a job that uses subtasks if
the `run` requests it receives offer only version 1, because luchta or a
wrapper in front of the watcher predates version 2. Runs that arrive while the
old delegate drains then keep their weight, and may leave too little for the
draining job's remaining units. After 10 minutes the watcher force-terminates
the old delegate and fails every job still running on it with `done(1)` (or a
rejected `resolved`); they aren't retried. With version 2 those runs give their weight back while they
wait. See
[the watcher's README](crates/luchta-worker-watcher/README.md#4-runs-give-their-weight-back-while-they-wait-for-a-reload).

##### Scheduling trace

Set `LUCHTA_SCHED_TRACE=<path>` to append a JSON-lines trace of scheduling
events: `run_start` (with `max_weight`), `acquire_requested`/`acquire_granted`/
`acquire_cancelled`/`released` (task and subtask acquisitions),
`subtasks_announced`, `subtask_dispatched`, `run_held`/`run_resumed`,
`gate_wait_start`/`gate_wait_end`, `io_totals` (worker frames and bytes) and
`run_end`. Unset or empty turns it off; a path that can't be opened prints a
warning and the run continues. Each run (and each watch cycle) appends a new
segment starting with `run_start`.

Summarise a trace with `scripts/sched-trace-analyze.py` (Python standard
library only):

```bash
LUCHTA_SCHED_TRACE=/tmp/sched.jsonl luchta run test
scripts/sched-trace-analyze.py /tmp/sched.jsonl
scripts/sched-trace-analyze.py --json /tmp/sched.jsonl
scripts/sched-trace-analyze.py --local-trace /tmp/units.jsonl /tmp/sched.jsonl
```

It reports wall time, time spent idle while something was queued (free weight
at least the oldest queued acquisition's weight), time queued, free weight × time
while queued, time held by the memory-pressure gate, peak in-use weight, and
task, subtask and worker I/O counts. `--local-trace` applies the same metrics to
a worker's own queue (JSON lines with `t`, `ev` of `unit_eligible`,
`unit_started` or `unit_finished`, `unit`, `weight`, `capacity` and optional
`scope`), for comparing a local queue against the shared budget. The trace
format is experimental and may change in any release.

#### Worker reports

Workers can attach report files (e.g., test results or linting findings) to a task using the `report` message in the JSONL protocol:

```json
{"type":"report","id":"task-id","filename":"report.json","mimeType":"application/sarif+json","content":"..."}
```

- **content**: Must be UTF-8 text. The engine writes this verbatim to the task's cache directory (`.luchta/cache/<hash>/<filename>`) alongside `stdout.log` and `stderr.log`.
- **filename**: Must be a safe, plain basename. Filenames containing path separators (`/`, `\`), reserved names (`stdout.log`, `stderr.log`, `meta.bincode`, `meta.postcard`), or relative path segments (`.`, `..`) are rejected with a warning.
- **mimeType**: Used by `luchta logs` to determine how to display the report. Natively supported MIME types: `application/sarif+json`, `application/vnd.ctrf+json`. Unknown MIMEs are shown verbatim. Dispatch is by MIME, not filename.
- **Duplicate filenames**: If multiple `report` messages use the same filename within one task, the last message wins.

Reports are recorded in the task metadata and can be viewed via `luchta logs`.

#### Writing a worker in TypeScript

`@dobesv/luchta-workers` implements the worker protocol for Node, so a worker
only has to say what to do for each task. It isn't on the npm registry. Luchta
releases after 0.3.14 include it as a tarball, which you install by URL.

```json
{
  "devDependencies": {
    "@dobesv/luchta-workers": "https://github.com/dobesv/luchta/releases/download/luchta/v<version>/luchta-workers-v<version>.tgz"
  }
}
```

Replace `<version>` in both places with the `luchta` version pinned in your
`.tool-versions`. The package and the `luchta` binary are released together and
must be the same version, so update them together.

You also need:

- Node 22 or later to run the worker. Running a `.ts` file directly, as below,
  needs 22.18 or later (23.6 or later on Node 23).
- `@types/node` installed in your project. The package's type declarations use
  Node's types, and it doesn't depend on `@types/node` itself.
- TypeScript 5.0 or later to type-check against the package. Its declaration
  files import each other by `.ts` path, which older compilers reject.
- `moduleResolution` set to `node16`, `nodenext` or `bundler` in the worker's
  `tsconfig.json`. With other settings TypeScript can't find the package's types.
  `"module": "nodenext"` sets it for you.

This worker fails a package whose `package.json` has no `license`:

```typescript
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { runWorkerMain, targetFromRequest } from "@dobesv/luchta-workers";

runWorkerMain({
  async run(req, ctx) {
    const { cwd } = targetFromRequest(req);
    const manifest = JSON.parse(await readFile(join(cwd, "package.json"), "utf8"));
    if (manifest.license) return 0;
    ctx.stderr(`${manifest.name}: package.json has no license`);
    return 1;
  },
});
```

If it is saved as `tools/license-worker.mts`, this config runs it for every
package:

```typescript
workers: {
  license: "node --expose-gc tools/license-worker.mts"
},
tasks: {
  "check-license": {
    worker: "license",
    inputs: ["package.json", "#tools/license-worker.mts"],
    cache: {}
  }
}
```

The worker's own source is an input so that changing the rule discards cached
results.

Luchta starts the command from the workspace root. `--expose-gc` is optional and
lets the runtime free memory while the worker is idle. With Yarn Plug'n'Play,
`node` also needs options to find installed packages; `workerCommand` in
[`examples/luchta-config.mts`](examples/luchta-config.mts) adds them, and can
also skip packages the worker doesn't apply to and restart the worker when its
source changes.

##### The `Worker` object

`runWorkerMain` takes an object with these members. Only `run` is required.

- `run(req, ctx)`: runs one task. `req` is the protocol's `run` request;
  `targetFromRequest(req)` turns it into the package directory (`cwd`), package
  name, task name, split command arguments and task environment. The task's
  environment is not applied to `process.env`. `run` is async, and the task's
  result is what its promise resolves to:
  - nothing: success.
  - a number: the task's exit code.
  - `{ exitCode, outputs }`: `exitCode` defaults to `0`. `outputs` lists the
    files the run wrote, as exact paths relative to `cwd`, and replaces the
    task's configured `outputs` in the build cache. It is ignored if the exit
    code isn't `0`. `relativizeOutputs(cwd, files)` converts absolute paths.

  If `run` throws, the error goes to the task's stderr and the task fails with
  exit code 1.
- `maxConcurrency`: how many tasks may run at once in this process; the rest
  wait. Without it, only Luchta's own concurrency limit applies.
- `purge()`: drop in-memory caches. It is called when no task has been running
  for 5 seconds, and again every 5 seconds while the worker stays idle. It is
  also called as soon as the last running task finishes if the heap is nearly
  full.
- `shutdown()`: clean up before exit. It is called once, after Luchta closes the
  worker's stdin or the worker gets `SIGTERM` or `SIGINT`, and after the running
  tasks have finished.

"Nearly full" means 80% of V8's heap limit, which `node --max-old-space-size`
sets. Above that level the runtime also holds back new tasks while another is
running. Set `LUCHTA_WORKER_HEAP_PRESSURE` to a fraction between 0 and 1 in the
worker's process environment to change it.

The runtime accepts every task as configured. To skip the worker for some
packages, put a [filter](#wrapper--filter-workers) in front of it.

##### The `JobContext` object

`run` gets a `ctx` for the task it is running:

- `ctx.stdout(line)` and `ctx.stderr(line)` write a line to the task's log. Use
  them instead of `console.log`, whose output goes to the worker process's
  stderr and isn't tied to a task.
- `ctx.spawn(cmd, args, opts)` runs a program, sends its output to the task's
  log, and resolves to its exit code. Pass `cwd` in `opts` to run it in the
  package directory. Pass `env` from `targetFromRequest(req)` too: without it,
  the program gets only the worker process's environment.
- `ctx.report(filename, mimeType, content)` attaches a
  [report](#worker-reports), such as a SARIF file.
- `ctx.progress(snapshot)` sends [progress](#worker-progress) counts. It does
  nothing if Luchta didn't ask for progress.
- `ctx.signal` is an `AbortSignal` that fires when the worker is shutting down.
- `ctx.subtasks` splits the task into [subtasks](#worker-subtasks). It is
  undefined when Luchta doesn't offer them, and the worker must then do all the
  work itself. Otherwise call `spawn` with the subtasks' keys and weights, start
  each one when `onGrant` delivers its grant, and pass the grant to `done` when
  that work has ended, even if it failed. Return from `run` only after every
  grant is done.

##### Other entry points

- `@dobesv/luchta-workers/sarif` has `relativizeSarifUris(sarif, baseDir)`, which
  rewrites the `file://` URIs in a SARIF report as relative paths, and
  `findRepoRoot(startDir)`, which finds the nearest directory with a `yarn.lock`
  to use as `baseDir`.
- `@dobesv/luchta-workers/testing` has `driveSubtaskWorker(worker, runLines,
  options)` for testing a worker without Luchta. It sends the given `run`
  requests, grants every subtask, and resolves to the messages the worker sent.
  It also has `createRunnerTestContext(options)`, for
  [testing a runner](#testing-a-runner) of the test runner worker.

##### Updating with Renovate

Renovate doesn't recognize the version in the tarball URL, and its `asdf` manager
doesn't know the `luchta` entry in `.tool-versions`. These rules for your
`renovate.json` read both versions, look for new ones in this repository's GitHub
releases, and group the two updates in one pull request so they stay equal:

```json
{
  "customManagers": [
    {
      "customType": "regex",
      "description": "Update the luchta workers tarball",
      "managerFilePatterns": ["/(^|/)package\\.json$/"],
      "matchStrings": [
        "https://github\\.com/dobesv/luchta/releases/download/luchta/v(?<currentValue>[^/\"]+)/luchta-workers-v[^/\"]+\\.tgz"
      ],
      "autoReplaceStringTemplate": "https://github.com/dobesv/luchta/releases/download/luchta/v{{{newValue}}}/luchta-workers-v{{{newValue}}}.tgz",
      "depNameTemplate": "dobesv/luchta",
      "datasourceTemplate": "github-releases",
      "extractVersionTemplate": "^luchta/v(?<version>.+)$",
      "versioningTemplate": "semver"
    },
    {
      "customType": "regex",
      "description": "Update luchta in .tool-versions",
      "managerFilePatterns": ["/(^|/)\\.tool-versions$/"],
      "matchStrings": ["(?:^|\\n)luchta (?<currentValue>[^\\s]+)"],
      "depNameTemplate": "dobesv/luchta",
      "datasourceTemplate": "github-releases",
      "extractVersionTemplate": "^luchta/v(?<version>.+)$",
      "versioningTemplate": "semver"
    }
  ],
  "packageRules": [
    {
      "matchPackageNames": ["dobesv/luchta"],
      "groupName": "luchta"
    }
  ]
}
```

These rules follow Renovate's documentation but haven't been run in Renovate, so
treat them as a starting point. On the first pull request, check that both
occurrences of the version in the URL changed, that `.tool-versions` changed to
the same version, and that your lockfile was updated. If it wasn't, run
`yarn install` (or `npm install`) on the pull request's branch and commit the
result.

#### Test runner worker

`@dobesv/luchta-workers/test-runner` is a resident worker for running tests in a
JavaScript monorepo. One worker process runs every package's `node:test` files.
It reads each package's test script, runs each test file in a process of its
own, schedules those files within Luchta's concurrency budget as
[subtasks](#worker-subtasks), and attaches a [CTRF report](#worker-reports) to
each task.

##### Setup

Install `@dobesv/luchta-workers` in the root `package.json`, as described in
[Writing a worker in TypeScript](#writing-a-worker-in-typescript). The
`node:test` runner needs Node 22.14.0 or later (23.7.0 or later on Node 23).

Save this as `tools/test-runner.mjs`
([`examples/test-runner.mjs`](examples/test-runner.mjs) is the same file with
comments):

```js
import { runWorkerMain } from "@dobesv/luchta-workers";
import {
  createTestRunnerWorker,
  nodeTestRunner,
} from "@dobesv/luchta-workers/test-runner";

runWorkerMain(createTestRunnerWorker({ runners: [nodeTestRunner()] }));
```

Then add a worker and a task to your config.
[`examples/luchta-config.mts`](examples/luchta-config.mts) has a `nodeTest`
worker and a `test:node` task to copy. The worker depends on the example's
`#yarn-install` task, so copy that too, or change its `dependsOn`. The task runs
the package script with the same name (or the one named by the task's
`command`), so a package opts in with:

```json
{ "scripts": { "test:node": "node --test" } }
```

The example's `hasScript: true` is what skips packages without the script, by
putting `luchta-yarn-filter` in front of the worker. Without the filter, those
packages fail with `The package has no script`. The filter looks for a script
named after the task, even when the task has a different `command`.

The task's `inputs` need to cover `package.json`, the test files, the code they
test and the worker's entry file. `package.json` holds the test script, and
without it as an input an edit to the script can still hit the cache. A task's
`dependencies` are its own package's by default, so name the runner in the root
`package.json` as well: `dependencies: ["**/*", "#@dobesv/luchta-workers"]`.
Without it, a new version of the runner can still hit the cache.

##### Worker options

`createTestRunnerWorker` takes these options. Only `runners` is required.

| Option | Default | Meaning |
|---|---|---|
| `runners` | | The test runners. Each is asked in order, and every one that returns a plan takes part in the task. |
| `concurrency` | `LUCHTA_TEST_CONCURRENCY`, else one less than the CPU count or one per 2 GiB of memory, whichever is smaller, and at least 4 | Capacity of the worker's own queue, which is used when files don't run as subtasks. |
| `subtasks` | `true`, unless `LUCHTA_TEST_SUBTASKS` is `0`, `false`, `off` or `no` | Run files as Luchta subtasks when Luchta offers them. |
| `subtaskBatch` | `1` | How many files with `subtaskWeight` 1 and the same kind may share one subtask. |
| `tracePath` | `LUCHTA_TEST_TRACE` | File to append the worker's scheduling events to, as JSON lines that `scripts/sched-trace-analyze.py --local-trace` reads. This isn't Luchta's own [scheduling trace](#scheduling-trace) (`LUCHTA_SCHED_TRACE`). |
| `unrecognized` | `"fail"` | What to do when no runner covers a command: `"fail"` the task, or `"pass"` over the command and run the rest. |
| `onStage(event)` | | Called at the start and end of the `discovery` and `execution` stages, with `{ stage, phase, task }`. `phase` is `"start"` or `"end"`, and an end event adds `durationMs` and `ok`, which is `false` if the stage threw or a file failed. A task that fails in discovery has no execution events. An error the hook throws is printed and doesn't fail the task. If it returns a promise, the end of the stage isn't reported and the task doesn't go on until that promise settles, so it must settle. |
| `env` | `process.env` | Where the three variables are read from, once, when the worker is created. |

The variables come from the worker process's environment, not from a task's
`env`:

| Variable | Effect |
|---|---|
| `LUCHTA_TEST_CONCURRENCY` | A positive integer for `concurrency`. Other values are ignored. |
| `LUCHTA_TEST_SUBTASKS` | `0`, `false`, `off` or `no` turns subtasks off. |
| `LUCHTA_TEST_TRACE` | Path for `tracePath`. |

##### How the script is read

No shell runs the script. The worker splits it into commands at `&&`, `||`, `;`,
`|`, `&` and newlines outside quotes, and expands `$NAME`, `${NAME}` and
`${NAME:-default}` from the task's environment. It follows references to other
scripts in the same `package.json`:

- `yarn x`, `yarn run x`, `npm run x`, `npm test` and `npm t`. Extra arguments go
  to the last command of the referenced script. npm passes on the words after the
  script's name, except its own flags, and everything after `--`.
- `run-s` and `run-p`, including `prefix:*` (one more `:` segment) and
  `prefix:**` (any number).

It follows a reference to `npm` or `yarn` only if every flag on it is one of
`-s`, `--silent`, `-q`, `--quiet`, `-d`, `--verbose` and `--if-present`. With any
other flag, such as `--workspace`, `--prefix` or `--cwd`, the script may be
another package's, so the command stays as it is and no runner covers it. Flags
after `--` (npm) or after the script's name (Yarn) are arguments of the script.

For `run-s` and `run-p` the flags are `-c`, `--continue-on-error`, `-l`,
`--print-label`, `-n`, `--print-name`, `-s`, `--silent`, `--aggregate-output` and
`--max-parallel`. Short flags can be combined, as in `-cs`. With any other flag,
such as `--race`, the command stays as it is. So does a reference back to a
script that is already being read.

This syntax isn't supported:

- Command substitution (`$(...)` and backticks) and redirects (such as `> out.txt`
  and `2>&1`).
- Any other `${...}` than the two above, such as `${NAME-default}`, and a default
  that holds a quote, a backslash or another expansion.
- Quotes that don't end.
- An unquoted variable joined to quoted text, as in `"test/"$NAME`, when its value
  has blanks that a shell would split it at.
- Every command after one that only sets variables, as in
  `DIR=test; node --test "$DIR/*.js"`. Set `DIR` in the task's `env` instead.
- Arguments for a script that doesn't end in a command, but in a comment, `;`,
  `&`, a newline or an assignment. They wouldn't reach the command before it.

A command that has one, or that was reached through a reference that has one,
isn't covered by the `node:test` runner, so the task fails and names the command
and the syntax. Quoted and escaped text is fine, except for an expansion in double
quotes, which a shell would still do. Subshells aren't understood either. A `#` at
the start of a word starts a comment, as in a shell.

The commands only say which files to run and how. All their files are scheduled
together, so `&&`, `||`, `;`, `|` and `&` don't order them or stop one because
another failed.

Every command must be covered by a runner. Otherwise the task fails before
anything runs and names the command, so that a task can't pass having skipped
part of its script. With `tsc && node --test`, move the type check into a task
of its own. `unrecognized: "pass"` skips `tsc` instead, and the type check then
doesn't run at all in this task.

##### The `node:test` runner

`nodeTestRunner` covers a command whose first word is `node` and that has
`--test` among Node's own options, before the first other argument. So
`node --test` is covered and `node build.js --test` isn't, nor is one with
`--run`, `--eval` or `--print`. `yarn node` counts as `node`, but the files still
run without Yarn.

The arguments after the options are file names or globs, matched as
`node --test` matches them, and without arguments the runner looks where
`node --test` looks. A command that only names files that don't exist fails the
task, as it does in Node, and `{a,b}.test.js` counts as naming two files. A
command or a runner that finds no files, such as when a glob matches nothing, says
so in the task's output, and that alone doesn't fail the task. Files under
`node_modules` are left out, but this and the `exclude` option don't apply to the
paths a custom `files` option returns.

Each file runs as `node --test <file>` using the Node binary that runs the
worker. The command's other Node options, such as `--import`, `--test-timeout`
and `--test-name-pattern`, are passed to each file's process. These are not,
because the worker does that work itself: `--test-reporter`,
`--test-reporter-destination`, `--test-concurrency`, `--test-shard` and
`--watch`. So a script that shards its tests runs all of them. A coverage
threshold (`--test-coverage-lines`, `-branches` or `-functions`) fails the task,
because thresholds aren't supported.

Some options only mean something when all the files run together, so the runner
doesn't cover a command that has one of them, and says which it is:
`--test-isolation=none` (or `--experimental-test-isolation=none`),
`--test-rerun-failures` and `--test-global-setup`.

A file fails if Node exits with 0 without having run it, as it does for
`node --test --version`.

With `.pnp.cjs` in the workspace root (the directory with `yarn.lock`), the
runner adds it to each process's `NODE_OPTIONS`, along with `.pnp.loader.mjs` if
that exists too. With the loader, Node prints two `ExperimentalWarning` lines
for every file. To silence them, have `fileOptions` set `NODE_NO_WARNINGS=1`.

All options are optional:

| Option | Default | Meaning |
|---|---|---|
| `name` | `"node-test"` | The runner's name, and the kind of a file `classify` gives none. |
| `covers(command, task, isNodeTest)` | `isNodeTest` | Which commands to run. `isNodeTest` is the answer of the default check: a `node` or `yarn node` command with `--test`, no [unsupported syntax](#how-the-script-is-read) and none of the options above that need all files in one run. When a command you cover holds syntax the worker can't follow, its assignments reach the child as written, and `fileOptions` can override them through `env`. |
| `files(command, task)` | As `node --test` | The test files, absolute or relative to the package. Required, with `nodeArgs`, when `covers` accepts a command with unsupported syntax; without them the task fails. |
| `exclude` | `[]` | Globs to leave out when the runner finds files itself. |
| `nodeArgs` | The command's | Node options for every file, or a function of `(command, task)`. Replaces the command's. |
| `classify(file, task, command)` | | Returns `{ kind, weight, subtaskWeight }` for a file, all optional. `command` is the command in `task.commands` that the file came from. |
| `fileOptions(file, task, { kind, command })` | | Called just before a file runs, with the kind it was scheduled as and the command it came from. Returns extra `nodeArgs` and `env`, and a `timeoutMs` that replaces `fileTimeoutMs`. |
| `weight` | `1` | Weight of a file `classify` gives none. |
| `fileTimeoutMs` | `600000` (10 minutes) | A file that runs longer is killed and fails. `Infinity` means no deadline. |
| `childEnv` | `"task"` | `"worker"` puts the task's environment on top of the worker's own. |
| `coverage` | | See [Coverage](#coverage). |

`weight` is what a file costs in the worker's own queue. `subtaskWeight` is what
it costs in Luchta's budget, and defaults to `weight`. Both are positive
integers.

##### Child environment

A test process gets the task's environment and nothing from the worker's: the
variables you declare for the task, plus the
[passthrough whitelist](#strict-mode--passthrough-whitelist). Assignments in the
script, such as `TZ=UTC node --test`, apply on top. The processes aren't started
through Yarn or npm, so `node_modules/.bin` isn't added to `PATH` and `npm_*`
variables aren't set. Declare what your tests read in the task's `env`, or set
`childEnv: "worker"`, keeping in mind that the worker's variables don't count in
the task's cache key.

##### Output and reports

A test file's stdout and stderr appear in the task's output as they're written.
A line over 65536 bytes is cut to its first 4096 bytes.

When a test file's process ends, whatever it left running in the background is
killed. A process that made a process group of its own, such as one started with
`detached: true` or `setsid`, escapes this, and the kill at a deadline or on
shutdown too.

The task attaches `report.ctrf.json`, for failed tests too:

```bash
luchta logs test:node --package my-package --file report.ctrf.json
```

Test names in it start with the file's path, relative to the directory with
`yarn.lock`, or to the package if there is none. `skip` and `todo` tests are
reported as skipped, and a failing `todo` test doesn't fail its file. A skipped
suite, whose tests don't run, is reported as one skipped test.

##### Coverage

The runner collects coverage when a covered command has
`--experimental-test-coverage`, or when `COVERAGE` is set to anything but an
empty string, `0` or `false`, either by the command (`COVERAGE=1 node --test`) or
in the task's environment. The command's value wins, so `COVERAGE=0 node --test`
turns it off even when the task sets `COVERAGE=1`. It writes one Istanbul
`coverage/node-test/coverage-final.json` per package. Every Node release the
runner supports has the coverage options it uses
(`--test-coverage-include` and `--test-coverage-exclude` arrived in 22.5.0).

The `coverage` option takes:

| Option | Default | Meaning |
|---|---|---|
| `enabled(task)` | The rule above | Whether to collect coverage for a task. |
| `include` | The command's `--test-coverage-include` | Globs of files to report. |
| `exclude` | The command's `--test-coverage-exclude` | Globs of files to leave out. |
| `directory` | `"coverage/node-test"` | Where to write, relative to the package and inside it. |

The runner deletes `directory` before writing to it, so don't point it at a
directory that holds anything else. A directory that isn't inside the package,
once symlinks are followed, is neither deleted nor written to.

Add `coverage/node-test/**` to the task's `outputs`, and declare `COVERAGE` in
its `env` if you use the variable. Restoring the file from cache needs the
[shared build cache](#shared-build-cache).

Failing to collect or write coverage doesn't fail a task; the task's output says
what went wrong. If no file produced any, nothing is written and an older report
is deleted. Two covered tasks of one package write the same file, so the last to
finish wins. When different test files load different functions or branches that
share a source line, the merged counts for that line are approximate.

##### Writing a `TestRunner`

A runner turns the commands it recognizes into units, usually one per test file.
This one runs each `bats <file>` command:

```typescript
import { join } from "node:path";
import type { TestRunner } from "@dobesv/luchta-workers/test-runner";

export const batsRunner: TestRunner = {
  name: "bats",
  plan(task, ctx) {
    const commands = task.commands.filter(
      ({ words, unsupportedSyntax }) => words[0] === "bats" && !unsupportedSyntax,
    );
    if (commands.length === 0) return undefined;
    const { cwd, env } = task.target;
    return {
      commands,
      units: commands.map((command) => {
        const file = join(cwd, command.words.at(-1) ?? ".");
        return {
          file,
          kind: "bats",
          async run({ runChild }) {
            const started = performance.now();
            const { code, error } = await runChild("bats", command.words.slice(1), {
              cwd,
              env: { ...env, ...command.assignments },
              timeoutMs: 60_000,
            });
            const passed = code === 0;
            return {
              file,
              passed,
              tests: [
                {
                  name: "bats",
                  status: passed ? "passed" : "failed",
                  message: error?.message,
                },
              ],
              durationMs: performance.now() - started,
            };
          },
        };
      }),
      finish(results) {
        const passed = results.filter((result) => result.passed).length;
        ctx.stdout(`bats: ${passed} of ${results.length} files passed`);
      },
    };
  },
};
```

Add it to the worker with `runners: [nodeTestRunner(), batsRunner]`. `bats` has
to be on the task's `PATH`, and `node_modules/.bin` isn't added to it.

- `plan(task, ctx)` returns `undefined` when the script has nothing for this
  runner. Otherwise `commands` must be the objects from `task.commands` that the
  runner covers, not copies. A command two runners cover runs twice. Leave out a
  command with `unsupportedSyntax`, which names shell syntax the worker doesn't
  understand, unless the runner can do without the command's exact words.
- A unit's `file` is an absolute path. Its `weight` and `subtaskWeight` default
  to 1 and to `weight`, and can be at most 4294967295.
- Start processes with `ctx.runChild(cmd, args, options)`, which streams their
  output to the task, kills them on shutdown and never rejects. It resolves to
  `{ code, signal, error, pid, stderr }`, where `stderr` holds the last 20
  stderr lines your callback didn't take. Its options are:
  - `cwd`: the process's directory.
  - `env`: the process's whole environment.
  - `timeoutMs`: kill the process after this long, at least 1 and at most
    2147483647. `code` is then 1 and `error` says it timed out. `Infinity`, or
    leaving it out, means no deadline.
  - `onStdoutLine(line)` and `onStderrLine(line)`: called with each line of
    output, to parse it. Return `true` to take the line, which keeps it out of
    the task's output (and out of `stderr`). A line over 65536 bytes doesn't reach
    the callback; the task's output and `stderr` get it cut.

  It resolves when the process has ended and closed its output. Once the process
  is killed, for running too long or on shutdown, it resolves within about two
  seconds, even if a descendant in another process group holds that output open.
  A process ended by a shutdown never counts as successful: `code` is not 0 and
  `error` says it was cancelled, whatever it exited with. The same goes for one
  whose output callback throws, with what it threw as `error`.
- A unit whose `run` throws, or resolves to something that isn't a file result,
  is reported as failed. So is one with a failed test, whatever its `passed` says.
  The other units still run.
- `run` must settle soon after `ctx.signal` aborts. Units that haven't started
  by then are reported as failed without running.
- `finish(results)` is called once for every plan `plan` returned, with the
  results of that plan's units in no particular order, or with `[]` if the task
  failed before any ran. Release what the plan holds here. An error it throws is
  printed and doesn't change the exit code.
- `slot` limits how many packages use something expensive at once. Create one
  with `createPackageSlots(limit)`, where `limit` is a positive integer, keep it
  on the runner, and return the same object from every plan. A package that needs
  several slots takes them in one order for the whole worker, that of `runners`
  when they were first used. A package waits for its slot after `plan`, so open the
  expensive thing when the first unit runs and close it in `finish`. When files
  run as subtasks, a package gives its weight back to Luchta while it waits.
- `ctx.scheduler` is for a runner that keeps processes of its own, such as a
  pool. `concurrency` is the capacity of the worker's queue, and
  `heldSubtaskWeight()` is the weight of the subtasks Luchta has granted that are
  running now, across all packages. Those don't go through the queue, so let a
  pool grow to the sum of the two, and call the function each time you need a
  process.
- A runner may also have `purge()`, called while the worker is idle, and
  `shutdown()`, called before it exits. The runners' hooks are called one at a
  time in the order of `runners`, each after the one before has settled, even if
  it failed. If one runner's `shutdown` needs a service that another stops, list
  it first.

A worker process serves many tasks, so keep per-task state in the plan and
anything shared in the runner object, made by a factory function, instead of in
module variables.

###### Testing a runner

`createRunnerTestContext` from `@dobesv/luchta-workers/testing` gives you the
`task` and `ctx` that the worker would pass to your runner for a package, so you
can test the runner without a worker:

```typescript
import assert from "node:assert/strict";
import { test } from "node:test";
import { createRunnerTestContext } from "@dobesv/luchta-workers/testing";
import { batsRunner } from "./bats-runner.ts";

test("runs the package's bats files", async (t) => {
  const { task, ctx, stdout } = await createRunnerTestContext({
    cwd: "fixtures/bats-package",
    env: { PATH: process.env.PATH ?? "" },
    signal: t.signal,
  });
  const plan = await batsRunner.plan(task, ctx);
  assert.ok(plan);
  const results = await Promise.all(plan.units.map((unit) => unit.run(ctx)));
  await plan.finish?.(results);
  assert.ok(results.every(({ passed }) => passed));
  assert.equal(stdout.at(-1), "bats: 1 of 1 files passed");
});
```

`cwd` is a directory with a `package.json`. The task runs its `test` script
unless you pass `script`, and its environment is only what you pass as `env`.
`ctx.runChild` starts real processes, and aborting `signal` kills them. `stdout`
and `stderr` hold the lines written so far by the runner and its processes,
without the ones an `onStdoutLine` or `onStderrLine` callback took.
`concurrency` sets `ctx.scheduler.concurrency`, which is 1 by default.

##### Limits

- The worker is supported on Unix only.
- Every test file runs in a process of its own, so files can't share state and
  each pays Node's startup time.
- Only a `node:test` runner is included. For Jest or another test tool,
  [write a `TestRunner`](#writing-a-testrunner).
- npm's `pre` and `post` scripts aren't run.
- With `--test-isolation=none` in the script, output that doesn't end in a
  newline can leave a test's result out of the report, though the file still
  passes or fails correctly.

#### Standard Worker Binaries

Standard worker binaries are resolved via `PATH`. They ship inside each release archive alongside the `luchta` binary. Add the extraction directory to your `PATH` so Luchta can locate them.

- **luchta-tsc-worker** is a high-performance TypeScript/tsc worker built from an in-tree vendored and patched [TypeScript](https://github.com/microsoft/TypeScript) (see [Patch Maintenance](#patch-maintenance) above).

  **Inputs:** For this worker and `luchta-tsrs-worker`, the task's cache covers `package.json`, `tsconfig.build.json` and `tsconfig.json` in the task's `cwd`, the configs they extend inside that directory, and their `include` patterns (`src/**` if they have none), plus whatever the task lists in [`inputs`](#input-pattern-prefixes). `package.json` is there because its `imports`, `exports` and `type` affect compilation, but any edit to it reruns the task, including to `version` or `scripts`. A config extended from outside the package isn't added, so list it yourself (for example `#tsconfig.base.json`).

  ##### luchta-tsrs-worker (experimental)

  `luchta-tsrs-worker` is an alternative in-process TypeScript worker written in Rust. It embeds `oxc-project/tsrs`, a Rust port of `tsgo` targeting TypeScript 7.1.0-beta. It is experimental and opt-in.

  To switch from `luchta-tsc-worker`, configure `workers.tsc` in your `luchta-config.*`:

  ```typescript
  workers: {
    tsc: 'luchta-tsrs-worker',
  }
  ```

  When wrapping the worker with `luchta-yarn-filter`, pass it after `--`:

  ```typescript
  workers: {
    tsc: 'luchta-yarn-filter -- luchta-tsrs-worker',
  }
  ```

  **Yarn PnP support:** Supports `.pnp.cjs` manifests (both inline and split data) and reads packages directly from zip archives in `.yarn/cache`. Manifests are cached across tasks and reloaded when files change.

  **Known divergences from `luchta-tsc-worker`:**
  - Diagnostic formatting follows TypeScript 7.1.0-beta rather than the Go worker's vendored compiler commit, so diagnostic wording and category labels may differ slightly.
  - Identifiers accept Unicode 16 and 17 characters (tsrs uses relaxed `unicode-id-start` tables).
  - PnP config resolution resolves valid bare package `extends` clauses (including inside zip archives), but missing bare config extends targets fall back to ancestor directory lookups instead of failing immediately at parse time; a typo'd bare `extends` silently takes the same fallback path.
  - Optional peer dependencies without explicit peer requests are not filtered out of package identity keys.
  - Declaration emit can report TS2883 ("inferred type ... cannot be named") where `luchta-tsc-worker` succeeds:
    (a) an exported inferred type references a package listed only in `devDependencies` (TypeScript 7.1 excludes `devDependencies` when deciding which packages a declaration may import; the Go worker's older compiler doesn't), and
    (b) under PnP, an inferred type needs a package the workspace doesn't declare itself (the Go worker emits an import that consumers can't resolve). Fix: add an explicit type annotation or declare the dependency.
- **luchta-ast-grep-worker** scans source files in-process using the custom rules in `sgconfig.yml`. Inline `ast-grep-ignore` comments have the same next-line, same-line, file-level, and rule-specific suppression semantics as the ast-grep CLI, and suppressed matches are also excluded from `--fix`. The task's cache covers `package.json`, `**/*`, `.gitignore`, and the `sgconfig.yml` and rule files inside the task's `cwd`, plus whatever the task lists in [`inputs`](#input-pattern-prefixes). A config or rule directory in a parent directory isn't added, so list it yourself (for example `#sgconfig.yml` and `#rules/**`). A `!` pattern also excludes files from the worker's own patterns. It only affects the cache; excluded files are still scanned.
- **luchta-yarn-worker** runs `package.json` scripts for Yarn Plug'n'Play
  projects. The task's `command` is the script name (defaulting to the task
  name); anything after it is appended to the script as extra arguments.

  By default the worker runs the script **directly**: it reads `.pnp.cjs` /
  `.pnp.data.json` from its working directory (the workspace root), computes
  the environment Yarn would inject (`PATH` with the bin shims for the
  workspace and its direct dependencies, `NODE_OPTIONS` with the PnP loader,
  `PROJECT_CWD`, `INIT_CWD`, `npm_package_*`, `npm_lifecycle_event`,
  `npm_config_user_agent`, plus `.env.yarn`), and executes the script body as
  `bash -c` the same way Yarn 6 does. No `yarn` process is spawned per task,
  which saves the Node startup time and memory of each invocation.
  The bin shims are written once per workspace into a per-user,
  content-addressed directory under the OS temp dir (`luchta-yarn-bin-<uid>`)
  and reused across runs; the shim set is recomputed whenever the manifest, the
  workspace `package.json`, or `PATH` changes.

  Direct mode is strict: if the manifest is missing (not a PnP project, or the
  worker is not running from the project root), the script is not declared,
  `bash`, `node`, or `yarn` are not on `PATH`, or the platform is Windows, the
  task fails with a message naming the reason. Yarn plugins that customize the
  script environment are not consulted. This breaks two configurations until
  they pass `--no-direct`: projects using the `node-modules` linker (no
  `.pnp.cjs` is produced), and tasks whose `command` is a yarn CLI command
  rather than a `package.json` script (for example `install`, `dlx`, or `run
  build`). Pass `--no-direct` to fall back to invoking `yarn workspace <pkg>
  <command>` (or `yarn <command>` at the root) for every task. To mix both,
  define two workers and point tasks at either:

  ```typescript
  workers: {
    yarn: 'luchta-yarn-worker',
    'yarn-cli': 'luchta-yarn-worker --no-direct',
  }
  ```

  Scripts run under `bash`, not Yarn Berry's portable shell, so an unquoted
  `**` glob expands like bash's `*` unless `globstar` is enabled in the script.
  In direct mode `command` is `<script> [args]`, not a shell line: the first
  token names the `package.json` script and the rest are appended as literal
  extra arguments, so shell syntax (pipes, redirects, `&&`) in `command` is
  not interpreted. Worker-reported detected inputs/outputs replace declared
  cache patterns for next run decisions; the yarn worker always adds
  `package.json` to detected inputs so script changes invalidate cache
  entries. Before this change the worker always went through `yarn` to get
  that environment; direct mode reproduces it instead.
- **luchta-bash-worker** runs arbitrary commands via `sh -c`, useful for
  tasks that don't need Yarn workspace wrapping.

#### oxc Workers
Luchta bundles three in-process workers built on the oxc toolchain (git-pinned to rev `7bf68f70`, tagged `apps_v1.83.0`/`oxlint_v1.83.0`/`oxfmt_v0.68.0`). All share the same limitations and upgrade cadence.

**Shared limitations:**
- Unix-only as resident workers: the engine only runs these as resident workers on Unix. Binaries ship on all platforms but Windows usage requires spawning per-task.
- Upgrade cadence: all `oxc_*` crates move together to one main rev. Bumping requires re-verifying APIs since oxc main churns.

---

- **luchta-oxlint-worker** lints JavaScript/TypeScript files using `oxc_linter` and emits a SARIF report. Configure it in your `luchta-config.*` script:

  ```typescript
  workers: {
    oxlint: {
      command: "luchta-oxlint-worker",
      env: { OXLINT_OPTS: "--fix" }   // optional
    }
  }
  ```

  **Options via `OXLINT_OPTS`:**
  - `--fix` — Autofix in place (same as oxlint CLI).
  - `--suppress-all` — Write `oxlint-suppressions.json` for all active violations.
  - `--prune-suppressions` — Remove stale suppression entries.
  - `--quiet` — Suppress stdout output.

  **Suppressions:** The worker reads/writes `oxlint-suppressions.json` in the task's working directory. The file format is byte-compatible with the oxlint CLI and IDE integrations.

  **SARIF report:** After linting, the worker emits `oxlint.sarif` (`application/sarif+json`). Retrieve it with:
  ```
  luchta logs --file oxlint.sarif
  ```

  **Config discovery:** Finds `.oxlintrc.json` or `.oxlintrc.jsonc` by walking ancestor directories from the task's `cwd`. JavaScript/TypeScript config (`oxlint.config.ts`) is not supported.

  **Inputs:** The task's cache covers `package.json`, `src/**`, `.oxlintrc.json`, `.oxlintrc.jsonc`, `.gitignore`, `.ignore`, `.oxlintignore` and `oxlint-suppressions.json` in the task's `cwd`, plus whatever the task lists in [`inputs`](#input-pattern-prefixes). The worker doesn't add a config found in a parent directory or source files outside `src/`, so list those yourself, along with any `--config` file not named above. A `!` pattern also excludes files from the worker's own patterns. It only affects the cache; excluded files are still linted.

  For example:

  ```typescript
  tasks: {
    lint: {
      worker: "oxlint",
      cache: {},
      inputs: ["#.oxlintrc.json", "scripts/**", "!src/generated/**"]
    }
  }
  ```

  **Type-aware linting:** Supported via the external `oxlint-tsgolint` binary.
  - **Enable:** Set `options.typeAware: true` (and `typeCheck`) in `.oxlintrc`, or use `OXLINT_OPTS="--type-aware --type-check"`.
  - **Prerequisite:** The `oxlint-tsgolint` binary must be installed (e.g. `npm i -D oxlint-tsgolint`). It is a user-installed runtime dependency, not shipped by Luchta.
  - **Graceful Fallback:** If the binary is missing when requested, the worker logs a warning and continues with regular non-type-aware linting.
  - Findings are merged into the same SARIF report and exit code.

---

- **luchta-oxc-transform-worker** transpiles TypeScript/JavaScript (babel replacement). It transforms `src/**` to `dist/<envName>/**/*.js` and reports outputs for caching.

  ```typescript
  workers: {
    "oxc-transform": {
      command: "luchta-oxc-transform-worker"
    }
  }
  ```

  **Environment resolution:** The output directory `dist/<envName>` is derived from the task id: `build:<env>` → `<env>`, else `js`.

  **Behavior:**
  - Transpiles `src/**` → `dist/<envName>/**/*.js`.
  - Reports all output files for cache tracking.
  - Removes stale outputs on re-run (files no longer produced are deleted).

  **Source maps:** Supported. The worker emits a `<name>.js.map` next to each transpiled `<name>.js` and appends a `//# sourceMappingURL=` comment. The `.map` files are included in the worker's reported outputs for cache tracking.

---

- **luchta-swc-transform-worker** transpiles TypeScript/JavaScript via SWC (babel/swc-cli replacement). It transforms `src/**` to `dist/js/**/*.js` and reports outputs for caching.

  ```typescript
  workers: {
    "swc-transform": {
      command: "luchta-swc-transform-worker"
    }
  }
  ```

  With no flags it honors `.swcrc` when present (crawls up from each source file, SWC-CLI parity), otherwise built-in defaults (TS + JSX strip, target es2022, sourcemaps on) and writes to `dist/js/`. For deterministic built-in `es2022` when you are not using a `.swcrc`, pass `--no-swcrc`. Coexists with `oxc-transform` as an alternative.

  **SWC-CLI-style config flags** (set per task via the `command` string) let you drive SWC programmatically instead of via `.swcrc` — useful for multi-env (browser/node) builds:

  ```typescript
  workers: {
    "swc-transform": { command: "luchta-swc-transform-worker" }
  }
  // then per build task, e.g.:
  //   command: "--no-swcrc --env-name node --out-dir dist/node --config-file swc.config.json
  //             -C jsc.transform.react.runtime=automatic -C module.type=commonjs"
  ```

  - `--no-swcrc` — disable `.swcrc` discovery (use flags/defaults only).
  - `--config-file <path>` — read a package-relative config file (`.swcrc` format); combine with `--no-swcrc`. Use `--config-file '#<path>'` for a workspace-root-relative shared config, tracked precisely as a cache input.
  - `-C, --config <key=value>` (repeatable) — set nested SWC config by dotted path, JSON-coerced. E.g. `-C jsc.transform.react.runtime=automatic`, `-C module.type=commonjs|es6`, `-C jsc.target=es2022`, `-C env.mode=entry -C env.coreJs=3.30`. Array-valued config (e.g. WASM plugins) and browserslist `env.targets` are better set via `--config-file`.
  - `-d, --out-dir <dir>` — output directory (relative to cwd), default `dist/js`. Use distinct per-task values (e.g. `dist/browser`, `dist/node`) for multi-env builds.
  - `--env-name <name>` — sets SWC's env name (CLI parity).
  - `--source-maps <true|false>` — external source-map mode; `inline` and `both` are treated as `true`.

  Note: `env` (preset-env) and `jsc.target` are mutually exclusive in SWC; when an `env` block is present the worker omits the default `jsc.target`.

  **Behavior:**
  - Transpiles `src/**` → `<out-dir>/**/*.js` (default `dist/js/`).
  - Reports all output files for cache tracking.
  - Removes stale outputs on re-run (files no longer produced are deleted).
  - Copies non-transformable assets (e.g., `.json`, `.css`) to output directory.

  **Source maps:** Supported. The worker emits a `<name>.js.map` next to each transpiled `<name>.js` and appends a `//# sourceMappingURL=` comment. The `.map` files are included in the worker's reported outputs for cache tracking.

---

- **luchta-oxfmt-worker** formats JavaScript/TypeScript files using oxc's formatter. By default, it formats in place.

  ```typescript
  workers: {
    oxfmt: {
      command: "luchta-oxfmt-worker",
      env: { OXFMT_OPTS: "--check" }   // optional
    }
  }
  ```

  **Options via `OXFMT_OPTS`:**
  - `--check` — Check mode: reports unformatted files and exits nonzero without writing. Without this flag, files are formatted in place.

  **Config discovery:** Finds `.oxfmtrc.json` or `.oxfmtrc.jsonc` by walking up from the task's `cwd`. If no config is found, it uses oxfmt defaults.
  - **Supported fields:** `useTabs`, `tabWidth`, `printWidth`, `endOfLine` (lf|crlf|cr), `singleQuote`, `jsxSingleQuote`, `semi`, `trailingComma` (all|es5|none), `bracketSpacing`, `bracketSameLine`, `arrowParens`, `quoteProps`, `singleAttributePerLine`, `objectWrap`, `htmlWhitespaceSensitivity`, `experimentalOperatorPosition` (`"start"`|`"end"`), `jsdoc` (boolean or object with 11 fields), `sortImports`/`experimentalSortImports` (boolean or object), `overrides`, `ignorePatterns`.
  - **Recognized but not applied:** `insertFinalNewline`, `embeddedLanguageFormatting`, `sortTailwindcss` (when truthy) emit an informational notice; `proseWrap`, `svelte`, `vueIndentScriptAndStyle`, `sortPackageJson` are silent (apply only to non-JS/TS file types).
  - **Unsupported fields:** Genuinely unknown fields (not in oxfmt's schema) emit an "unsupported" warning and are ignored.

#### Wrapper & Filter Workers
Luchta provides a set of composable wrapper workers that can be chained using
`--` to add laziness or conditional pruning to any worker. Each wrapper spawns
the next stage in the chain as a child process and forwards the JSONL protocol.
Composition works from left to right; the rightmost stage is the real worker.
Pruning is silent. Wrapper stages preserve worker protocol multiplexing, so
independent resolve and run requests can remain in flight concurrently through
the entire chain.

- **luchta-lazy-worker -- <delegate...>**
  Answers `resolve` with `Accept` immediately without starting the delegate.
  Spawns the delegate only on the first `Run` request and reuses it thereafter.
  Useful for deferring expensive worker startup until a task actually runs.
- **luchta-file-exists-filter <glob>... -- <delegate...>**
  During `resolve`, prunes the task unless at least one of the provided file
  globs matches a file within the task's directory (OR semantics).
- **luchta-yarn-filter [--script NAME]... [--dependency NAME]... -- <delegate...>**
  Prunes tasks based on `package.json` content. All conditions must be met (AND):
  - Default: Prune unless a script matching the task name exists.
  - `--script NAME`: Prune unless the specified script name(s) exist.
  - `--dependency NAME`: Prune unless the specified package(s) are present in
    `dependencies` or `devDependencies`. If only `--dependency` is used, the
    default script check is skipped.
- **luchta-command-filter <predicate cmd...> -- <delegate...>**
  Runs the provided predicate command in the task's directory during `resolve`.
  If the command exits with code 0, the task is kept; otherwise, it is pruned.
  Predicate output is kept off the protocol stdout.

**Example: A complex worker chain**
This example only runs the Babel worker if `package.json` has a `babel`
dependency, a `babel.config.*` file exists, and the worker startup is deferred
until needed:

```typescript
workers: {
  babel: {
    command: "luchta-yarn-filter -- luchta-file-exists-filter 'babel.config.*' -- luchta-command-filter jq -e '.dependencies.babel' package.json -- luchta-lazy-worker -- yarn workspace luchta-workers luchta-babel-worker"
  }
}
```

> **Note:** Stay-resident workers and filters are supported on Unix only.


### Build Cache
Luchta build cache is **opt-in** per task via `cache: {}`. Cached task skips only when prior run succeeded and all cache inputs still match: task spec, significant env, selected package dependencies (external lockfile closures and workspace manifests/closures), dependency-task output hashes, declared or worker-detected inputs, and outputs.

- **Ordering tasks (#336):** a task with no worker and no command never runs, so
  it has no outputs to hash. It contributes a hash derived from the output
  hashes of its own `dependsOn`, recursively, so an upstream output change
  invalidates dependents through any depth of such tasks. `luchta why` on one
  reports the dependency state it was last resolved against, so a chain of them
  can be walked down to the task that actually rebuilt.
- **Workspace and Transitive Dependencies:** Cache hashing, `luchta why`, `luchta await`, and `--since` track both workspace dependencies (their built-in entry-point and resolution `package.json` fields and external dependency closures, including `devDependencies`, recursively, with or without `yarn.lock`) and the **full transitive closure** of external package dependencies from `yarn.lock`, with a few [exceptions](#untracked-path-dependencies). Any other transitive dependency's resolved-version change or upstream `exports` change busts the cache, even when the direct specifier is unchanged. Lockfile cycles are handled silently. Watch mode compares the same pairs when `yarn.lock` or a workspace `package.json` changes, and reruns the packages whose pairs differ. When `yarn.lock` appears, disappears, can't be parsed, or parses again, it reruns all of them. See [`dependencies` Filtering and Recipes](#dependencies-filtering-and-recipes).
- **Changes During a Watch Rerun:** A change made while `luchta watch` is running tasks interrupts the rerun. The next one continues with the requested tasks that were left, even if the change itself concerns none of them.
    - After two interruptions the next rerun goes to the end, and later changes wait for it. That keeps a task that writes files it doesn't declare from interrupting its dependents forever. An edit that selects everything that was left starts a fresh rerun that can be interrupted again, so repeated saves of one package don't wait. With `-T`, root tasks are part of every rerun, so there the third save in a row does wait.
    - Once a task fails, nothing is continued, whether or not the rerun was interrupted too. The next rerun covers the packages your next edit selects, the packages that depend on them, and whatever those need. To run a package that was skipped, edit it or a package it depends on. If it has never run, watch mode doesn't know its inputs yet, so edit a dependency that has run (the one that failed counts), or restart watch mode. The same goes for a package you edit during its first run if that rerun could no longer be interrupted.
- **Watch Mode Limits:** A new file that matches only a wildcard input outside the package, such as `shared#src/**`, isn't noticed until something else reruns the task. Watch mode also keeps rerunning if an uncached task writes a file in a package's directory on every run, even with the same bytes, that file is one of the package's inputs, and rerunning the package runs the writer again. That's the case if the writer belongs to the same package or to one it depends on. To stop that, cache the writer, or declare the file as an output of the task that reads it. The same happens, without any edit, when a task writes different content on every run to a file that a dependent lists as an input from outside its own package (such as `^generated.txt`) and then fails. Caching that task doesn't help, because failed runs aren't cached. Have it write the file only once it has succeeded, or write the same content every time. If an input is a symlink and its target is deleted, watch mode doesn't notice the target coming back until something else reruns the task.
- **Watching Part of a Workspace:** An edit to a dependency's `package.json` that changes cache keys, or to an input outside a package, only starts a rerun if a requested task is affected. With `-p other`, a new `exports` target that only `app` uses leaves watch mode `up to date`. A package task is affected if its package, or one that package depends on, changed; a `dependsOn` on another package's task isn't enough. A root task is also affected through its `dependsOn`.
    - Edits to a package's own inputs, or to a root task's, don't get this check. If no requested task is affected by one, a request that names its tasks runs nothing, but one with a wildcard, such as `luchta watch 'build*' -p other`, ends watch mode with `No tasks matched filter`. This happens when a requested task reaches the edited package or root task only through `dependsOn`.
- **Dependencies that change during a run:** luchta checks a task's package dependencies again after it succeeds. If they changed while it ran, or a `package.json` or `yarn.lock` edit means luchta can no longer resolve them, the result isn't cached, and a `skipping cache write` warning says why. This doesn't fail the task, but an invalid input pattern, such as one that leaves the repository, still does. If the dependencies can't be resolved before the task starts, luchta doesn't look for a cached result either, and the warning says `skipping cache lookup and write` (with `--no-cache`, only `skipping cache write`). Uncached tasks have nothing to skip and get no warning. Changes to unrelated `yarn.lock` entries don't matter, and a task with `dependencies: []` skips the second check. `luchta logs` keeps the output of failed and uncached tasks either way.
- Default cache dir: `<workspace>/.luchta/cache`
- Override: `LUCHTA_CACHE_DIR=/abs/path`
- Disable: `LUCHTA_NO_CACHE=1` (or `--no-cache`)
- Glob inputs use the git-tracked file listing, so `.gitignore` is honored; literal (non-glob) inputs are hashed directly and are **not** filtered by `.gitignore` (an explicitly declared path is always honored). A pattern counts as a glob if it contains `*`, `?`, `[`, or `{` — see [Glob Syntax](#glob-syntax).
- Input prefixes may target repo root (`#...`), named packages (`pkg#...`, `@scope/pkg#...`), direct upstream packages (`^...`), or transitive upstream packages (`^^...`).
- `^` / `^^` inputs are wildcard-only and never error on zero matches; missing literals become `absent` entries only for bare / `#` / `pkg#` forms.
- Outputs are checked directly on disk, so missing output reruns task.
- Worker-detected inputs/outputs replace declared patterns for later cache checks.
- Inter-package outputs are not supported.
- Logs are stored in cache records; only FAILED-task logs are printed by default.

Example:
```typescript
build: {
  worker: "yarn",
  cache: {},
  inputs: ["src/**/*.ts", "package.json"],
  outputs: ["dist/**"],
  cacheFiles: [".eslintcache"],
  env: {
    NODE_ENV: { value: "production" },
    CI_JOB_ID: { input: false }
  }
}
```

`cacheFiles` declares disposable, performance-only warm state such as ESLint
or Babel caches. It requires `cache: {}` and accepts package-relative
output-style globs and exclusions. Cache files must not overlap inputs or
outputs and cannot cross a package boundary.

Cache files never make a task up to date: they are absent from input, output,
and dependency-output hashes. After local and exact shared-output misses,
Luchta restores at most one recent cache-file state before running the task.
Any matching local cache file wins and suppresses the whole shared restore.
After a successful input-stable run, cache files are captured independently
from normal outputs; an empty result records a tombstone so older warm state is
not resurrected. `--no-cache` disables both restoration and publication.



### Cache Nonce (force-busting stale cache)

The `nonce` knob lets you force-bust stale cache entries. This is useful if a task's inputs were previously under-reported (poisoning the cache) or if you need to ensure a fresh run.

Nonces are available at four scopes and are **additive**:
- **Global:** `cache: { nonce: "..." }` on the top-level `LuchtaConfig`.
- **Worker:** `cache: { nonce: "..." }` on a worker definition. Affects all tasks using that worker.
- **Task:** `cache: { nonce: "..." }` on a task definition.
- **Environment variable:** `LUCHTA_CACHE_NONCE` — an independent global 4th nonce, read once per run. See also [`--no-cache`](#disable-cache).

#### Semantics
- **Combine:** All nonces combine; changing any single one invalidates the affected scope's cache. Empty/absent everywhere has no effect.
- **Stale Entries:** Setting a nonce does NOT delete old cache entries; it changes the hash so a fresh entry is written. The local cache keeps only the most recent entry per task, so reverting a nonce is a fresh cache miss (the task re-runs) rather than restoring the old result; the shared cache may still hold a matching prior candidate.
- **Recovery (GitHub #118):** If a worker under-reports a task's inputs (a worker bug), a cache entry can be "poisoned" with wrong outputs. Fixing the worker does NOT automatically invalidate that entry unless the worker reports a `tool_version` that changes. Workers can opt in to version-based cache invalidation by reporting `tool_version` during resolve (see [Reporting tool versions for cache invalidation](#reporting-tool-versions-for-cache-invalidation)). For workers that don't report versions, or when the fix itself doesn't change the embedded tool, bump the relevant-scope `nonce` (e.g. change `nonce: "v1"` → `"v2"`), set `LUCHTA_CACHE_NONCE`, or use `--no-cache`.
- **Upgrade Note:** Upgrading to the version containing `luchta why` bumps the cache schema to V4. This triggers a one-time cache invalidation and full rebuild on the first run after upgrade, which is expected and harmless.

#### Inspection
Use `luchta logs --show-cache-nonce` to view the resolved nonce string persisted per task (shows `(none)` when no nonce is applied).

### Shared Build Cache

The shared build cache is a cross-worktree, cross-clone cache that restores task **outputs** and logs from prior builds. It can also provide advisory `cacheFiles` to tasks that still need to run. While the standard [Build Cache](#build-cache) is local to a single workspace, the shared cache allows developers and CI to reuse results across different checkouts of the same repository.

#### Concept
- **Computed Keys, Not Discovered:** Shard keys are `<YYYYMMDD>-<shard>`, derived from the UTC wall clock and a fixed shard count — never listed or walked. The previous design indexed by git commit hash, discovered by walking first-parent ancestry from `HEAD`. That never matched across pull requests, because CI builds run on feature branches and ephemeral merge commits that no other build shares (GitHub #277).
- **Input-Keyed Entries:** The cache key (`input_key`) folds in the task spec, environment, package-dependency versions, upstream task outputs, and the resolved content of the task's own inputs. Two branches that change a task's source differently land in distinct entries instead of racing for one shared slot — both stay cached and reusable, and reverting one back to the other's state is a hit, not a miss.
- **Content-Addressed Blobs:** Build outputs are compressed and stored in a deduped blob store, addressed by `outputs_hash`.
- **Read Window:** On cache lookup, Luchta concurrently fetches every shard from the last `LUCHTA_SHARED_CACHE_DAYS` UTC days (default 3) directly — `day_window * 6` key fetches, no object-store listing involved. Task restore preparation also runs concurrently. Only the chosen entry's fallback metadata and output blob are fetched; historical candidates are not downloaded eagerly.
- **Inline Restore Metadata:** Snapshots embed complete output-entry metadata when it is small (encoded form at most 16 KiB and at most 1 MiB resident) and add bounded cache-file observations. Small no-output tasks restore with no per-entry remote request; larger records use a fallback object under `entries/` (see Layout).
- **Advisory Cache Files:** Cache-file candidates use a coarse task scope that excludes resolved input contents and upstream outputs. A candidate with matching upstream outputs wins even over a newer mismatch; otherwise newest wins. Only that one immutable blob is fetched, and a missing or corrupt blob runs cold without cascading remote requests.
- **Refresh on Hit:** A cache hit re-inserts its entry into today's shard, and, with remote sync on, re-pushes that shard, so a hot entry keeps getting a fresh day stamp instead of aging out of the read window on a fixed schedule. The re-insert and the push both happen in the end-of-run flush described next, not at hit time.
- **Fail-Open Batched Writes:** Output blobs and oversized metadata are admitted to a nonblocking background worker pool. The index shard is gated behind every accepted artifact job that precedes it, then written once at the end of the cycle for all stores and refreshes. A saturated queue drops optional remote work rather than delaying task completion; a missing or partial remote artifact remains a safe cache miss. Normal draining has one total timeout budget. Interrupt and watch cancellation discard queued work immediately and force-stop rclone.
- **Remote Synchronization:** Opt-in synchronization with S3 or other object stores via `rclone`.

#### Layout
By default, the cache is stored at `~/.cache/luchta` (on Linux/macOS), under four prefixes:
- `blobs/<h0h1>/<h2h3>/<outputs_hash>.tar.zst` — Content-addressed compressed output archives.
- `cache-files/<h0h1>/<h2h3>/<state_hash>.tar.zst` — Content-addressed advisory cache-file archives.
- `snapshots/<YYYYMMDD>-<shard>/<shard_id>.postcard` — Schema-6 metadata index shards, one directory per UTC day and shard number (`00`-`05`), holding append-only content-addressed files. Shards are zstd-compressed at rest; `<shard_id>` is the BLAKE3 hash of the uncompressed shard bytes. Shards that fail to decode (including future schemas) are preserved during consolidation — they are never merged into or deleted as subsumed shards — but age-based GC can still expire them with everything else once they are older than `LUCHTA_SHARED_CACHE_GC_DAYS`.
- `entries/<h0h1>/<h2h3>/<input_key>.postcard` — Fallback metadata objects (schema 3) for entries whose metadata exceeds the inline limits. The key is the hex encoding of `input_key`, itself a BLAKE3 hash of the task spec, environment, package-dependency versions, upstream task outputs, and resolved task inputs.

`<h0h1>/<h2h3>` are the first four hex digits of the object's hash, split into two directory levels — for example `blobs/3f/a9/3fa9…e1.tar.zst`. Sharding keeps any one local directory, and any one remote prefix listing, down to a 1/65536 slice of the family, so filesystems and object stores don't have to handle a single directory with every object in it. The same relative key is used locally and on the remote. Snapshots, the per-task `.luchta/cache/` records and lock files are not sharded.

The date baked into each `snapshots/` directory name makes lifecycle rules straightforward to write: target `snapshots/<date>-*` prefixes for a given cutoff directly, no need to inspect individual object ages. `blobs/`, `cache-files/`, and `entries/` have no date in their keys, so expire those by object age instead — matching `LUCHTA_SHARED_CACHE_GC_DAYS` keeps remote retention roughly in step with local GC.

**Shard count is fixed, not configurable.** Six shards per day (`SHARED_CACHE_SHARD_COUNT`) is a wire-compatibility constant: the read set is exactly `day_window * 6` keys, computed independently on every machine. A machine writing with a higher shard count would put entries in shard numbers a machine reading with a lower count never asks for, and that loss is silent — no error, just a quieter cache. Decreasing the shard count fleet-wide is safe (the old, now-unreachable high-numbered shards just age out via GC); increasing it is not, unless every machine changes at once. That asymmetry is why it isn't exposed as an env var.

**Day window is safely tunable per machine.** Unlike the shard count, `LUCHTA_SHARED_CACHE_DAYS` only changes how far back one machine looks; it can't desynchronize writers from readers. Raise it to widen the lookback for a slow-moving repo, or lower it to cut down on shard fetches per build.

#### One-time cache reset on upgrade

Both the shard key format and the entry key derivation changed in this design. `<YYYYMMDD>-<shard>` replaces the old `<commit>` (and, briefly, `<unix_ms>-<nonce>`) discovery scheme, and `entries/<input_key>.bin` is a prefix that didn't exist before. There is no dual-read path: nothing will ever ask for an old `snapshots/<commit>/` directory or an old-format `entries/` object again. The first build against a cache that predates this change misses every prior entry and rebuilds from scratch; results accumulate under the new keys from that point on. This is deliberate and one-time — acceptable because nothing had shipped yet on the old scheme.

A later codec replacement (bincode → Postcard, #349) changed the remaining wire formats and the cache-key encodings too: run records became `meta.postcard` (schema 6), fallback metadata `entries/<input_key>.postcard` (schema 2), and snapshot shards `<shard_id>.postcard` (schema 5). Same contract: the first build after the change misses every prior entry once and then repopulates under the new names. Pre-Postcard files (`meta.bincode` records, `entries/<input_key>.bin` objects, `*.bincode` shards, `*.merged` sidecars) are never read and never crash a build, and there is no migration or manual deletion to perform. GC never collects these pre-Postcard files, so those legacy objects do not age out of local caches either — they are simply ignored until you delete them yourself (remotely, your object-store lifecycle rules still apply by age).

Hash-prefix sharding (#1196) moved `blobs/`, `cache-files/` and `entries/` objects from flat `<family>/<hash>.<ext>` keys into `<family>/<h0h1>/<h2h3>/<hash>.<ext>`, and bumped the snapshot schema to 6 and the entry metadata schema to 3 so older and newer clients ignore each other's index shards and fallback objects. The shared cache must be re-warmed once: the first build after upgrading misses every prior entry and stores results under the sharded keys. Flat objects from the previous layout are never read; local GC expires them by age like any other object, and remote lifecycle rules on the family prefixes still cover them.

If you alternate or roll back between pre- and post-Postcard Luchta binaries, give each version a separate cache root (`LUCHTA_CACHE_DIR`). Run records are versioned by filename, but `stdout.log`, `stderr.log`, and report files are not: every execution overwrites them in the same `.luchta/cache/<hash>/` directory that holds both `meta.bincode` and `meta.postcard`. A cache hit under one binary can therefore display logs and reports written by the other binary's most recent execution of the task.

#### Configuration (Environment Variables)
The shared cache is **OPT-IN** and is configured exclusively via environment variables:

- `LUCHTA_SHARED_CACHE` — Configuration mode:
    - `off` (default) — Disabled.
    - `local`, `1`, `true`, `on` — Local-only shared cache.
    - `rclone:<spec>` — Enable remote-sync via rclone, where `<spec>` is an rclone Fs base that points at a bucket and (recommended) a prefix, e.g. `rclone:my-s3:my-bucket/luchta-cache`.
- `LUCHTA_SHARED_CACHE_DIR` — Override the cache root directory.
- `LUCHTA_SHARED_CACHE_SYNC_TIMEOUT` — Maximum seconds for each normal remote operation and the total end-of-cycle upload drain. Default: `30`.
- `LUCHTA_SHARED_CACHE_GC_DAYS` — Retention period for local cache entries. Default: `14`.
- `LUCHTA_SHARED_CACHE_MAX_OUTPUT_MB` — Maximum size for a single task's normal output archive or advisory cache-file state; the two limits are applied independently. Default: `250`.
- `LUCHTA_SHARED_CACHE_DAYS` — Number of UTC days of shard history to read. Default: `3`. Deprecated alias `LUCHTA_SHARED_CACHE_HISTORY` (which counted commits, not days) is still read for one release; setting it prints a deprecation warning, and if both are set, `LUCHTA_SHARED_CACHE_DAYS` wins.

Invalid numeric values will trigger a warning and fall back to their defaults.

#### Shared cache tuning
- `LUCHTA_SHARED_CACHE_TIMEOUT_DISABLE_THRESHOLD` — Cumulative timeout threshold before disabling remote sync for the run. Successful requests do not erase earlier timeout evidence. Default: `8`.
- `LUCHTA_SHARED_CACHE_RCLONE_CONCURRENCY` — Maximum logical remote operations and background upload workers. Admission is held through complete rclone jobs, including status polling. Default: `16`.
- `LUCHTA_SHARED_CACHE_RCLONE_SUBMIT_TIMEOUT` — Bounded submit timeout for async rclone jobs. Default: `5s`.
- `LUCHTA_SHARED_CACHE_RCLONE_TRANSFERS` — rclone rcd `--transfers` setting. Default: `4`.
- `LUCHTA_SHARED_CACHE_RCLONE_CHECKERS` — rclone rcd `--checkers` setting. Default: `8`.
- `LUCHTA_SHARED_CACHE_RCLONE_JOB_EXPIRE_DURATION` — rclone rcd `--rc-job-expire-duration`; must exceed execution timeout so finished jobs are not reaped before polling completes. Default: `10m`.
- `LUCHTA_SHARED_CACHE_PUSH_QUEUE_CAPACITY` — Bounded background push queue depth. When full, producers continue immediately and optional remote cache work is dropped with one warning. Default: `256`.
- `LUCHTA_SHARED_CACHE_MIN_DURATION_MS` — Tasks whose measured execution is faster than this are not stored; semaphore wait and cache-decision time are excluded. Trusted entries below the reader's threshold are also skipped. Default: `100`.
- `LUCHTA_SHARED_CACHE_STATS` — Set to `1` to print one concise aggregate diagnostics line at the end of each run or watch cycle. It includes snapshot, inline/fallback restore, blob, byte/latency, queue, upload, and disable-reason counters. Disabled by default.

#### Remote Synchronization (S3/rclone)
Luchta can synchronize the shared cache with a remote object store (like S3, GCS, or Azure) using [rclone](https://rclone.org/).

**Needs a recent rclone.** Luchta drives rclone through a persistent `rclone rcd` daemon listening on a unix socket (`--rc-addr unix://…`), which older builds don't support. Ubuntu 24.04's packaged 1.60.1 is known not to work — the daemon exits immediately on startup. Luchta is developed and tested against 1.74.3; if your distro package is older, install from [rclone.org/downloads](https://rclone.org/downloads/).

This fails safe: when the daemon won't start, Luchta records the error, disables remote sync for the run, and the build continues against the local cache. You get no remote sharing rather than a broken build, so it's worth checking `rclone version` if remote hits never materialize.

1. **Setup:** Run `rclone config` to create and name a remote (e.g., `my-s3`).
2. **Enable:** Set `LUCHTA_SHARED_CACHE=rclone:<remote-name>:<bucket>/<prefix>`.
   - Example: `rclone:my-s3:my-bucket/luchta-cache`.
   - Luchta appends `blobs/`, `cache-files/`, `snapshots/`, and `entries/` beneath this base,
     so a dedicated bucket or prefix is recommended.
   - For S3 (and other bucket-based backends) you **must** include the bucket
     name — pointing at the bare remote root (`rclone:my-s3`) is not a valid
     write target.
3. **Credentials:** Luchta does not handle credentials directly. It uses the `rclone` binary on your `PATH` and relies on your `rclone.conf` or `RCLONE_*` environment variables.

**Resilience & Performance:**
- **Build Safety:** Remote cache problems never fail a build. Health failures disable remote access immediately; isolated timeouts fail open and count toward the configured cumulative threshold. Warnings identify the failed phase, such as snapshot download, metadata fallback, blob restore, upload preflight, artifact upload, or final flush.
- **No CAS Required:** Snapshots are stored as append-only content-addressed shards, eliminating the need for complex "Compare-and-Swap" operations on the remote store.
- **Garbage Collection:** Remote GC is not managed by Luchta. Use S3 bucket lifecycle rules or similar object store features to expire old objects under all four prefixes — `blobs/`, `cache-files/`, `snapshots/`, *and* fallback-only `entries/`. Leaving any immutable-object prefix out lets it grow without bound. Prefix-based rules on the family root (`blobs/` and so on) cover every shard below it.
  Set the `entries/` cutoff generously relative to the day window (`LUCHTA_SHARED_CACHE_DAYS`), or use last-access-based expiry if your object store supports it. A hit refreshes the current index shard, not a fallback object's timestamp. If fallback metadata expires while its index remains discoverable, the lookup safely misses and the task re-stores it.

#### Cacheability
A task is eligible for the shared cache if all the following are true:
- The task succeeded.
- Its post-semaphore execution took at least 100ms (or the configured minimum).
- Its total output size is within the `LUCHTA_SHARED_CACHE_MAX_OUTPUT_MB` limit.
- All its outputs are contained within its own package directory (outputs escaping the repository root are a hard error).

The working tree's git status plays no part in eligibility: uncommitted changes are simply reflected in the resolved input hash that makes up part of `input_key`, so a dirty and a clean build of the same task land in distinct, independently cacheable entries rather than one being excluded.

Advisory cache files apply the same success, minimum-duration, package-boundary,
and size checks independently. Normal output storage can succeed when cache
files exceed the limit, and cache-file storage can succeed when normal outputs
exceed it. An eligible empty cache-file set stores a tombstone rather than an
archive.

#### Maintenance
Luchta automatically performs throttled garbage collection of old local cache entries, snapshot shards, output blobs, and cache-file blobs (those older than `LUCHTA_SHARED_CACHE_GC_DAYS`). GC walks the two shard levels under `blobs/`, `cache-files/` and `entries/`, and removes shard directories it leaves empty. The cache is read-tolerant; if a blob or entry is missing due to GC or other reasons, it is treated as a cache miss. GC collects `.tar.zst` archives and `.postcard` entry objects by age whether they sit in shard directories or flat in the family root, so objects left over from the pre-#1196 flat layout expire like any other. Pre-Postcard files are different: `meta.bincode` records, `entries/<input_key>.bin` objects, `*.bincode` shards, and `*.merged` sidecars are never collected — they are ignored in place until removed by hand.

#### Stats
Shared cache hits are shown in the build summary: `📥 <n>`. Set `LUCHTA_SHARED_CACHE_STATS=1` for the optional per-cycle diagnostics line; normal and summary output are unchanged otherwise.

### Build Lock

Luchta uses a repo-wide exclusive build lock to ensure only one build runs per repository at a time. This prevents concurrent builds from corrupting the local cache or interfering with each other's outputs.

- **Wait Behavior:** If a second `luchta` process starts while a build is already in progress, it logs `Waiting for concurrent build ...` to stderr and waits indefinitely. You can press `Ctrl+C` to cleanly abort the wait.
- **Watch Mode:** `luchta watch` only holds the lock during an active build pass. It releases the lock while idle (waiting for file changes), allowing other `luchta run` invocations to proceed immediately.
- **Lock File:** The lock is managed via a dedicated 0-byte file at `<cache-dir>/build.lock` (by default `.luchta/cache/build.lock` or `$LUCHTA_CACHE_DIR/build.lock`).
- **Resilience:** The lock is an OS-level advisory file lock. If the process crashes, the OS automatically releases the lock. The lock file itself is intentionally never deleted, as the lock guards the file's identity (inode), not its presence on disk.

## Roadmap

- **Phase 1 (Current):** Multi-crate workspace skeleton, CI, and release tooling (nextest, knope changesets, GitHub release workflows).
- **Phase 2:** Foundation libraries (workspace discovery, lockfile parsing, graph construction, weighted parallel execution).
- **Phase 3 (Current):** Opt-in build change-detection cache (blake3 hashing, local and shared) and cross-process build locking — see "Build cache", "Shared Build Cache", and "Build Lock" above.
