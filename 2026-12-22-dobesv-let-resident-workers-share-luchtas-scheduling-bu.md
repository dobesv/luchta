# Production-ready resident-worker subtasks: harden Luchta, release, roll out through buildbox and app

## Summary
Fix the watcher failure path, freeze subtask protocol v1 (attempt-scoped grants, version negotiation, off switch), document known gaps, then ship via Luchta release -> k8s-manifests buildbox -> app PR.

Issue: https://github.com/dobesv/luchta/issues/1375 (PoC report: https://github.com/dobesv/luchta/issues/1375#issuecomment-7934874161)

The prior proof of concept (`resident-worker-dynamic-capacity`, complete, T1–T6) let opted-in resident workers announce weighted subtasks that Luchta admits through its shared weight budget. This stage hardens the watcher failure path, makes `subtaskDone` attempt-scoped with grant tokens, freezes the frames as subtask protocol v1 with version negotiation and an engine-side off switch, documents remaining gaps, and rolls out through Luchta PR -> Luchta release -> `k8s-manifests` buildbox image -> app PR pinning the release and matching image tag.

## Context

### Goals and Non-Goals
Goals (2026-12-22):
- **G1 (L1) Watcher failure path.** A router stall over 500 ms can't turn a worker's already-written `done(0)` into `done(1)`. Discarded output is logged. The merged stdout reader gets direct tests, and the two fragile tests become deterministic.
- **G2 (L2) Attempt-scoped `subtaskDone`.** A late `subtaskDone` from an earlier run of the same task id on the same resident process can't release a later run's grant.
- **G4 (L4) Stable protocol.** Subtask frames become protocol v1 with version negotiation. The "experimental" label on subtasks is removed. An engine-side CLI flag and env var turn off offering subtasks, so CI can roll back without a new image.
- **G5 (L5) Documented gaps.** README states per-package Jest workers and worker-global Mongo/Redis sit outside the weight budget, and documents the stop-before-release gap below.
- **G6 App adoption.** The app's `testRunner` moves to protocol v1. Integration-test subtasks get weight 3 in CI (D7). Storybook stays on the worker-local queue. A rebenchmark gates the app PR.
- **G7 Delivery chain.** Luchta PR -> Luchta release -> `k8s-manifests` buildbox PR -> app PR pinning the release and matching image tag -> rollout.

Non-goals:
- **G3 (L3) stop-before-release on failure is deferred** (U4, option C). On crash, protocol violation or watcher failure, weight can still be released while wrapped work (node, Jest) is running. Documented in T3; research kept below.
- Also deferred: critical-path priority for subtasks, counting Jest workers or Mongo/Redis in the budget, Storybook on subtasks, and SHA256 verification of the Luchta tarball in `k8s-manifests`.

### Decisions and Design
User decisions (2026-12-22):
- **U1:** Deliver both a Luchta PR/release and an app PR, with `k8s-manifests` in between.
- **U2:** Include L1, L2, L4, L5, integration-test weight and rebenchmark. Defer critical-path priority, Jest/Mongo/Redis accounting, and Storybook.
- **U4:** Defer L3 (stop-before-release). Keep PoC failure-path release behavior and document it.

Delegated design decisions:
- **D1 Incompatible changes allowed now, frozen after.** After this release the v1 shape is frozen; later changes are additive or bump the version.
- **D2 Grant tokens (G2).** Engine assigns each `runSubtask` a monotonic `grant` in `1..=2^53-1` (exact in JS `JSON.parse`). `subtaskDone` must echo it and is sent only after work for that grant settles. Engine releases on `subtaskDone` only when `(id, key, grant)` matches an unsettled entry in the current attempt, validating before removing. Unknown, stale, duplicate, or mismatched completions warn and release nothing. `Attempt.dispatched` is keyed by grant (retaining key). Rust SDK drops subtask frames after job end; wrappers forward `grant` unchanged.
- **D3 v1 contract (G4).**
  - `run`: existing request plus optional `subtasks: <u32>` (highest supported version, `1`; omitted means not offered). Serde `default` + `skip_serializing_if` so old wrappers drop it.
  - `spawnSubtasks`: `{type, id, version, subtasks: [{key, weight}]}`. `version` required in `1..=offered`. Rust declares `version: Option<u32>` so wrappers forward missing/`null` and the engine rejects them as live protocol errors. Non-integer forms (e.g. `1.0`, `1e0`) fail JSON decoding.
  - `runSubtask`: `{type, id, key, weight, grant}`.
  - `subtaskDone`: `{type, id, key, grant}`.
  - Completion contract: workers must send `subtaskDone` for every received grant before `done` at any exit code (today the engine enforces this for `done(0)` only; non-zero enforcement is deferred to L3).
