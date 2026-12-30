# Time limit for unanswered worker resolve requests

GitHub issue: dobesv/luchta#1413

## Goal
`luchta check` (and every command that resolves tasks through workers) must fail with an error naming the worker and the task when a live worker never answers `resolveTask`. `run` jobs stay unlimited. Issue dobesv/luchta#1413.

## Repository Knowledge
Sources: issue #1413/#1406, PR #1407, current code at `626890e`, `AGENTS.md`, `crates/luchta-worker/AGENTS.md`. No open PR overlaps.
- `crates/luchta-engine/src/worker/manager.rs`: `round_trip` waits on `rx.recv()` with no deadline. `round_trip_retry_once_on_crash` is shared by `run_job` and `TaskResolver::resolve`. The CLI's real runs use `manager/admitted.rs::run_job_admitted`.
- `admitted.rs::abort_violating_worker` is the pattern for killing a live worker: evict, then `handle.shutdown(Duration::ZERO)` (SIGTERM, 1s, SIGKILL, clear jobs). Siblings see their channel close, become `Crashed`, and are retried.
- `task_graph.rs` `ResolvedPipeline::resolve` runs at most `available_parallelism` resolves at once. It stores errors and keeps sending the remaining requests, so a silent worker would be respawned and waited on again for every batch.
- Requests start in sorted task order and phase 3 surfaces the first sorted error. So not starting new requests after an error can't change which error surfaces: everything unstarted sorts after everything started.
- Watch mode reuses one `WorkerManager` across graph rebuilds (`watch/session.rs::build_reused_worker_run_context`), so "worker is unresponsive" must not be sticky on the manager.
- Slowest bundled reply: `luchta-command-filter`, 30s predicate + 30s delegate = 60s. An outer filter caps its delegate at 30s, so nesting under filters doesn't exceed 60s.
- Env-var precedent: `LUCHTA_CONFIG_TIMEOUT_SECS` in `crates/luchta-cli/src/config.rs` (positive integer; invalid falls back).

## Decisions (the issue's "To decide" list)
1. Limit: 120s without any protocol message from that worker (twice the slowest bundled 60s chain).
2. Configurable globally by `LUCHTA_RESOLVE_TIMEOUT_SECS`, same parsing rules as `LUCHTA_CONFIG_TIMEOUT_SECS`. No per-worker setting.
3. Clock: starts when the request is sent, restarts on every decoded stdout frame from that worker process, whatever job it's for. Stderr doesn't count.
4. Silent worker: evicted and killed, not retried. Other resolves pending on that same process fail with the same kind of error, no retry. `run` jobs on it keep the existing crash-retry. The next graph build may spawn it afresh.
5. After any resolve error, the graph build starts no further requests; it drains those in flight.
6. After 10s of silence, one stderr warning per worker process naming the worker and a waiting task.

## Tasks
No separate task records exist. Scope from the plan body:
- **PR 1 (whole fix):** engine time limit and warning, graph-build early stop, CLI env var, tests, README, changeset. Nothing left for later.

## Decisions and learnings

### Implementation findings: existing shutdown gaps around process groups
- `WorkerHandle::shutdown` only escalates to SIGKILL if the group leader outlives SIGTERM. With dash, the leader is `sh -c`, which exits on SIGTERM, so a worker that ignores SIGTERM survives normal shutdown and `abort_violating_worker`. The resolve timeout path avoids this with `KillGroupOnDrop`; the other paths are unchanged.
- Wrapper binaries start their delegate in its own process group (`luchta-worker/src/proxy.rs::spawn_delegate_child`). Killing the wrapper's group doesn't reach a delegate that also ignores stdin EOF. Reproduced with `luchta-yarn-filter -- sleep 987`: `check` fails on time but `sleep` stays behind. Same for every engine kill path.
- `exec cat >/dev/null` (or bash's `sh -c 'cat >/dev/null'`) closes the worker's stdout, which the engine treats as a crash, not silence. Tests keep the shell alive with a trailing `exit`.

### Knowledge maintenance
Reconciled durable knowledge for resolve timeout (#1413, commits `626890e..HEAD`):

- Added `crates/luchta-engine/AGENTS.md`:
  - `WorkerManager::resolve` wraps `exchange` (including `dispatch_message`) in `resolve_timeout` (`DEFAULT_RESOLVE_TIMEOUT`, 120s); `run` jobs have no limit.
  - `ReplyClock` is per `WorkerHandle` (not sticky on `WorkerManager`) because watch mode reuses one manager across graph rebuilds (`build_reused_worker_run_context`).
  - Reader calls `frame_received()` before `route_worker_response` and `frame_delivered()` after, pausing the clock while blocked on a full job channel (`mpsc::channel(64)`).
  - First caller to win `claim_kill()` evicts and shuts down the handle; sibling resolves convert `Crashed` + `is_unresponsive()` to `WorkerError::ResolveTimeout` without retry, while `run` jobs keep crash-retry.
  - `resolve_concurrently` stops starting new requests after an error and drains in-flight ones (safe because `requests` are sorted by `TaskId` and phase 3 surfaces the first sorted error).
  - Process-group shutdown gaps: `WorkerHandle::shutdown` only SIGKILLs `-pgid` if the group leader outlives `TERMINATE_GRACE` (1s), so `sh -c` under dash exiting on SIGTERM leaves SIGTERM-ignoring descendants alive; `kill_unresponsive` avoids this via `KillGroupOnDrop`, while normal `shutdown` and `abort_violating_worker` do not. Wrapper `spawn_delegate_child` puts delegates in their own process group (`process_group(0)`), unreachable by killing the wrapper's group if the delegate ignores stdin EOF.
  - Resolve timeout test conventions: wait on `wait_for_startup_file` before starting a short limit; keep trailing `exit` after `cat >/dev/null` so shells do not `exec`-optimize and close stdout; use `exec` in worker commands for scripts trapping SIGTERM.
- Updated `AGENTS.md`: linked `crates/luchta-engine/AGENTS.md` from Project Structure.
- Updated `crates/luchta-worker/AGENTS.md`: noted `spawn_delegate_child` (`src/proxy.rs`) puts each delegate in its own process group (`process_group(0)`), cross-referencing `crates/luchta-engine/AGENTS.md`.

Verified against current code in `handle.rs`, `io_tasks.rs`, `manager.rs`, `manager/admitted.rs`, `manager/resolve.rs`, `reply_clock.rs`, `task_graph.rs`, `resolve/tests.rs`, `worker_chain_integration.rs`, `luchta-worker/src/proxy.rs`, and `luchta-cli/src/watch/session.rs`.

Out-of-scope follow-ups (not edited):
- Normal `WorkerHandle::shutdown` and `abort_violating_worker` lack `KillGroupOnDrop` escalation when `sh -c` exits on SIGTERM.
- Engine kill paths do not reach delegates spawned in their own process group by `spawn_delegate_child` if they ignore stdin EOF.

### Delivery
Delivered (single PR): branch `dobesv/luchta-check-waits-forever-for-a-worker-that-nev`, head `503460ba6fc5220b7d054398bddc8f20ec4f596e`. Aristarchus approved. No PR open yet: https://github.com/dobesv/luchta/compare/main...dobesv/luchta-check-waits-forever-for-a-worker-that-nev?expand=1
