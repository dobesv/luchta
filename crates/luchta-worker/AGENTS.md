# luchta-worker

Contributor invariants for the worker protocol, the subtask protocol, forwarders,
and subtask tests. See root `README.md` ("Worker subtasks") for the wire
contract and known gaps, and `../luchta-worker-watcher/README.md` §3 for the
watcher's post-failure output boundary.

## Subtask protocol and forwarders

- `SUBTASK_PROTOCOL_VERSION` is 2. Version 2 only adds `runHeld`, `runReady`
  and `resumeRun`; those frames carry no `version`, so the engine checks them
  against the offer alone (`admitted/version.rs::check_hold_version`).
- Keep `WorkerResponse::SpawnSubtasks.version` as `Option<u32>` with
  `#[serde(default, skip_serializing_if = "Option::is_none")]` (`src/lib.rs`).
  Changing it to `u32` turns a missing or `null` version into a decode crash
  inside a wrapper before it reaches
  `luchta-engine/src/worker/manager/admitted/version.rs::check_spawn_version`,
  which is what reports it as a live protocol error for the offending job.
- `tests/fixtures/subtasks/*.json` are canonical, byte-exact round-trip fixtures
  checked by `tests/subtask_fixtures.rs` (including serde struct field order)
  and read by the TypeScript runtime's tests in `packages/workers`. Any change
  to a frame shape or field order is a protocol change; update `protocol.ts` and
  `crates/luchta-cli/tests/fixtures/subtask_worker.py` together.
- `JobContext::spawn_subtasks` (`src/runtime.rs`) stamps the negotiated version
  from `WorkerRequest::subtask_version()`, not `SUBTASK_PROTOCOL_VERSION`
  directly. Use `WorkerResponse::spawn_subtasks_at` when building a frame for an
  explicit version.