- **D4 Off switch.** `--no-worker-subtasks` on `luchta run` and `luchta watch`, plus `LUCHTA_NO_WORKER_SUBTASKS` via `parse_truthy_env_value`. Wired to `WeightedExecutor.offer_subtasks`.
- **D5 Labels.** Remove experimental label for subtasks in README and AGENTS.md; keep it for trace format. `.changeset/worker-subtasks.md` stays `luchta: minor`.
- **D6 Watcher output boundary (G1).** 500 ms deadline applies only to receiving from the delegate stdout channel and is checked before each receive (computed from failure timestamp). On expiry, reader closes channel, drains already-buffered lines (cap 64) without a deadline, logs discarded output, then sends `StdinFailed`.
- **D7 App integration-test weight.** CI subtasks use weight 3 (`LUCHTA_TEST_SUBTASK_JEST_INT_WEIGHT: '3'`). Local queue / fallback keeps weight 6 (`LUCHTA_TEST_JEST_INT_WEIGHT: '6'`).
- **D8 Rebenchmark gate.** Local queue vs per-file subtasks at D7 weight, 11 packages (`build:types`, `build:web`, `test`), `--max-weight 24`, cold reset, alternating rounds. Quiet means 1-min load1 < 10% of `nproc`. Pass requires >=4 quiet runs/mode, subtasks median <= baseline, all green with identical CTRF+coverage, nonzero grants on subtasks and zero on baseline.
- **D9 Human gates and rollout.** Merging PRs, running Prepare Release, and approving the app PR are user gates. Rollout proof runs cold unscoped integration tests inside the pinned buildbox image before approval, verifying `luchta --version`, weight-3 grants, and zero grants with `LUCHTA_NO_WORKER_SUBTASKS=1`.

Visual: [Subtask protocol v1 and delivery chain](visual-5fa5ed5af2a10ca1bd16024123e06cad1a1fcd3ef07fdc53b09948ad9bd3c583.html).

## Tasks

### T1: Watcher stdout failure path (G1) — completed
Done (initial `f6462c8` + hardening `2c19446`). Implemented D6 in `crates/luchta-worker-watcher/src/router.rs` (`forward_stdout`, `receive_stdout_before`, `forward_buffered_stdout`) and discard logging in `crates/luchta-worker/src/proxy.rs` (`finish_raw_stdout` / `log_discarded_raw_stdout`). Added 3 paused-time unit tests (`stdout_reader_*`), rewrote `done_written_before_stdin_failure_keeps_its_exit_code`, and made `raw_delegate_shutdown_finishes_while_stdout_receiver_is_full` wait on `stdout.capacity() == 0` and assert the abort log. Verified 50/50 stress pass, 163/163 crate tests, fmt/clippy/quality clean.

### T2: Subtask protocol v1: grant tokens, version negotiation, off switch (G2, G4) — completed
Done (initial `217855f..b500724`). Implemented D2–D5 across `luchta-worker`, `luchta-engine` (`admitted.rs`, `admitted/grant.rs`, `admitted/version.rs`), `luchta-worker-watcher`, all 5 wrapper crates, `luchta-cli`, byte-exact v1 fixtures, `subtask_worker.py`, `README.md`, `AGENTS.md`, and `.changeset/worker-subtasks.md`. Verified: 390/390 across 9 crates, 847/847 `luchta-cli -j 4` (18/18 `worker_subtasks_e2e`), 12/12 Python tests, fmt/clippy/quality clean (0 added, 2 resolved).

