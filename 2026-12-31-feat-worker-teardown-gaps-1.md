# Close the worker teardown gaps left after #1417

User request: "just fix all these gaps as one or more follow up pull requests". Gaps, all on main at e16c903:

1. Killing a wrapper can leave the worker it wraps running, if that worker ignores stdin closing. (Also GitHub issue #1421: Ctrl-C with yarn-filter + lazy-worker leaves the task running.)
2. Normal shutdown can leave a worker that ignores SIGTERM running, because its `sh -c` leader exits on SIGTERM and SIGKILL escalation is skipped.
3. A worker stuck in uninterruptible I/O can hang the command: the wait after SIGKILL has no limit.
4. `abort_violating_worker` awaits `shutdown` directly; cancelling it strands the other jobs on that worker.
5. After a failed grant/resume write (`Grant::WriteFailed`), a run retries after 250ms and can overlap the subtasks of the worker still being killed.

## Tasks

### PR 1 — engine teardown (gaps 2, 3, 4, 5), branch feat/worker-teardown-gaps-1

Delivers: every engine teardown path ends with the whole process group dead, finishes in bounded time, survives cancellation and always closes job channels; retries wait for that. Leaves gap 1 (delegates in their own groups) to PR 2. Relates to #1413; must not claim to fix #1421.

### PR 2 — wrapper chains (gap 1, #1421), branch feat/worker-teardown-gaps-2, after PR 1 merges

Delivers: stopping a wrapper, by SIGTERM or by the engine's kill, stops the whole delegate chain, nested wrappers included, within the engine's grace period. Reproduce #1421 first and find its confirmed cause.

## Repository Knowledge

- `crates/luchta-engine/src/worker/handle.rs`: `WorkerHandle::shutdown` (SIGTERM, `TERMINATE_GRACE` 1s, SIGKILL only if the leader didn't exit, unbounded `wait_for_reaper_completion`, then `crash_all_jobs`); `kill_now`; `KillGroupOnDrop`.
- `worker/manager/resolve.rs` `kill_unresponsive`: the cancellation-safe pattern (spawned shutdown, guard with the caller).
- `worker/manager/admitted.rs` `abort_violating_worker`, `attempt_step`; `admitted/grant.rs` retry delay.
- `worker/manager.rs` `shutdown_all` shuts workers down one after another; `Drop for WorkerManager` uses `kill_now`.
- `reap_child` holds the child mutex during `wait()`.
- `crates/luchta-worker/src/proxy.rs`: `spawn_delegate_child` uses `process_group(0)` since 9bdf23e; `SHUTDOWN_TIMEOUT` 5s is longer than the engine's 1s grace; `kill_child` escalates only if the leader stays; `Drop` impls kill only the direct child, not its group.
- Wrapper binaries have no SIGTERM handler, so the engine's SIGTERM ends them before they can stop their delegate.
- Invariants and known gaps are documented in `crates/luchta-engine/AGENTS.md`, `crates/luchta-worker/AGENTS.md` and README "Known gaps"; update them as gaps close.
- Parallel work: PR #1422 (open) changes `luchta-worker-watcher` router and README, `luchta-worker/src/lib.rs` and AGENTS.md. PR 1 barely touches these; PR 2 may conflict.

## Decisions and learnings

### PR 1 implemented: commit e5244f3; facts PR 2 can build on

PR 1 is commit e5244f33034f5c07229a0d7cefaf3a8b14f0db3b on `feat/worker-teardown-gaps-1` (not pushed).

- All engine teardown goes through `WorkerHandle::start_teardown` / `shutdown` in `crates/luchta-engine/src/worker/teardown.rs`. It runs in its own task and waits until the shell is reaped and its process group is empty.
- `ProcessGroup` (`process_group.rs`) handles pgid reuse, Darwin's EPERM and zombie-only groups on Linux (reads `/proc`). It's engine-private; PR 2 may want to share it with `luchta-worker/src/proxy.rs`.
- A wrapper gets `exit_wait`, then SIGTERM, then SIGKILL 1s later. A wrapper that needs longer than 1s to stop its delegate after SIGTERM is killed and leaves the delegate.
- Test pitfall: `Drop for WorkerHandle` also SIGKILLs the group, so a mutation in the teardown can be masked by it. Disable both when checking that a test catches something.

Not covered: a worker that closes its stdout while it has no jobs stays registered, and a later job on it can wait forever. This was so before PR 1.