- Every forwarder that decodes and re-encodes `WorkerMessage` must call
  `WorkerMessage::clamp_subtask_offer()` before forwarding `run` (currently
  `DelegateHandle::send_inner` in `src/proxy.rs` and
  `MessageRouter::handle_inbound` in `crates/luchta-worker-watcher/src/router.rs`).
  An offer of `0` is dropped. Add a test calling
  `luchta_test_support::subtasks::assert_middleware_forwards_subtasks` (which
  checks grants `[(1 << 53) - 1, 7]` and a held run's `resumeRun`) for any new
  bundled wrapper binary.
- A wrapper binary's `main` must go through `run_wrapper_main`
  (`src/wrapper_main.rs`): dropping the runtime waits for tokio's blocked stdin
  read, so a failed wrapper would hang its caller (#1406). Cover a new one with
  `luchta_test_support::stdin_open::assert_fails_with_stdin_open`. On Unix it
  also handles SIGTERM and SIGINT, so a wrapper installs no handlers of its own.
  It forwards the signal to the delegates, keeps polling `main` so that their
  output is still read, and exits with `128 + signal`. Once signalled, a wrapper
  writes nothing: its stdout and stderr go to `/dev/null`, because a broken pipe
  would end `main` or panic in `eprintln!` before the delegates are stopped.
  Add new wrappers to `crates/luchta-cli/tests/worker_interrupt_integration.rs`.
- `spawn_delegate_child` (`src/proxy.rs`) starts each delegate in its own process group (`process_group(0)` on Unix). A signal to the wrapper's group doesn't reach it, so spawn delegates only through this function: it registers the group with `DELEGATE_GROUPS` (`src/delegate_groups.rs`), which `run_wrapper_main` uses to stop them. It refuses to spawn once the wrapper is stopping.
- Grace periods in `src/delegate_groups.rs`: a stopping wrapper waits 800 ms, less 100 ms for each wrapper outside it (`LUCHTA_WRAPPER_DEPTH`, reset by the engine's `worker_command`) but never under 200 ms, before it kills the delegate's group. That has to stay below the engine's 2 s `TERMINATE_GRACE`, and an inner wrapper has to finish before the outer one kills it, or its delegate is orphaned. The 200 ms floor is reached at the seventh wrapper, so a worker that ignores SIGTERM behind more than that can still be orphaned. When an outer wrapper merely shuts its delegate down (`DelegateHandle::shutdown`, at the end of a run or on a watcher reload), it sends SIGTERM alone and the inner wrapper waits up to 4.5 s. SIGCONT after it tells the inner wrapper to use the short grace. The two can be reported in either order, so `wrapper_main.rs` also counts a SIGCONT from up to 250 ms before the stop signal, and discards older ones.
- `RunSubtask` and `ResumeRun` continue a run the worker already has
  (`WorkerMessage::is_continuation`). A forwarder must send them to the
  delegate that owns the run and never filter or resolve them again.
  `MessageRouter::handle_inbound` routes both even while `shutting_down` is
  true, so an in-flight parent can finish. The watcher is the one forwarder that
  also answers `ResumeRun` itself, for runs in its `HeldRuns`
  (`crates/luchta-worker-watcher/src/held.rs`): no generation owns those yet,
  so `handle_inbound` checks there before it looks for the owner. The engine
  puts no time limit on a hold, so a watcher that keeps running must follow
  `runHeld` with `runReady` once the drain ends, and shutdown fails held runs
  with `done(1)`. When the router stops on an error it must exit without
  answering them: the engine's crash path then retries each run once, which a
  `done(1)` would prevent. Adding a continuation variant means updating
  `WorkerMessage::is_continuation()` (`matches!` won't fail to
  compile), each wrapper's `dispatch_message` (`luchta-command-filter`,
  `luchta-extra-resolve-worker`, `luchta-file-exists-filter`,
  `luchta-lazy-worker`, `luchta-yarn-filter`) to call `forward_continuation`,
  `crates/luchta-worker-watcher/src/generation.rs` (`in_flight_kind` →
  `InFlightKind::Run`, `tracked_kind` → `None`), and
  `packages/workers/src/runtime/runWorker.ts` (whose `switch` has a `default:`
  branch).

## Engine admission (`crates/luchta-engine/src/worker/manager/admitted*`)

- `admitted/grant.rs::grant_token_from` uses `fetch_add` plus modulo folding
  into `1..=MAX_SUBTASK_GRANT` (2^53−1 so JS `JSON.parse` echoes grants
  exactly). Avoid `AtomicU64::fetch_update`, which is deprecated on recent
  stable Rust.
- `Attempt::on_subtask_done` checks both grant presence and key match before
  removing from `Attempt.dispatched`, so a mismatched key cannot consume a live
  grant.
- A held run owns no weight (`Attempt.held` means `self.admission.parent` is
  `None`). Its `runReady` acquisition uses `Attempt.pending`, the same slot as
  subtask acquisitions, so dropping the attempt cancels either, and skips the
  memory-pressure gate (`admitted/held.rs`, `admitted/grant.rs::resume_run`).
  `Attempt::on_held` must emit `run_held` before clearing
  `self.admission.parent`: dropping the permit first can wake a queued
  acquisition on another thread and let its grant appear ahead of `run_held` in
  the trace. `resume_run` emits `run_resumed` only after sending `resumeRun`,
  so a failed write drops the permit without logging a resume.
- `check_spawn_version` checks each `spawnSubtasks` frame independently against
  `1..=offered`.
- `admitted/tests/harness.rs::check_conservation` checks `in_use <= handed_out`
  and relies on trace events being emitted synchronously next to the semaphore
  operation on a current-thread runtime.

## Watcher stdout reader and paused-time tests

- In `crates/luchta-worker-watcher/src/router.rs`, the event that ends a
  generation early (`StdinFailed` or `ShutdownForce`) must come from that
  generation's stdout reader, after the last line it forwards. A separate timer
  or task shares the event channel but not the reader's order, so its event can
  overtake a buffered `done` (#1391). The router asks for a forced shutdown by
  setting `ReaderLink::force_deadline`, one `watch` value every generation's
  reader observes, so a replacement started late in a shutdown keeps the same
  deadline. `ShutdownForce` carries the generation id so a stale one is ignored.
- `receive_stdout_before` checks `tokio::time::Instant::now() >= deadline`
  explicitly before calling `tokio::time::timeout_at(deadline, rx.recv())`.
  `timeout_at` polls the inner future once before checking the deadline, so
  without that guard a delegate whose channel stays ready extends the cap
  (500 ms after a stdin failure, 1 s after the shutdown grace) indefinitely.
- To test `spawn_stdout_reader` deterministically without a child process, use
  `#[tokio::test(start_paused = true)]` (enabled by the `tokio` `test-util`
  dev-dependency in `crates/luchta-worker-watcher/Cargo.toml`) and
  `stalled_stdout_reader()`: fill a capacity-1 `events_tx` with
  `RouterEvent::FileChanged`, and fail the stdin `oneshot` or set
  `force_deadline` before the first `await` so the current-thread runtime lets
  the reader observe it first.
- `finish_raw_stdout` (`src/proxy.rs`) aborts after `RAW_STDOUT_DRAIN_TIMEOUT`
  (1 s) because the caller shutting the delegate down (such as the watcher
  router) may be the only consumer of its stdout channel; after `rx.close()`, a
  parked sender returns `Err` and exits without hitting the abort.

## Subtask E2E tests (`crates/luchta-cli/tests/worker_subtasks_e2e.rs`)

- `luchta run` fast-stop cancels sibling crash-retries on first failure; pass
  `--continue` when asserting a bad `spawnSubtasks` kills only the offender
  while a sibling retries and succeeds.
- In `fixtures/subtask_worker.py`, emit `spawning` before sending a bad
  `spawnSubtasks` frame: the engine may kill the worker immediately on receipt
  before a post-send log line hits disk.
- `Fixture::new` inserts `tasks_json` directly into the generated config, so
  bare task names match every package; use `pkg#task` keys to target one.
- Workers inherit luchta's environment, but `scripts/nextest-hermetic.sh`
  removes most variables before a test starts, so one set in front of
  `cargo nextest run` doesn't reach them. Set it in the test, or on the
  worker's command line as `Wrapper::ReloadedWatcher` does.
- Don't poll the scheduling trace while luchta runs. It goes through a
  `BufWriter` that is written out when it fills up or the run ends. Wait for
  the fixture's `events.log` or a log the wrapper writes instead.
- Wrap spawned `luchta watch` children in `Drained` so stdout/stderr pipes
  drain continuously and an early exit fails immediately instead of waiting for
  `STEP_TIMEOUT`.
