# luchta-engine

Scoped invariants for worker resolve timeouts, process-group shutdown, and their tests. See root `README.md` ("Workers that don't answer") for user-facing behavior and `crates/luchta-worker/AGENTS.md` for the subtask protocol and admission rules.

## Resolve timeout and `ReplyClock` (`src/worker/manager/resolve.rs`, `src/worker/reply_clock.rs`, `src/worker/io_tasks.rs`, `src/task_graph.rs`)

- `WorkerManager::resolve` wraps the whole `exchange` future — including `dispatch_message` — in the resolve deadline (`DEFAULT_RESOLVE_TIMEOUT`, 120s). Sending must be inside the deadline because a worker that stops reading stdin blocks once the request queue fills. `run` jobs have no limit.
- `ReplyClock` lives on `WorkerHandle` (per process), never on `WorkerManager`. Watch mode reuses one manager across graph rebuilds (`build_reused_worker_run_context`), so unresponsiveness must not be sticky on the manager.
- The stdout reader calls `reply_clock.frame_received()` before `route_worker_response` and `reply_clock.frame_delivered()` after. That pauses the clock while the reader is blocked on a full job channel (`mpsc::channel(64)`), so backpressure from a slow consumer does not count as worker silence.
- On timeout, only the first caller to win `reply_clock.claim_kill()` evicts the handle (`evict_if_current`) and shuts it down. Other pending resolves on that handle see `WorkerError::Crashed` with `reply_clock.is_unresponsive() == true` and turn it into `WorkerError::ResolveTimeout` without retrying; `run` jobs on the same handle, including held ones, keep normal crash-retry.
- `resolve_concurrently` (`src/task_graph.rs`) starts no new requests after any resolve error and drains those in flight. Because `requests` are sorted by `TaskId` and phase 3 surfaces the first sorted error, stopping early cannot change which error is reported and avoids respawning and timing out a silent worker once per batch.

## Process-group shutdown (`src/worker/handle.rs`, `src/worker/io_tasks.rs`, `crates/luchta-worker/src/proxy.rs`)

- `worker_command` runs workers through `sh -c` in a new process group (`process_group(0)`). `WorkerHandle::shutdown` sends SIGTERM to `-pgid`, waits `TERMINATE_GRACE` (1s) for the group leader's exit signal, and only sends SIGKILL to `-pgid` if that wait times out. Under shells such as dash where `sh -c` stays as group leader instead of `exec`-ing, the shell exits on SIGTERM and skips the SIGKILL escalation, leaving descendants that ignore SIGTERM alive. Normal `shutdown` and `abort_violating_worker` still have this gap; `kill_unresponsive` avoids it by holding `KillGroupOnDrop(handle.pgid)`, which SIGKILLs `-pgid` unconditionally on drop (including if the kill future is cancelled).
- Once `WorkerHandle::shutdown` has set `is_shutdown`, the reader, writer and reaper no longer close the job channels; only `shutdown` does, at its end. Dropping it halfway leaves every other job on that worker waiting forever. `kill_unresponsive` therefore runs `shutdown` in its own task, and keeps the `KillGroupOnDrop` guard outside that task so that cancellation, or the runtime stopping, still kills the group at once. `abort_violating_worker` still awaits `shutdown` directly, so dropping a `run` future during that call strands the other jobs. Nothing in the CLI drops a single run today.
- Wrapper binaries spawn their delegate in its own process group (`spawn_delegate_child` in `crates/luchta-worker/src/proxy.rs`). Killing the wrapper's `-pgid` does not reach a delegate that ignores stdin EOF; this affects every engine kill path.

## Resolve timeout tests (`src/worker/manager/resolve/tests.rs`)

- Wait for a startup marker file (`wait_for_startup_file`) before starting a short limit so slow process spawn does not consume the timeout budget.
- For shell workers that should stay alive and silent, keep a trailing `exit` after `cat >/dev/null` (not `exec cat >/dev/null`, and not bare `cat >/dev/null` which some shells `exec`-optimize). Replacing the shell closes its stdout pipe immediately, turning silence into a crash instead of a timeout.
- Start a script that traps SIGTERM with `exec` in the worker command (`command: "exec ..."`) so `sh -c` does not exit on SIGTERM ahead of it.
