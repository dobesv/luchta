# Stop tasks behind chained worker wrappers on Ctrl-C

Issue: `dobesv/luchta#1421`

## Goal

Fix `dobesv/luchta#1421`: `SIGINT` to `luchta run` leaves task processes running when the worker runs as `luchta-yarn-filter -- luchta-lazy-worker -- node worker.mjs`. Either wrapper alone worked.

## Acceptance criteria

- Root cause confirmed by a reproduction, including why each wrapper works alone.
- After `SIGINT` to luchta alone, the task stops with chained wrappers, in any order and at depth 3 or more.
- Regression test fails before the fix, passes after. No lingering processes.
- Changeset (`luchta: patch`); README "Known gaps" and scoped `AGENTS.md` updated if stale.

## Tasks

### PR 1 (completed by this pull request)

1. Research and reproduce — done
2. Fix with regression test — done
3. Pre-submit checks, review, delivery — done

## Decisions and learnings

### Corrected root cause and design

This analysis supersedes the earlier hypotheses in the plan's `root-cause` (defects 2 and 3), `escalation-never-fires`, and `shutdown-ladder-broken` notes. The reproduction matrix stands, but zero `kill()` calls from the inner wrapper meant `shutdown_delegate_process` never started (its first act is `SIGTERM`), so the 5 s timer was never armed rather than broken.

1. The engine sends `SIGTERM` to the outer wrapper's process group. Wrappers previously had no signal handler, so the outer wrapper died by default action. Its delegate ran in its own process group (`spawn_delegate_child`) and received no signal, only stdin EOF.
2. With a single wrapper, the delegate was the Node worker, which cancels its jobs on EOF. That worked because of the worker's EOF behavior.
3. With a chain of wrappers, the delegate is another wrapper. On EOF, `run_concurrent_middleware_from` drains in-flight jobs before the caller reaches `delegate.shutdown()`, so the inner worker saw neither EOF nor a signal until the task ended.

Decision: keep drain-on-EOF (EOF means "no more requests"; tests and graceful shutdown rely on it). Handle `SIGTERM` and `SIGINT` centrally in `run_wrapper_main`, forwarding the signal to live delegate groups, refusing new spawns, waiting briefly, and then sending `SIGKILL`. This covers all six bundled wrappers at any depth.

Rejected alternatives:
- Dropping `process_group(0)`: wrappers signal the delegate's group on restart/shutdown and would hit themselves.
- Cancelling on EOF: breaks graceful drain.

### Reproduction summary

On Linux with dash `sh` and Node 24.24 before the fix:
- Single wrappers (`lazy`, `yarn`, `watcher`) stopped a cancel-on-EOF worker.
- Chains (`yarn->lazy`, `lazy->yarn`, `lazy->lazy`, `yarn->yarn`, depth-3 `yarn->lazy->yarn`, `watcher->lazy`) leaked the task after `SIGINT`, `SIGTERM`, and fast stop after a task failure.
- `lazy->watcher` stopped a cancel-on-EOF worker before the fix, but not a drain-on-EOF worker.
- A single wrapper in front of a drain-on-EOF worker also leaked.

### Implementation

- `crates/luchta-worker/src/delegate_groups.rs`: registry of live delegate groups (`DelegateGroups`). Signals each group at most once, refuses new spawns once stopping, keeps reaped delegates while stopping so leftovers in their process group are still killed, waits until groups empty, and escalates to `SIGKILL`.
- `crates/luchta-worker/src/wrapper_main.rs`: handles `SIGTERM` and `SIGINT` for all six wrappers; keeps polling main so pipes drain; exits with `128 + signal`. On signal, redirects stdout and stderr to `/dev/null` (`discard_output`) so a broken downstream pipe cannot panic the wrapper and orphan its delegate.
- Grace ordering and depth tracking:
  - `LUCHTA_WRAPPER_DEPTH` (`WRAPPER_DEPTH_ENV`) counts outer wrappers; the engine's `worker_command` clears it for workers it starts.
  - `TERMINATE_GRACE` is 2 s and lives in `luchta-worker/src/delegate_groups.rs` so the grace-ordering unit test checks the real constants.
  - `URGENT_GRACE` is 800 ms, stepping down by 100 ms per depth down to a 200 ms floor (`SHORTEST_GRACE`), so inner wrappers kill stubborn delegates before outer wrappers give up.
  - `PATIENT_GRACE` is 4500 ms when only the wrapper itself receives `SIGTERM` (such as normal shutdown or watcher reload), staying below the outer wrapper's 5 s `SHUTDOWN_TIMEOUT`. `SIGCONT` signals an urgent stop and switches to the short grace, capped at the original deadline so a late request cannot extend the stop past the outer wrapper's timer.
- Engine shutdown fixes (`crates/luchta-engine/src/worker/`):
  - Waits for the entire process group to empty (`wait_for_group_exit`) instead of stopping once the `sh -c` leader exits. With dash, `sh -c` did not always exec the wrapper and died on `SIGTERM`, causing luchta to exit early and close the wrapper's pipes.
  - Shuts workers down together so a slow worker does not delay signalling others.
  - `WorkerManager::shutdown_all` waits for a shutdown already in progress instead of returning immediately, preventing `luchta run` from exiting after a task failure before stubborn workers are killed.
- Docs and changeset:
  - Added `.changeset/interrupt-reaches-wrapped-workers.md` (`luchta: patch`).
  - Updated `README.md`, `AGENTS.md`, `crates/luchta-engine/AGENTS.md`, and `crates/luchta-worker/AGENTS.md`. `README.md` no longer claims a second Ctrl-C on `luchta watch` signals workers.
- Tests:
  - Added `crates/luchta-cli/tests/worker_interrupt_integration.rs` and `crates/luchta-cli/tests/fixtures/interrupt_worker.py` (20 integration tests; 18 fail on the old code and 2 guard existing behavior that must not change).
  - Added unit tests in `crates/luchta-worker/src/delegate_groups.rs` and `crates/luchta-engine/src/worker/manager/tests.rs` covering urgent and patient deadlines, late urgent capping, clearing `LUCHTA_WRAPPER_DEPTH`, parallel shutdown, waiting for an in-progress shutdown, and forgetting reaped delegates.
  - Note on `rustqual`: it resolves calls by name, so a method named `lock` on a workspace type would match `.lock().expect()` across the repo; `DelegateGroups` uses `locked_state`.

### Known gaps and follow-ups

- Windows is unchanged (no Unix process-group signals).
- A wrapper that is `SIGKILL`ed directly without a prior `SIGTERM` cannot forward the signal or clean up.
- Processes a worker detaches into another process group or session are not signalled.
- Unresponsive workers more than six wrapper levels deep all share the 200 ms minimum grace, so they can still be orphaned.
- Second Ctrl-C on `luchta watch` drops the first shutdown after it has emptied the worker registry, so nothing is signalled and luchta exits; `README.md` documents this limitation.
- `interrupt_kills_stubborn_worker_behind_watcher` failed once in 35 iterations at 4x CPU oversubscription with the wrapper gone and the worker orphaned. It did not recur in 60 mixed traced iterations or 60 stubborn-test iterations at 6x. Increasing `TERMINATE_GRACE` from 1 s to 2 s widened the scheduling margin.

### Verification

All passed on the delivered commit tree (Linux; Windows and macOS not checked):
- `cargo fmt --check`
- `cargo build`
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo xtask quality`
- `cargo nextest run --workspace` (5 stress iterations, 2653 tests each)
