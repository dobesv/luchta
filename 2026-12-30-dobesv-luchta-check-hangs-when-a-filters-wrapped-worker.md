# Filters exit promptly when their delegate can't start

## Goal
Fix dobesv/luchta#1406: `luchta check` hangs forever when a filter-wrapped worker can't be started. Expected: fails quickly and reports the delegate's spawn error.

## Repository Knowledge
- Six wrapper mains (yarn-filter, file-exists-filter, command-filter, extra-resolve-worker, lazy-worker, worker-watcher) do `runtime.block_on(async_main())` in a match arm, so the runtime drops before `process::exit`. Drop waits for tokio's uncancellable blocking stdin read.
- Exposed by #274, which made failed delegates exit 1 instead of synthesizing `prune`. Existing `tests/protocol.rs` helpers close stdin before waiting, so they miss it.
- Response and forwarded-stderr writers flush each record (`crates/luchta-worker/src/proxy.rs`), so not waiting on blocking threads doesn't drop completed records.
- No conflicting open PRs. See the repository knowledge section below.

## Decisions
- One shared helper in `luchta-worker` replaces the six copied mains. It uses `Runtime::shutdown_background()` then exits with the code. Unlike exiting inside `block_on`, that still drops outstanding tasks as today.
- No engine-side resolve time limit in this change: the engine has never had one, and choosing a limit that slow predicates (30s) plus nested forwards (30s each) don't trip is a separate policy decision. The issue lists it as separate.

## Tasks
1. Shared helper + switch six mains; per-binary regression test with stdin held open; `luchta check` e2e test; changeset. Single PR. (No separate tracked plan tasks; implemented on this branch.)

## Decisions and learnings

### Implementation result
Implemented #1406 fix; all checks pass; new tests fail without `shutdown_background`.

Implemented: `luchta_worker::run_wrapper_main` (`crates/luchta-worker/src/wrapper_main.rs`), six mains switched, `luchta_test_support::stdin_open` plus a `tests/stdin_open.rs` per wrapper, e2e in `luchta-cli/tests/worker_chain_integration.rs` (Linux-only file), changeset, AGENTS.md line.

With `drop(runtime)` instead of `shutdown_background`, all 6 wrapper tests and the CLI test fail on their deadlines. The watcher only hangs when it fails after the stdin reader starts (respawn failure); a delegate missing at startup returns before stdin is read.

### Repository knowledge
Project-record and git-history findings for dobesv/luchta#1406 (no conflicting PRs; #274 exposed the hang; no engine resolve timeout ever existed; `process::exit` only propagates exit code).

Scope: project-record & git-history research for `dobesv/luchta#1406` (`luchta check` hangs when a filter's wrapped worker can't start; tokio runtime drop waits on blocked stdin read before `process::exit`).

Observed repo state: `HEAD` at `5cffb3f` (`dobesv/luchta-check-hangs-when-a-filters-wrapped-worker`). Issue tracker: GitHub Issues (`AGENTS.md`).

#### 1. Open & Recently Merged PRs / Issues

