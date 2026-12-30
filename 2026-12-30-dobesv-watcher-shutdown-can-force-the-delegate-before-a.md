# Order the watcher's forced shutdown after buffered delegate output

## Goal
At shutdown, the worker watcher must not force-terminate a delegate (and synthesize `done(1)`) until that delegate's stdout reader has forwarded everything it already holds. A silent or flooding delegate must still be forced in bounded time.

## Repository Knowledge
- `crates/luchta-worker-watcher/src/router.rs`: `handle_shutdown_timeout` (~558) starts an independent 1 s timer (`SHUTDOWN_OUTPUT_DRAIN`) that sends `ShutdownForce` through the bounded `events_tx`. The stdout reader (`spawn_stdout_reader`, ~694) sends through the same channel, so the timer's event can queue ahead of a `done` still in the reader's `rx`.
- The same file already solves this ordering for stdin failure: `forward_stdout` / `forward_buffered_stdout` receive until a deadline, close `rx`, forward the buffered lines, then the reader itself sends the terminal event.
- Budget: `WorkerManager::new` in luchta-engine gives a worker 5 s to shut down. Grace 3 s + drain 1 s must stay under it. Don't lengthen either constant (#1379 review thread).
- Only one generation is live at a time (`current` xor `draining`). If a draining one finishes after the grace expired, `complete_drain` can start a replacement for `pending` work, and today the global timer also bounds that replacement. That bound must survive.
- `crates/luchta-worker/AGENTS.md`, "Watcher stdout failure path and paused-time tests": check the deadline before `timeout_at`; use `stalled_stdout_reader()` with paused time.
- `crates/luchta-worker-watcher/README.md` lines 40-49 and 84-86 describe the shutdown timing.
- Sources checked: #1391, #1375, the #1379 discussion, git log for the crate. The open-PR search for "watcher" returned nothing.

## Approach
Have the reader emit the force event itself, after its last forwarded line, using the existing deadline-then-buffer path. The router asks the live generation's reader to drain when the grace expires, instead of starting a timer.

## Tasks
1. Implement the reader-ordered drain, with tests, docs and a changeset. (done)
2. Pre-submit checks, Aristarchus review, delivery. (done)

## Decisions and learnings

### Task 1 implemented: reader-ordered forced shutdown
- `ReaderLink { events_tx, force_deadline }` in router.rs: one `watch<Option<Instant>>` shared by all generations' readers. The reader sends `ShutdownForce(gen_id)` after its last line; stale ids are ignored.
- A pending shutdown deadline takes priority over a stdin failure in the reader, so the failure's 500 ms can't extend the forced deadline.
- `ReaderLink` also keeps `MessageRouter` at 11 fields. A 12th field crosses rustqual's `srp_struct` score.
- Regression test `done_held_back_past_output_drain_keeps_its_exit_code` failed 5/5 on the old timer (`done(p)` codes `[1]`, expected `[0]`).
- Unchanged behaviour: `force_shutdown` clears `pending` without sending terminals when the draining generation itself is forced.