### T3: Docs, full checks, Luchta PR (G5, G7) — in_progress
Stays `in_progress` until PR #1379 is merged at the human gate.
- Documented G5 known gaps (out-of-budget Jest/Mongo/Redis, deferred stop-before-release, and reload stall) and off switch.
- PR https://github.com/dobesv/luchta/pull/1379 opened (`6d42cd9` -> `ea3d8db` on `a023fd3`).
- CodeRabbit round 1 (`9effb60..84585c0`), Aristarchus cycle-3/4 fixes (`7b8b5f9`, `6067a72`), and doc/comment fix (`c31c731`) squashed into `ea3d8db` and pushed.
- CodeRabbit round 2 on `ea3d8db`: fixed shutdown-timeout vs buffered-`done` race (`ef99415`), fixed `wait_for_frame` deadline check before receive (`6f8411b`), and updated shutdown docs/comments/tests for the 1 s post-grace output drain (`74ee1c9`).
- Checks passed on `6f8411b`/`74ee1c9`: fmt, clippy `-D warnings`, Windows cross-clippy, `xtask quality` 0 added / 12 resolved, watcher+test-support nextest 67 passed, workspace nextest `-j 8` 2379 passed / 3 skipped.

### T4: App testRunner on protocol v1, weights, rebenchmark (G6) — completed
App branch `luchta-worker-subtasks` @ `0e77918138b` (worktree `/mnt/projects/formative/app-luchta-subtasks`, from `origin/master` `c638f06481f`, not pushed).
- Ported protocol v1, byte-identical 7 JSON fixtures, settlement test (`runPackageUnits.test.ts`), D7 weight override (`LUCHTA_TEST_SUBTASK_JEST_INT_WEIGHT=3`, keeping `LUCHTA_TEST_JEST_INT_WEIGHT=6`).
- Checks green: `@formative/luchta` 297 pass / 1 skip / 0 fail, `tsc --noEmit`, `lint:changed`, `oxfmt`, code health 0 new findings.
- Smoke matrix (4 packages, cold) ALL MATCH; Storybook 0 grants.
- D8 rebenchmark: **PASS** (5 quiet runs/mode, quiet medians subtasks **145.8 s** vs baseline **242.7 s**, -39.9% / 1.66x, identical CTRF and coverage across all 14 runs, 178/178/178 grants per subtasks run vs 0 on baseline).

### T5: Confirm the Luchta release — pending
Confirm tag `luchta/v<version>` (expected `0.4.0`), merge commit ancestry, and `luchta-v<version>-x86_64-unknown-linux-musl.tar.gz` asset after Prepare Release runs.

### T6: `k8s-manifests` buildbox bump — pending
Bump `.tool-versions` (`luchta <version>`) in `SmartestEdu/k8s-manifests`, wait for Prow `build-formative-buildbox-image` and its writeback commit, run `tools/scripts/validate-all.sh`, stop at D9 gate.

### T7: App PR with pins, then rollout check — pending
Rebase T4 branch onto `origin/master`, set `.tool-versions`, `.prow.yaml` `&buildbox-image`, and `Dockerfile` `FROM` pins, run CI + cold unscoped rollout proof in the pinned buildbox image, stop at D9 gate, then confirm merge commit contains pins.

## Success Criteria
- G1 -> T1: paused-time tests prove `done(0)` survives a >500 ms router stall, and discarded output is logged.
- G2 -> T2: lifecycle tests prove stale or mismatched grants release nothing.
- G4 -> T2: v1 frames with version negotiation, off switch by flag and env on `run` and `watch`, labels updated, old-wrapper fallback intact.
- G5 -> T3: README documents out-of-budget resources and deferred stop-before-release gap.
- G6 -> T4, T7: app runs v1 at D7 weight in CI, Storybook and fallbacks show zero grants, equivalence green, D8 gate passed.
- G7 -> T3, T5, T6, T7: Luchta PR merged and released, buildbox built, app PR green with pins, rollout proof verified, merge confirmed.

## Decisions and learnings

