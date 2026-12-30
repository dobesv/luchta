# luchta-worker

Contributor invariants for the worker protocol, subtask protocol v1, forwarders,
and subtask tests. See root `README.md` ("Worker subtasks") for the wire
contract and known gaps, and `../luchta-worker-watcher/README.md` §3 for the
watcher's post-failure output boundary.

## Subtask protocol v1 and forwarders

- Keep `WorkerResponse::SpawnSubtasks.version` as `Option<u32>` with
  `#[serde(default, skip_serializing_if = "Option::is_none")]` (`src/lib.rs`).
  Changing it to `u32` turns a missing or `null` version into a decode crash
  inside a wrapper before it reaches
  `luchta-engine/src/worker/manager/admitted/version.rs::check_spawn_version`,
  which is what reports it as a live protocol error for the offending job.
- `tests/fixtures/subtasks/*.json` are canonical, byte-exact round-trip fixtures
  checked by `tests/subtask_fixtures.rs` (including serde struct field order)
  and mirrored by the TypeScript runtime in `SmartestEdu/app`. Any change to a
  frame shape or field order is a protocol change; update the TS copy and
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
  checks grants `[(1 << 53) - 1, 7]`) for any new bundled wrapper binary.
- A wrapper binary's `main` must go through `run_wrapper_main`
  (`src/wrapper_main.rs`): dropping the runtime waits for tokio's blocked stdin
  read, so a failed wrapper would hang its caller (#1406). Cover a new one with
  `luchta_test_support::stdin_open::assert_fails_with_stdin_open`.
- `MessageRouter::handle_inbound` routes `WorkerMessage::RunSubtask` even while
  `shutting_down` is true so an in-flight parent can finish.

## Engine admission (`crates/luchta-engine/src/worker/manager/admitted*`)

- `admitted/grant.rs::grant_token_from` uses `fetch_add` plus modulo folding
  into `1..=MAX_SUBTASK_GRANT` (2^53−1 so JS `JSON.parse` echoes grants
  exactly). Avoid `AtomicU64::fetch_update`, which is deprecated on recent
  stable Rust.
- `Attempt::on_subtask_done` checks both grant presence and key match before
  removing from `Attempt.dispatched`, so a mismatched key cannot consume a live
  grant.
- `check_spawn_version` checks each `spawnSubtasks` frame independently against
  `1..=offered`.
- `admitted/tests/harness.rs::check_conservation` checks `in_use <= handed_out`
  and relies on trace events being emitted synchronously next to the semaphore
  operation on a current-thread runtime.

## Watcher stdout failure path and paused-time tests

- In `crates/luchta-worker-watcher/src/router.rs`, `receive_stdout_before`
  checks `tokio::time::Instant::now() >= deadline` explicitly before calling
  `tokio::time::timeout_at(deadline, rx.recv())`. `timeout_at` polls the inner
  future once before checking the deadline, so without that guard a delegate
  whose channel stays ready extends the 500 ms cap indefinitely.
- To test `spawn_stdout_reader` deterministically without a child process, use
  `#[tokio::test(start_paused = true)]` (enabled by the `tokio` `test-util`
  dev-dependency in `crates/luchta-worker-watcher/Cargo.toml`) and
  `stalled_stdout_reader()`: fill a capacity-1 `events_tx` with
  `RouterEvent::FileChanged` and fail the stdin `oneshot` before the first
  `await` so the current-thread runtime lets the reader observe the failure
  first.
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
- Wrap spawned `luchta watch` children in `Drained` so stdout/stderr pipes
  drain continuously and an early exit fails immediately instead of waiting for
  `STEP_TIMEOUT`.
