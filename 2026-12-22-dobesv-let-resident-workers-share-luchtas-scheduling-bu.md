# Production-ready resident-worker subtasks: harden Luchta, release, roll out through buildbox and app

Fix the watcher failure path, freeze subtask protocol v1 (attempt-scoped grants, version negotiation, off switch), document known gaps, then ship via Luchta release -> k8s-manifests buildbox -> app PR.

## Summary

The proof of concept let opted-in resident workers announce weighted subtasks that Luchta admits through its shared weight budget. This stage makes it production-ready and ships it. On the Luchta branch it fixes the watcher failure path, makes `subtaskDone` attempt-scoped with grant tokens, freezes the frames as subtask protocol v1 with version negotiation and an engine-side off switch, and documents the gaps that remain (resources outside the budget, and weight released before a crashed worker's work has stopped). Then it rolls out in a fixed chain: Luchta PR, Luchta release, a `k8s-manifests` buildbox image with that version, and an app PR that pins the Luchta version and the matching buildbox image tag.

## Issue

https://github.com/dobesv/luchta/issues/1375

## Context

### Goals and Non-Goals

Goals (2026-12-22):
- **G1 (L1) Watcher failure path.** A router stall over 500 ms can't turn a worker's already-written `done(0)` into `done(1)`. Output discarded on this path is logged. The merged stdout reader gets direct tests, and the two fragile tests become deterministic.
- **G2 (L2) Attempt-scoped `subtaskDone`.** A late `subtaskDone` from an earlier run of the same task id on the same resident process can't release a later run's grant.
- **G4 (L4) Stable protocol.** Subtask frames become protocol v1 with version negotiation. The "experimental" label on subtasks is removed. An engine-side CLI flag and env var turn off offering subtasks, so CI can roll back without a new image.
- **G5 (L5) Documented gaps.** The README states that per-package Jest workers and worker-global Mongo/Redis sit outside the weight budget, and documents the stop-before-release gap.
- **G6 App adoption.** The app's `testRunner` moves to protocol v1. Integration-test subtasks get weight 3 in CI (D7). Storybook stays on the worker-local queue. A rebenchmark gates the app PR.
- **G7 Delivery chain.** Luchta PR -> Luchta release -> `k8s-manifests` buildbox PR -> app PR pinning the release and matching image tag -> rollout.

Non-goals:
- **G3 (L3) stop-before-release on failure is deferred** (U4, option C). On crash, protocol violation or watcher failure, weight can still be released while the worker's wrapped work is still running. Documented as a known limitation.
- Also deferred: critical-path priority for subtasks, counting Jest workers or Mongo/Redis in the budget, Storybook on subtasks, and SHA256 verification of the Luchta tarball in `k8s-manifests`.

### Decisions and Design

User decisions (2026-12-22):
- **U1:** Deliver both a Luchta PR/release and an app PR, in the G7 chain with `k8s-manifests` in between.
- **U2:** Include L1, L2, L4, L5, the integration-test weight and the rebenchmark. Defer critical-path priority, budget accounting for Jest/Mongo/Redis, and Storybook.
- **U4:** Defer L3 (stop-before-release). Keep failure-path release behavior as in the PoC and document it.

Design decisions:
- **D1 Incompatible changes allowed now, frozen after.** Subtask frames have never been released. After this release the v1 shape is frozen: later changes are additive or bump the version.
- **D2 Grant tokens (G2).** The engine assigns each `runSubtask` a `grant` from a monotonic counter starting at 1, bounded to `1..=2^53-1` so JavaScript's `JSON.parse` echoes it exactly. `subtaskDone` must echo it after work has settled. The engine releases a grant only if `(id, key, grant)` matches an entry in the current attempt, validating before removing anything. Unknown, stale, duplicate or mismatched completions log a warning and release nothing. Engine job-end cleanup still releases outstanding weight as before (deferred L3). `Attempt.dispatched` is keyed by grant. Wrappers forward `grant` unchanged.
- **D3 v1 contract (G4).**
  - `run`: existing request plus optional `subtasks: <u32>` (highest supported version; this release: `1`). Serde `default` + `skip_serializing_if`, so old wrappers that re-serialize `run` still drop it.
  - `spawnSubtasks`: `{type, id, version, subtasks: [{key, weight}]}`. `version` is required in `1..=offered`. Rust declares `version: Option<u32>` with `default` + `skip_serializing_if` so missing or `null` reaches the engine's live protocol error path instead of failing decoding in wrappers. Other non-integer values fail JSON decoding and follow the existing malformed-frame policy.
  - `runSubtask`: `{type, id, key, weight, grant}`.
  - `subtaskDone`: `{type, id, key, grant}`.
  - Workers must send `subtaskDone` for every grant received before `done`, at any exit code. Today the engine only enforces this for `done(0)`; non-zero exit enforcement is left to deferred L3.
- **D4 Off switch.** `--no-worker-subtasks` on `luchta run` and `luchta watch`, plus env `LUCHTA_NO_WORKER_SUBTASKS` (truthy parsing via `parse_truthy_env_value`), wired to `WeightedExecutor.offer_subtasks`.
- **D5 Labels.** Remove the experimental label for subtasks in README and AGENTS.md; keep it for the trace format. `.changeset/worker-subtasks.md` stays `luchta: minor`.
- **D6 Watcher output boundary (G1).** The 500 ms deadline applies only to receiving from the delegate's stdout channel, checked before each receive even when another line is ready. On expiry the reader closes the channel, drains buffered lines (at most 64) without a deadline, logs discarded output, and sends `StdinFailed`.
- **D7 App integration-test weight.** In CI with subtasks on, integration-test subtasks use weight 3. With subtasks off (`LUCHTA_TEST_SUBTASKS=0` or `--no-worker-subtasks`), the local queue keeps weight 6.
- **D8 Rebenchmark gate.** Default local queue vs per-file subtasks at D7 weight (11 packages, `build:types`/`build:web`/`test`, `--max-weight 24`, cold reset, >=4 alternating quiet rounds with load1 < 10% of CPU count). Pass requires subtasks quiet median no slower than baseline, green runs with identical normalized CTRF and coverage, nonzero grants in v1 runs, zero in fallback runs.
- **D9 Human gates and rollout.** Merges, Prepare Release workflow, and app PR approval for Tide are user actions. Rollout proof is captured before approval inside the pinned buildbox image (cold unscoped run with CI test-job env proving `luchta --version`, weight-3 grants, and zero grants with `LUCHTA_NO_WORKER_SUBTASKS=1`).

Visual: [Subtask protocol v1 and delivery chain](visual-5fa5ed5af2a10ca1bd16024123e06cad1a1fcd3ef07fdc53b09948ad9bd3c583.html)

## Tasks

- [x] **T1: Watcher stdout failure path (G1)** — `completed`
  - Implemented D6 in `crates/luchta-worker-watcher/src/router.rs` (`forward_stdout`, `receive_stdout_before`, `forward_buffered_stdout`) and abort logging in `crates/luchta-worker/src/proxy.rs` (`finish_raw_stdout` / `log_discarded_raw_stdout`).
  - Added 3 paused-time reader tests (`stdout_reader_*`), rewrote `done_written_before_stdin_failure_keeps_its_exit_code` with a full capacity-1 event channel and 700 ms stalls, and made `raw_delegate_shutdown_finishes_while_stdout_receiver_is_full` wait on `stdout.capacity() == 0` and assert the abort log.
  - Verified: 5 target tests passed 50/50 stress runs, 163/163 crate tests, fmt/clippy/quality clean. Commits `f6462c8` + `2c19446`.

- [x] **T2: Subtask protocol v1: grant tokens, version negotiation, off switch (G2, G4)** — `completed`
  - Implemented D2, D3, D4, D5 across `luchta-worker`, `luchta-engine`, `luchta-worker-watcher`, all five wrappers, `luchta-cli`, fixtures, `subtask_worker.py`, docs, and changeset.
  - Verified: 390/390 across 9 workspace crates, 847/847 `luchta-cli` (incl. 18/18 `worker_subtasks_e2e`), 12/12 Python trace tests, fmt/clippy/quality 0 added (2 resolved). Commits `217855f..b500724`.

- [~] **T3: Docs, full checks, Luchta PR (G5, G7)** — `blocked` (awaiting PR delivery)
  - Documented G5 known gaps (out-of-budget Jest/Mongo/Redis and stop-before-release) in `README.md` and `.changeset/worker-subtasks.md`. Added `grant_token_from` helper + 3 unit tests, documented `grant` in `sched_trace`, fixed an E2E race in bad-spawn-version tests (`spawning` logged before sending).
  - Review follow-up added offer clamping (`clamp_subtask_offer()`) in forwarders, negotiated-version stamping in SDK `JobContext::spawn_subtasks`, clarified missing/`null`/decimal/exponent version errors in README and changeset, corrected `with_subtask_grants` doc comment, and captured contributor invariants in `crates/luchta-worker/AGENTS.md` and root `AGENTS.md`.
  - Full pre-submit pipeline passed on `507c3f3`: fmt, clippy (`-D warnings`), workspace nextest (2371 passed / 3 skipped per final run), `cargo xtask quality` (0 added), Python tests (12 OK), Windows cross-clippy pass. Subsequent commits are docs/comments only.

- [~] **T4: App testRunner on protocol v1, weights, rebenchmark (G6)** — `in_progress`
  - Phase 1 complete on app branch `luchta-worker-subtasks` (`0e77918138b`): protocol v1, byte-identical fixtures, settlement test, D7 weights (`LUCHTA_TEST_SUBTASK_JEST_INT_WEIGHT=3`, `LUCHTA_TEST_JEST_INT_WEIGHT=6` unchanged), smoke/equivalence runs all match, 297 pass / 1 skip / 0 fail in `@formative/luchta`, parameterized D8 drivers ready.
  - Remaining: quiet-host D8 rebenchmark against the delivered Luchta PR head.

- [ ] **T5: Confirm the Luchta release** — `pending`
  - Confirm tag `luchta/v<version>` (expected `0.4.0`) contains the merged PR and publishes `luchta-v<version>-x86_64-unknown-linux-musl.tar.gz`.

- [ ] **T6: `k8s-manifests` buildbox bump** — `pending`
  - Bump `.tool-versions` (`luchta <version>`), wait for Prow `build-formative-buildbox-image` writeback, validate with `tools/scripts/validate-all.sh`.

- [ ] **T7: App PR with pins, then rollout check** — `pending`
  - Rebase app branch, pin Luchta version and buildbox image tag, pass CI, capture pinned-image rollout proof (weight-3 grants on, zero grants with `LUCHTA_NO_WORKER_SUBTASKS=1`), confirm merge contains pins.

## Decisions and learnings

### Repository baseline & release chain
- Branch `dobesv/let-resident-workers-share-luchtas-scheduling-bu` starts from workspace version `0.3.13`; `.changeset/worker-subtasks.md` is `luchta: minor` (expected release `0.4.0`).
- Knope Prepare Release workflow (`.github/workflows/release-prepare.yaml`) tags `luchta/v<version>`, triggering `.github/workflows/release.yaml` to publish the musl tarball consumed by `SmartestEdu/k8s-manifests`.
- `SmartestEdu/k8s-manifests` pins Luchta in `.tool-versions`; Prow presubmit `build-formative-buildbox-image` builds and pushes a writeback commit updating `.prow.yaml`, `configuration/prow/staging/config.yaml`, and `configuration/agent-sandboxes/base/kustomization.yaml`.
- `SmartestEdu/app` pins versions in `.tool-versions`, `.prow.yaml` (`&buildbox-image`), and root `Dockerfile` (`FROM`); `luchta-config.mts` `#check-luchta-version` enforces `.tool-versions` matching.

### Protocol v1 contract & fixtures
- Byte-exact fixtures in `crates/luchta-worker/tests/fixtures/subtasks/` (round-tripped in `tests/subtask_fixtures.rs`, mirrored identically in `SmartestEdu/app`):
  - `run-request-offer.json`: `{"type":"run","id":"pkg#build","command":"tsc -b","cwd":"/repo/pkg","env":{"NODE_ENV":"production"},"subtasks":1}`
  - `run-request-legacy.json`: `{"type":"run","id":"pkg#build","command":"tsc -b","cwd":"/repo/pkg","env":{"NODE_ENV":"production"}}`
  - `spawn-subtasks.json`: `{"type":"spawnSubtasks","id":"pkg#build","version":1,"subtasks":[{"key":"project-a","weight":1},{"key":"project-b","weight":3}]}`
  - `spawn-subtasks-no-version.json`: `{"type":"spawnSubtasks","id":"pkg#build","subtasks":[{"key":"project-a","weight":1}]}` (decodes; engine rejects as protocol error)
  - `run-subtask.json`: `{"type":"runSubtask","id":"pkg#build","key":"project-b","weight":3,"grant":42}`
  - `run-subtask-max-grant.json`: `{"type":"runSubtask","id":"pkg#build","key":"project-b","weight":3,"grant":9007199254740991}`
  - `subtask-done.json`: `{"type":"subtaskDone","id":"pkg#build","key":"project-b","grant":42}`
- `SUBTASK_PROTOCOL_VERSION = 1`, `MAX_SUBTASK_GRANT = (1 << 53) - 1`.
- Forwarders (`DelegateHandle::send_inner` in `proxy.rs`, `handle_inbound` in watcher `router.rs`) call `clamp_subtask_offer()` before forwarding `run`, lowering offers to this build's version and dropping `0`.
- SDK `JobContext::spawn_subtasks` stamps the negotiated version (`min(offer, SUBTASK_PROTOCOL_VERSION)`); `WorkerResponse::spawn_subtasks_at` is an additive public helper.
- `subtask_dispatched` trace events include `grant` (additive; trace format remains experimental).
- Missing `grant` in `subtaskDone` is a decode error (malformed frame); unknown, stale, or key-mismatched grants warn and release nothing.
- Missing or `null` `spawnSubtasks.version`, or integer outside `1..=offered`, triggers `abort_violating_worker`; decimal/exponent forms (`1.0`, `1e0`) fail JSON decoding.

### Implementation & test learnings
- **T1 (watcher):** `tokio::time::timeout_at` polls the inner future before checking the deadline, so D6 requires an explicit `Instant::now() >= deadline` guard in `receive_stdout_before`. On a current-thread runtime, pre-filling a capacity-1 `events_tx` and failing stdin before the first await makes paused-time tests deterministic. After `rx.close()`, parked delegate stdout sends get `Err` and exit cleanly without hitting `finish_raw_stdout`'s 1 s abort. Non-blocking follow-up noted: assert watcher stderr contains the discard log in `done_written_before_stdin_failure_keeps_its_exit_code`.
- **T2 (protocol v1):** `luchta run` fail-fast cancels sibling crash-retries, so E2E protocol-error tests pass `--continue` to observe sibling retry. Use `pkg#task` keys in E2E fixtures to target one package. `AtomicU64::fetch_update` is deprecated on stable 1.100.1, so `grant_token_from` uses `fetch_add` folded into `1..=MAX_SUBTASK_GRANT`. Version negotiation lives in `admitted/version.rs` to stay under rustqual's line limit.
- **T3 (docs, checks & review follow-ups):** Fixture `subtask_worker.py` logs `spawning` before sending bad `spawnSubtasks` because the engine kills offending workers immediately on receipt. `.config/nextest.toml` puts `worker_subtasks_e2e` and `worker::manager::` in `watch-e2e` (`max-threads = 4`), so default workspace parallelism passes without manual `-j 4`.
- **Quality gate pitfalls:** Stale `// qual:allow(...)` and `// qual:test_helper` suppressions trigger rustqual findings. `srp_struct` (LCOM4) flags test helper structs whose methods touch disjoint fields; prefer free functions.
- **T4 (app port):** `luchta-tsc-worker` wasn't rebuilt during local install due to shallow `vendor/typescript`, but the branch diff in `patches/`, `xtask/`, `vendor/`, and `crates/luchta-tsc-worker/` is empty, so no impact on protocol v1 or D8. In smoke tests (`smoke.py`), all modes matched results and coverage (`ALL MATCH`), with 17/17 grants in `subtasks` (jest-int weight 3), 0 grants in `baseline` and `--no-worker-subtasks` (jest-int weight 6), and 0 grants for cold `--storybook`. Validation benchmark run completed in 265.9 s (178 grants) on a non-quiet host (load1 2.87 / nproc 24).
- **Contributor docs:** Captured subtask protocol v1, forwarder clamping, engine admission, watcher paused-time testing, and E2E conventions in `crates/luchta-worker/AGENTS.md`, indexed in root `AGENTS.md`. Reconciled root `README.md` with `crates/luchta-worker-watcher/README.md` §3 on the 500 ms read cap / OS pipe boundary.

### Deferred L3 stop-before-release research (kept for a later stage)
- Current failure paths can release weight while wrapped child processes (including detached Jest children) remain running: engine observes only outer `sh` exit; wrappers spawn delegates with `process_group(0)` and don't handle SIGTERM; `crashed_error_for` waits 250 ms without killing; `TERMINATE_GRACE` (1 s) < wrapper `SHUTDOWN_TIMEOUT` (5 s); `grant.rs` drops acquired permits if enqueue fails or send is cancelled.
- Recommended future design: per-`WorkerHandle` `Running -> Stopping -> Stopped(Confirmed|Unconfirmed)` barrier; split grant acquisition from writer handoff (`HeldUnsent` -> `published` -> `settled`); terminal table enforcing `subtaskDone` for non-zero `done` with unsettled published grants; watcher fencing without synthesizing `subtaskDone`; confirmed stop via managed launch/TERM propagation or cgroup v2. Documenting the v1 completion contract now keeps future enforcement within v1.

### Verification summary
- **T1:** 5 target tests 50/50 stress (181.3 s), 163/163 in watcher/worker crates, fmt/clippy/quality clean.
- **T2:** 390/390 across 9 workspace crates, 847/847 `luchta-cli` (3 skipped), 18/18 E2E, 12/12 Python, fmt/clippy/quality 0 added (2 resolved).
- **T3 (pipeline at `56e5daa`, follow-up fixes through `507c3f3`, docs through `58fc6af`):** fmt, clippy (`-D warnings`), workspace nextest, 5x stress, `cargo xtask quality` (0 added, 16 resolved at T3 check), Python trace tests (12 OK), Windows cross-clippy, `xtask install` (15/15), `xtask build-worker` passed.
- **T4 phase 1:** `@formative/luchta` 297 pass / 1 skip / 0 fail, `tsc --noEmit` clean, `lint:changed` and `oxfmt` clean, smoke/equivalence `ALL MATCH`.