### Protocol v1 contract and fixtures
Fixtures live in `crates/luchta-worker/tests/fixtures/subtasks/` (one compact JSON line + `\n`, round-trip tested in `crates/luchta-worker/tests/subtask_fixtures.rs`):
- `run-request-offer.json`: `{"type":"run","id":"pkg#build","command":"tsc -b","cwd":"/repo/pkg","env":{"NODE_ENV":"production"},"subtasks":1}`
- `run-request-legacy.json`: `{"type":"run","id":"pkg#build","command":"tsc -b","cwd":"/repo/pkg","env":{"NODE_ENV":"production"}}`
- `spawn-subtasks.json`: `{"type":"spawnSubtasks","id":"pkg#build","version":1,"subtasks":[{"key":"project-a","weight":1},{"key":"project-b","weight":3}]}`
- `spawn-subtasks-no-version.json`: `{"type":"spawnSubtasks","id":"pkg#build","subtasks":[{"key":"project-a","weight":1}]}`
- `run-subtask.json`: `{"type":"runSubtask","id":"pkg#build","key":"project-b","weight":3,"grant":42}`
- `run-subtask-max-grant.json`: `{"type":"runSubtask","id":"pkg#build","key":"project-b","weight":3,"grant":9007199254740991}`
- `subtask-done.json`: `{"type":"subtaskDone","id":"pkg#build","key":"project-b","grant":42}`

Post-T2 review additions:
- SDK `JobContext::spawn_subtasks` stamps the negotiated version (`min(run_offer, SUBTASK_PROTOCOL_VERSION)`); added `WorkerResponse::spawn_subtasks_at`.
- Forwarders (`DelegateHandle::send_inner` in `proxy.rs`, watcher `handle_inbound` in `router.rs`) call `WorkerMessage::clamp_subtask_offer()` (lowering to `SUBTASK_PROTOCOL_VERSION` and dropping `0`).
- Engine checks each `spawnSubtasks` frame's version independently against `1..=offered`.
- `subtask_dispatched` trace event gained additive `grant` field (trace format remains experimental).
- `grant_token_from(&AtomicU64)` uses `fetch_add` + modulo fold into `1..=MAX_SUBTASK_GRANT` (avoiding deprecated `AtomicU64::fetch_update`), with unit tests for start-at-1, wrap, and overflow.

### Implementation learnings (T1–T3)
- **T1:** `spawn_stdout_reader` accepts channels directly, so paused-time tests pre-fill a capacity-1 `events_tx` and fail stdin before first await. `tokio::time::timeout_at` polls the inner future before checking the deadline, so `receive_stdout_before` checks `Instant::now() >= deadline` explicitly. After `rx.close()`, parked delegate stdout sends exit with `Err`.
- **T2:** `luchta run` fail-fast cancels sibling crash-retries; protocol-error E2E tests pass `--continue` to observe sibling retry. Use `pkg#task` keys in E2E fixtures. `admitted.rs` exceeded rustqual's 300-line limit, so negotiation moved to `admitted/version.rs`. Missing `grant` in `subtaskDone` is a decode error (malformed frame), not a stale warning.
- **T3:** Fixed E2E race in `subtask_worker.py` by logging `spawning` before sending bad `spawnSubtasks` (engine kills immediately on bad version). Updated `.changeset/worker-subtasks.md` and `README.md` to clarify missing/`null` versions are live protocol errors, decimal/exponent forms (`1.0`, `1e0`) fail JSON decoding, and forwarder clamps drop `0`.
- **Knowledge maintenance:** Added `crates/luchta-worker/AGENTS.md`, indexed it in root `AGENTS.md`, documented rustqual stale-suppression and `srp_struct` rules, and reconciled root `README.md` with `crates/luchta-worker-watcher/README.md` section 3.

### Review follow-ups on PR #1379
- **CodeRabbit round 1 (`9effb60`, `7f8df51`, `1647d50`, `84585c0`):**
  - `subtask_worker.py` teardown timeout returns False without logging `teardown-released`; `run_subtasks`/`run_fallback` send `done 1`.
  - Shell paths quoted in E2E and harness; `WorkerGuard` kills+waits child on drop unless disarmed.
  - `io_tasks.rs` counts worker writes only after write succeeds (`write_worker_request`).
  - `GateWaitSpan` drop emits `gate_wait_end` with reason `"cancelled"`.
  - Split `ProxyError::StdinWriterFailed` vs `StdinClosed`: on `StdinWriterFailed` or shutdown, `route_subtask_grant` leaves the parent in flight so the delegate's buffered lines forward before synthetic terminals.
  - `luchta_worker::StdinFailure{error, at}` stamps failure time; `forward_stdout` deadline is `at + 500 ms`.
  - Documented watcher reload stall (engine charges weight before `run`, watcher holds it in `pending` during drain, draining parent releases its weight at `spawnSubtasks`, next units can queue behind held weight until 600 s `DRAIN_TIMEOUT`).
