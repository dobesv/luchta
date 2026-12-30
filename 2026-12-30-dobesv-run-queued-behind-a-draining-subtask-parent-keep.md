# Queued run behind a draining subtask parent must not stall reload

Issue: https://github.com/dobesv/luchta/issues/1392

# Goal
Fix https://github.com/dobesv/luchta/issues/1392: during a `luchta-worker-watcher` reload, a `run` held behind a draining subtask parent keeps its scheduling weight; on a small budget the parent can't get its next grant, so the drain stalls to the 10-minute timeout and the parent fails.

# Design: subtask protocol version 2 with held runs
README policy: v1 shapes are frozen; anything beyond optional fields bumps the version. So the new frames are version 2. The engine offers `"subtasks": 2`; v1 workers keep answering version 1 (allowed: `1..=offered`). Old wrappers clamp the offer to 1, so a watcher behind one sees 1 and keeps today's behaviour. `--no-worker-subtasks` removes the offer and with it holds (no subtasks, so no stall).

Frames (each has only `type` and `id`):
- `runHeld` (worker -> engine, non-terminal): the run was accepted but not started. The engine drops the parent permit.
- `runReady` (worker -> engine, non-terminal): the held run could start now. The engine queues a normal FIFO acquisition of the parent weight.
- `resumeRun` (engine -> worker): weight is held again; start the run. A continuation, like `runSubtask`: forwarders must not register it as a new request.

Why three frames: if the engine re-acquired straight after `runHeld`, the held run would re-queue behind only the parent's single pending subtask, take the weight next and stall again. It must wait for `runReady`.

Engine rules (`crates/luchta-engine/src/worker/manager/admitted*`):
- Offer below 2, or no offer: `runHeld`/`runReady` is a protocol error for that job (same path as a bad `spawnSubtasks`).
- `runHeld` is legal while the run holds its own weight and hasn't announced subtasks; it is legal again after `resumeRun`. `runReady` is legal only while held and with no acquisition pending. Otherwise a protocol error.
- While held (until `resumeRun` is sent): non-empty `spawnSubtasks` and `done` with code 0 are protocol errors; `done` non-zero fails the task and cancels a pending re-acquisition.
- Re-acquisition is polled beside the frame channel (as grants are), so frames keep draining. Failure to write `resumeRun` is a crash. Crash retry restores the parent weight as it does today.
- No separate allocator: a plain `acquire_traced` on the shared semaphore, key `None`.

Watcher rules (`router.rs`), PR 2:
- A `run` offering >= 2 that arrives while draining is held: store it, send `runHeld`. `run` offering less, and `resolveTask`, stay in `pending` as today.
- When the replacement starts, replay `pending`, then send `runReady` once for each held run in the waiting state (arrival order), marking it requested.
- `resumeRun`: a generation owning that run (nested watcher) gets it as a continuation. Else if it is our held run: with a current generation, send the stored `run` to it as a normal job; while draining again, answer `runHeld` and go back to waiting. Unknown id: log and drop.
- Shutdown: stdin is closing, no `resumeRun` can arrive, so held runs end with `done(1)`; the watcher must still exit within its existing bounds.