- **Target issue**: [dobesv/luchta#1406](https://github.com/dobesv/luchta/issues/1406) (open, bug) — `luchta check` hangs when filter's wrapped worker can't be started. Notes 6 binaries share the same `main()` shape (`luchta-yarn-filter`, `luchta-file-exists-filter`, `luchta-command-filter`, `luchta-extra-resolve-worker`, `luchta-lazy-worker`, `luchta-worker-watcher`) and notes no engine timeout on `resolveTask` replies.
- **Open PRs (5 total; no direct file conflicts)**:
  - [dobesv/luchta#1405](https://github.com/dobesv/luchta/pull/1405) (`dobesv/typescript-utilities`, updated 2026-12-30) — "Add the TypeScript worker runtime as an installable package". Changes 55 files (`packages/workers/**`, `examples/luchta-config.mts`, `xtask/src/pack_workers.rs`, `xtask/src/main.rs`, `README.md`, `AGENTS.md`, CI/release/mergify, `LICENSE`, `.changeset`, `.gitignore`, `.tool-versions`). **No Rust filter/middleware/engine files touched.** Indirect link: adds `examples/luchta-config.mts`, which #1406 cites as defining `luchta-yarn-filter -- luchta-tsc-worker`.
  - Remaining open PRs are Renovate dependency bumps (#1348 rustqual, #1327 oxc-toolchain, #1293 major-swc-monorepo dequeued, #1283 tsrs-toolchain).
- **Open issues (15 total checked)**:
  - [dobesv/luchta#1391](https://github.com/dobesv/luchta/issues/1391) — "Watcher shutdown can force the delegate before a buffered `done` is forwarded" (follow-up from #1379 / #1375). Adjacent (`luchta-worker-watcher` `SHUTDOWN_OUTPUT_DRAIN` 1 s drain before `ShutdownForce`), does not conflict with `main()` exit / tokio runtime drop or engine resolve timeout.
  - [dobesv/luchta#1393](https://github.com/dobesv/luchta/issues/1393) — ~15 `luchta-cli` e2e tests stall at nextest's default 24 threads (suspected cargo target-dir lock contention from `escargot` builds; CI/test context only).
  - No open issue tracks tokio stdin shutdown hangs or an engine `resolveTask` reply timeout.
- **Relevant merged PRs**:
  - [dobesv/luchta#1379](https://github.com/dobesv/luchta/pull/1379) (`a136995`, 2026-12-23) — subtask protocol v1 & shared budget admission. Hardened watcher `SHUTDOWN_OUTPUT_DRAIN` (1 s) and `StdinFailure` 500 ms stdout grace window across `luchta-engine/src/worker/`, `luchta-worker/src/proxy.rs`, `luchta-worker-watcher`, and wrappers. Did not add an engine `resolveTask` timeout or alter `main()` runtime drop.
  - [dobesv/luchta#326](https://github.com/dobesv/luchta/pull/326) (`5839e55`, 2026-08-30, fixes #325) — routed `luchta-extra-resolve-worker` filtered delegate and synthetic resolve responses through one `SharedWriter` lock.
  - [dobesv/luchta#324](https://github.com/dobesv/luchta/pull/324) (`d1a1ab5`, 2026-08-30) — added `crates/luchta-worker/src/middleware.rs` (`run_concurrent_middleware` using `tokio::io::stdin()`) and kept `RESOLVE_FORWARD_TIMEOUT` (30 s) in middleware dispatch. Did not change `main()` runtime drop.
  - [dobesv/luchta#274](https://github.com/dobesv/luchta/pull/274) (`6f0d0e4`, 2026-07-30, closes #273) — **historical trigger exposing #1406**: previously `luchta-yarn-filter`, `luchta-command-filter`, `luchta-file-exists-filter`, and `luchta-extra-resolve-worker` swallowed delegate crash/timeout by emitting synthetic `ResolveResult::prune(None)` (so engine got a `resolved` line and never deadlocked). #274 changed them to log stderr, emit NO synthetic `resolved`, and set `exit_code = 1`, exposing the open-stdin + runtime-drop deadlock. CodeRabbit review also pushed the subprocess test pattern to close stdin before `wait_with_output()`, which is why existing tests didn't catch the open-stdin hang.
  - [dobesv/luchta#254](https://github.com/dobesv/luchta/pull/254) (`63d49c0`, 2026-07-21, #253) — added `luchta-extra-resolve-worker` (copied same `main()` pattern, used `send_with_timeout`).
  - [dobesv/luchta#173](https://github.com/dobesv/luchta/pull/173) (`84bafc6`, 2026-07-03, #170) — added `luchta-worker-watcher` (copied same `main()` pattern).
  - [dobesv/luchta#62](https://github.com/dobesv/luchta/pull/62) (`9bdf23e`, 2026-06-15, #48/#38) — added proxy filter/lazy workers, `DelegateHandle::send_with_timeout`, `RESOLVE_FORWARD_TIMEOUT`.
  - [dobesv/luchta#61](https://github.com/dobesv/luchta/pull/61) (`84c932c`, 2026-06-14) — switched workers to `current_thread` Tokio runtime for memory footprint, detached job children from stdin (`Stdio::null()`).
  - [dobesv/luchta#45](https://github.com/dobesv/luchta/pull/45) (`b6bd55e`, 2026-06-11) — added `resolve_task` in `crates/luchta-engine/src/worker/` with no timeout.
  - [dobesv/luchta#311](https://github.com/dobesv/luchta/pull/311) (`9623a09`) — Darwin `EPERM` handling in `nix_killpg`; unrelated to stdin drop.

#### 2. Git History: Resolve Timeouts & `process::exit`

- **Engine resolve timeouts (`crates/luchta-engine/src/worker/`)**:
  - Never existed. `b6bd55e` added `resolve_task` reusing the same response-waiter path as `run_job` without a deadline. `git log -G 'timeout|TIMEOUT|Duration::from_secs' -- crates/luchta-engine/src/worker` only hits `shutdown_timeout` (`c603686`), status polling, watcher shutdown drain (`a136995`), and test sleeps. Zero hits in git history for `shutdown_background`, `RESOLVE_TIMEOUT` in engine, or `resolve_timeout`.
- **`RESOLVE_FORWARD_TIMEOUT` (middleware-only)**:
  - Introduced in `9bdf23e` (PR #62) as `Duration::from_secs(30)`. Historical solution note in `9bdf23e` (`docs/solutions/.../process-proxy-worker-chain-2026-06-14.md`, since removed from working tree): "Graph-build must not hang on alive-but-silent delegate. Run can stream Logs for long builds. Resolve FORWARD: bounded (30s timeout, prune on silence); Run: unbounded (delegate death via EOF signals completion)."
  - `6f0d0e4` (PR #274) changed behavior and doc comment from prune-on-timeout to fail-worker-on-timeout (no synthetic `resolved`).
  - `d1a1ab5` (PR #324) preserved `RESOLVE_FORWARD_TIMEOUT` when switching to `run_concurrent_middleware`.
  - Scoped strictly to middleware waiting on its delegate; does not protect `luchta-engine` waiting on a top-level worker/filter.
- **Why worker mains use `process::exit`**:
  - Used purely to return a non-zero exit code from `async_main() -> i32` (or `Err`), **never** to skip tokio runtime drop.
  - Original worker `c603686` (`luchta-yarn-worker`) used `#[tokio::main]` and called `std::process::exit(1)` on `Err`.
  - Proxy/filter/watcher mains copied the manual `current_thread` runtime match (`9bdf23e` for `yarn-filter`, `file-exists-filter`, `command-filter`, `lazy-worker`; `84bafc6` for `worker-watcher`; `63d49c0` for `extra-resolve-worker`), where `runtime` drops at the end of `Ok(runtime) => runtime.block_on(async_main())` *before* `if exit_code != 0 { process::exit(exit_code); }`.
  - Only other notable `process::exit` commit is `874dbe0` (#296) in `crates/luchta-cli/src/main.rs` (broken-pipe stdout exit-0 hook; unrelated).

#### Sources Checked & Gaps

- Checked: `AGENTS.md`, `gh issue list --state open`, targeted `gh issue list --state all` / `gh pr list --state all` searches, `gh pr list --state open` (5) & `--state merged` (latest 40), PR #1405 metadata & 55-file list, PR #324/#274 metadata & comments, issues #1406/#1391/#1393, git history on `crates/luchta-engine/src/worker`, `crates/luchta-worker/src/{proxy,middleware}.rs`, the 6 wrapper crates, and `-S`/`-G` searches for `RESOLVE_FORWARD_TIMEOUT`, `process::exit`, `shutdown_background`, `send_with_timeout`, `block_on(async_main())`, `timeout|TIMEOUT|Duration::from_secs`.
- Historical note: `docs/solutions/` entries cited above existed in those commits but `docs/` is absent from the current working tree; verify current behavior against live code.
- Not checked: source files themselves (caller reading code directly).