- **Aristarchus cycles 3–4 (`7b8b5f9`, `6067a72`) + `c31c731`:**
  - Added Unix tests `delivered_request_counts_one_frame_and_its_newline` and `failed_request_write_is_not_counted`.
  - Added router tests `grant_rejected_during_shutdown_keeps_delegate_done` and `grant_rejected_during_shutdown_fails_silent_parent_at_timeout`.
  - Rewrote watcher README "How it works" and shutdown step 6 (`RawDelegate::shutdown`: close stdin, abort stdin task, SIGTERM, SIGKILL after 5 s `SHUTDOWN_TIMEOUT`; separate 3 s watcher grace).
  - Updated `StdinClosed` docs, reload-stall wording, `sched_trace.rs` delivered-only `io_totals`, and `wait_for_gate` comment (`would_hold` pressure read vs `pass`).
  - Removed duplicate `luchta_test_support::shell_quote` in favor of `luchta_worker::shell_single_quote`.
  - Cycle 4 approved `84585c0..6067a72`; doc fixes in `c31c731`; squashed and pushed as `ea3d8db` on `a023fd3`.
- **CodeRabbit round 2 on `ea3d8db` (`ef99415`, `6f8411b`, `74ee1c9`):**
  - `router.rs` shutdown timeout vs buffered `done`: Tokio's bounded mpsc hands out permits FIFO, so `ShutdownTimeout` could queue between a reader's parked `log` and its next `done`, failing the job with `done(1)` and dropping the real terminal (reproduced 3/3 in `shutdown_timeout_forwards_done_buffered_behind_full_channel`). Fixed by scheduling `RouterEvent::ShutdownForce` after `SHUTDOWN_OUTPUT_DRAIN` (1 s) when work is still in flight, keeping event handling alive; idle workers still terminate immediately at 3 s.
  - `crates/luchta-test-support/src/subtasks.rs` `wait_for_frame`: `recv_timeout(Duration::ZERO)` still returns queued frames, so the deadline is now checked before each receive (and the two timeout panics are folded into one).
  - `74ee1c9` updated `crates/luchta-worker-watcher/README.md`, `SHUTDOWN_GRACE` docs (noting the engine's 5 s budget), router comments, busy-worker timeout test assertions, and `drain_remaining` wait margin; routed the drain timer through `schedule_event`.
  - Checks: `fmt --check`, `clippy -D warnings`, Windows cross-clippy, `scripts/tests` (12 ok), `xtask quality` vs `a023fd3` (0 added, 12 resolved), watcher+test-support nextest (67 passed), workspace nextest `-j 8` (2379 passed, 3 skipped; default 24 threads stalled unrelated E2E tests under host contention).

### D8 rebenchmark results (verified from raw artifacts)
- App: `/mnt/projects/formative/app-luchta-subtasks` @ `0e77918138b0ff8c8d2e94fcb6ef5a55b9a60a5c`, clean.
- Installed binaries: `/mnt/projects/luchta/.cargo-install/bin` built from `507c3f3` (`luchta 0.3.13`, mtimes 15:07–15:15 -0700, unchanged across all 14 runs).
- Workload: `luchta run build:types build:web test` for 11 packages, `--max-weight 24`, cold reset, alternating rounds 1–7. Quiet = `load1 * 10 < nproc` (`nproc=24`, threshold `2.4`).
- Runs (all exit 0, 0 failed tests, CTRF 3064/3064 + coverage identical across union of package sets):
  - `baseline-1`: 263.7 s, load1 9.36 (not quiet), 0 grants
  - `subtasks-1`: 145.8 s, load1 2.02 (quiet), 178/178/178 grants
  - `baseline-2`: 242.1 s, load1 2.26 (quiet), 0 grants
  - `subtasks-2`: 150.9 s, load1 3.79 (not quiet), 178/178/178 grants
  - `baseline-3`: 237.0 s, load1 2.44 (not quiet), 0 grants
  - `subtasks-3`: 149.3 s, load1 2.59 (not quiet), 178/178/178 grants
  - `baseline-4`: 239.1 s, load1 2.14 (quiet), 0 grants
  - `subtasks-4`: 144.3 s, load1 2.04 (quiet), 178/178/178 grants
  - `baseline-5`: 243.1 s, load1 2.33 (quiet), 0 grants
  - `subtasks-5`: 146.8 s, load1 2.18 (quiet), 178/178/178 grants
  - `baseline-6`: 244.7 s, load1 2.38 (quiet), 0 grants
  - `subtasks-6`: 145.8 s, load1 2.23 (quiet), 178/178/178 grants
  - `baseline-7`: 242.7 s, load1 1.95 (quiet), 0 grants
  - `subtasks-7`: 148.3 s, load1 2.34 (quiet), 178/178/178 grants
- Quiet medians: baseline **242.7 s** (n=5), subtasks **145.8 s** (n=5) — 39.9% faster (1.66x). Dispatched weights in subtasks: `{1: 86, 3: 92}`. Baseline local queue: `jest-int` at 6.

### Verification summary
- **T1:** PASS — 5 target tests 50/50 stress (181 s), 163/163 crate tests, fmt/clippy/quality clean.
- **T2:** PASS — 390/390 across 9 crates, 847/847 `luchta-cli -j 4` (18/18 E2E), 12/12 Python, fmt/clippy/quality 0 added / 2 resolved.
- **T4 phase 1:** PASS — byte-identical fixtures, settlement test, D7 weights, smoke matrix ALL MATCH, 297 pass / 1 skip / 0 fail, `tsc`/`lint:changed`/`oxfmt` clean.
- **T4 phase 2 (D8):** PASS — verified directly from raw run artifacts, CTRF, coverage, `sched.jsonl`, and `local.jsonl`.

### Repository knowledge snapshot
- Release: knope with `.changeset/worker-subtasks.md` (`luchta: minor`), no other pending changesets on `main` -> expected `0.4.0`. `release-prepare.yaml` (`workflow_dispatch`) commits `chore: prepare release` and tags `luchta/v<version>`; `release.yaml` publishes `luchta-v<version>-x86_64-unknown-linux-musl.tar.gz`.
- `SmartestEdu/k8s-manifests`: `.tool-versions` (`luchta 0.3.13`), `images/formative-buildbox/{build.sh,Dockerfile}`, Prow presubmit `build-formative-buildbox-image` writeback updates `.prow.yaml`, `configuration/prow/staging/config.yaml`, `configuration/agent-sandboxes/base/kustomization.yaml`. Precedent PR #4438.
- `SmartestEdu/app`: pins in `.tool-versions`, `.prow.yaml` `&buildbox-image`, root `Dockerfile` `FROM`; `#check-luchta-version` enforces `.tool-versions`. Precedent PR #38197.

### Deferred L3 design research (stop-before-release)
Deferred per U4 (option C). Key findings retained for a later stage:
- Engine observes only outer `sh` exit; wrappers spawn delegates with `process_group(0)` and don't forward `SIGTERM`; `WorkerHandle::shutdown` returns early for concurrent callers once `is_shutdown` is set; `crashed_error_for` waits 250 ms without killing; engine `TERMINATE_GRACE` (1 s) < proxy `SHUTDOWN_TIMEOUT` (5 s); `grant.rs` acquisition future owns the permit so cancelled enqueue/send can drop early; `done(0)` with dispatched grant doesn't trigger `abort_violating_worker`; app `runChild.ts` detaches some children.
- Recommended future design: per-`WorkerHandle` `Running -> Stopping -> Stopped(Confirmed|Unconfirmed)` barrier; split weight acquisition into queued / `HeldUnsent` / published / settled; terminal table enforcing `subtaskDone` on any exit code; watcher fences live v1 jobs without synthesizing `subtaskDone`; confirmed stop via managed launch + `SIGTERM` forwarding + cleanup-confirmed exit status (or delegated cgroup v2).
- v1 compatibility is preserved by documenting the completion contract now (`subtaskDone` for every grant before `done`, any exit code).