Rejected: parent keeps its weight (over-admits or needs a loan pool AGENTS.md forbids, and a unit can be heavier than the parent); sending held runs to the draining delegate (runs stale code, can starve the reload); engine-side guess (it can't see the hold).

# Repository Knowledge
- Root `AGENTS.md`: subtasks are plain FIFO `acquire_many_owned`; no separate allocator; nothing holds weight while waiting for more. Full validation pipeline and `cargo xtask quality` required. `protocol.ts`, shared fixtures and Rust types change together.
- `crates/luchta-worker/AGENTS.md`: forwarders clamp offers; fixtures are byte-exact; continuations route even during shutdown.
- Forwarder arms for `RunSubtask`: luchta-extra-resolve-worker, luchta-yarn-filter, luchta-lazy-worker, luchta-file-exists-filter, luchta-command-filter (`src/main.rs` each); SDK `luchta-worker/src/runtime.rs`; watcher `generation.rs`/`router.rs`.
- Docs of the gap: `README.md` Worker subtasks / Known gaps, `crates/luchta-worker-watcher/README.md` section 4.
- PR #1379 (merged) introduced v1; #1375 is the parent issue. No open PR touches this area. The watcher must report results within the engine's 5 s shutdown budget.

# Tasks
No separate tracked task records were created in the plan; work items from the plan body:

### PR 1: protocol v2 frames and engine support
Delivers frames, forwarding, engine handling, tests, docs of the frames. No bundled worker sends `runHeld` yet; the watcher only relays.
1. Protocol types, version bump, fixtures, SDK, forwarders, TypeScript mirror, engine admission, tests, README, changeset.

### PR 2: watcher holds runs without weight
Delivers the fix. Depends on PR 1.
2. Router hold/ready/resume, unit tests, end-to-end reload test with a tight `maxWeight`, removal of the known-gap docs, changeset.

## Decisions and learnings

### PR 1 implementation facts for PR 2
PR 1 is on `dobesv/run-queued-behind-a-draining-subtask-parent-keep`. No protocol or engine-rule deviations from the plan.

- `WorkerResponse::run_held(id)` / `run_ready(id)` build the frames. `WorkerMessage::is_continuation()` covers `RunSubtask` and `ResumeRun`; `MessageRouter::route_continuation` sends both to the generation owning the run. A `resumeRun` for a run the watcher itself holds must be intercepted before that lookup, since no generation owns it yet.
- Only send the hold frames when the `run` carried `subtasks >= 2` (after clamping). Otherwise the engine kills the worker for a protocol error.
- The engine accepts repeated holds, but rejects `runHeld` once subtasks were announced, a second `runReady` in one hold, a non-empty `spawnSubtasks` while held, and `done 0` while held. A non-zero `done` while held or waiting is fine, so the drain-timeout and shutdown paths can keep using `done(1)`.
- Engine code: `admitted/held.rs` (rules), `admitted/grant.rs::resume_run` (FIFO acquisition, no memory-pressure gate), `admitted/version.rs::check_hold_version`.
- Fixture plan key `held_until` in `crates/luchta-cli/tests/fixtures/subtask_worker.py` drives a held run end to end.
- Tooling: rustqual matches calls by method name, so a new helper method called `finish` in `luchta-test-support` caused a finding in `luchta-yarn-env`'s unrelated `write_zip`. Renaming it fixed that. `qual:allow(error_handling)` alone doesn't parse; use `qual:allow(complexity, error_handling)`.

### Documentation maintenance after PR 1
Existing `README.md`, `AGENTS.md`, and crate docs already covered protocol v2 frames, offer clamping, the held-run weight rule in root `AGENTS.md`, and Known gaps. Additional clarifications documented:
- `crates/luchta-worker/AGENTS.md`:
  - Continuation fan-out: adding a continuation variant requires updating `WorkerMessage::is_continuation()` (`matches!` won't fail to compile), each wrapper's `dispatch_message` (`luchta-command-filter`, `luchta-extra-resolve-worker`, `luchta-file-exists-filter`, `luchta-lazy-worker`, `luchta-yarn-filter`) to call `forward_continuation`, `crates/luchta-worker-watcher/src/generation.rs` (`in_flight_kind` -> `InFlightKind::Run`, `tracked_kind` -> `None`), and `packages/workers/src/runtime/runWorker.ts` (`switch` has a `default:` branch).
  - Held-run engine invariants: `Attempt.held` means `self.admission.parent` is `None` (no weight owned); `Attempt::on_held` must emit `run_held` before clearing `self.admission.parent` so a woken acquisition's grant can't precede `run_held` in the trace; `resume_run` emits `run_resumed` only after sending `resumeRun` so a failed write drops the permit without logging a resume.
- `crates/luchta-worker-watcher/README.md`:
  - Aligned section 4 with "How it works" and section 3 by adding `and resumeRun` next to `runSubtask grants` for draining jobs.
