//! Held runs (protocol version 2): `runHeld`, `runReady` and `resumeRun`.

use std::sync::atomic::Ordering;

use super::harness::{is, settle_grants, wait_for_diagnostics, Conn, Rig, Running};
use super::pressure::gated_rig;

/// How far a held run got before the test ends it.
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// `runHeld` sent, `runReady` not yet.
    Held,
    /// `runReady` sent, and the parent weight queued behind the sibling.
    Waiting,
}

const STAGES: [Stage; 2] = [Stage::Held, Stage::Waiting];

/// A held weight-2 run on a budget of 2, whose weight a sibling on the same
/// worker has taken.
struct HeldRun {
    rig: Rig,
    run: Running,
    sibling: Running,
    conn: Conn,
}

impl HeldRun {
    async fn at(stage: Stage) -> Self {
        let rig = Rig::new(2);
        let (run, mut conn) = rig.start_on_new_worker("held", 2).await;
        conn.held(&run.id).await;
        let sibling = rig.start("sibling", 2);
        assert_eq!(conn.expect_run().await.id, sibling.id);
        if matches!(stage, Stage::Waiting) {
            conn.ready(&run.id).await;
            requeued(&rig, &run.id, 2).await;
        }
        Self {
            rig,
            run,
            sibling,
            conn,
        }
    }

    /// The run broke the protocol: it fails, the worker goes away, and the
    /// sibling is retried on a fresh one with the whole budget intact.
    async fn violates_and_retries_sibling(mut self) -> String {
        let detail = self.run.fails_with_protocol_error().await;
        self.conn.expect_closed().await;
        let mut fresh = self.rig.accept().await;
        assert_eq!(fresh.expect_run().await.id, self.sibling.id);
        fresh.done(&self.sibling.id, 0).await;
        self.sibling.succeeds().await;
        self.rig.finish_quiet().await;
        detail
    }
}

/// The held run ended but its worker is still usable: the sibling finishes on
/// the same connection and all weight comes back.
async fn finish_beside(rig: Rig, sibling: Running, mut conn: Conn) {
    conn.done(&sibling.id, 0).await;
    sibling.succeeds().await;
    rig.assert_quiet().await;
    let next = rig.start("next", 2);
    assert_eq!(conn.expect_run().await.id, next.id);
    conn.done(&next.id, 0).await;
    next.succeeds().await;
    rig.finish_quiet().await;
}

/// Wait until `task` has asked for its own weight `count` times in all.
async fn requeued(rig: &Rig, task: &str, count: usize) {
    let requested = is("acquire_requested", task, None);
    rig.trace
        .wait_until("parent weight requested again", |events| {
            events.iter().filter(|event| requested(event)).count() == count
        })
        .await;
}

/// A held run's weight goes to other tasks. After `runReady` it queues in
/// FIFO order: behind tasks that were already waiting, ahead of later ones.
#[tokio::test]
async fn held_run_lends_its_weight_and_requeues_in_fifo_order() {
    let rig = Rig::new(2);
    let (run, mut conn) = rig.start_on_new_worker("held", 2).await;
    conn.held(&run.id).await;
    let first = rig.start("first", 2);
    assert_eq!(conn.expect_run().await.id, first.id);
    let earlier = rig.start("earlier", 1);
    rig.queued(&earlier).await;
    assert_eq!(rig.trace.count(is("acquire_requested", &run.id, None)), 1);

    conn.ready(&run.id).await;
    requeued(&rig, &run.id, 2).await;
    let later = rig.start("later", 1);
    rig.queued(&later).await;

    conn.done(&first.id, 0).await;
    first.succeeds().await;
    assert_eq!(conn.expect_run().await.id, earlier.id);
    // One unit is free and `later` would fit, but the held run is next.
    assert_eq!(rig.trace.count(is("acquire_granted", &later.id, None)), 0);
    conn.done(&earlier.id, 0).await;
    earlier.succeeds().await;
    conn.expect_resume(&run.id).await;
    assert_eq!(rig.available(), 0, "the resumed run holds its weight");
    conn.done(&run.id, 0).await;
    assert_eq!(conn.expect_run().await.id, later.id);
    assert_eq!(run.starts.load(Ordering::SeqCst), 1, "on_start fires once");
    run.succeeds().await;
    conn.done(&later.id, 0).await;
    later.succeeds().await;
    rig.finish_quiet().await;
}

/// The stall this exists for: a parent whose subtasks can't be granted because
/// a run waiting for that same parent holds the budget.
#[tokio::test]
async fn parent_gets_its_grants_while_the_run_behind_it_is_held() {
    let rig = Rig::new(1);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    let behind = rig.start("behind", 1);
    rig.queued(&behind).await;
    conn.spawn(&parent.id, &[("a", 1), ("b", 1)]).await;
    assert_eq!(conn.expect_run().await.id, behind.id);

    conn.held(&behind.id).await;
    for _ in 0..2 {
        settle_grants(&mut conn, &parent.id, 1).await;
    }
    rig.trace
        .wait_for("b released", is("released", &parent.id, Some("b")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;

    conn.ready(&behind.id).await;
    conn.expect_resume(&behind.id).await;
    conn.done(&behind.id, 0).await;
    behind.succeeds().await;
    rig.finish_quiet().await;
}

#[tokio::test]
async fn resumed_run_can_be_held_again_and_then_spawn_subtasks() {
    let rig = Rig::new(2);
    let (run, mut conn) = rig.start_on_new_worker("held", 2).await;
    for _ in 0..2 {
        conn.held(&run.id).await;
        // Announces nothing, so it's as harmless here as anywhere else.
        conn.spawn(&run.id, &[]).await;
        conn.ready(&run.id).await;
        conn.expect_resume(&run.id).await;
        assert_eq!(rig.available(), 0);
    }
    conn.spawn(&run.id, &[("a", 1)]).await;
    settle_grants(&mut conn, &run.id, 1).await;
    conn.done(&run.id, 0).await;
    let id = run.id.clone();
    run.succeeds().await;
    assert_eq!(rig.trace.count(is("run_held", &id, None)), 2);
    assert!(
        rig.trace.position(is("run_held", &id, None))
            < rig.trace.position(is("released", &id, None)),
        "the hold must be traced before the weight it frees"
    );
    assert_eq!(rig.trace.count(is("run_resumed", &id, None)), 2);
    rig.finish_quiet().await;
}

/// The pressure gate delays extra subtasks, not a run the engine already
/// started: the run resumes while another job's subtask waits at the gate.
/// (The gate also lets a job with no running subtasks through, so this checks
/// the outcome, not that the resume skips the gate.)
#[tokio::test]
async fn memory_pressure_does_not_delay_the_resume() {
    let (rig, pressure) = gated_rig(4);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &[("s0", 1), ("s1", 1)]).await;
    assert_eq!(conn.expect_subtask().await.key, "s0");
    rig.trace
        .wait_for("s1 at gate", is("gate_wait_start", &parent.id, None))
        .await;

    let run = rig.start("held", 2);
    assert_eq!(conn.expect_run().await.id, run.id);
    conn.held(&run.id).await;
    conn.ready(&run.id).await;
    conn.expect_resume(&run.id).await;
    let ended = |event: &serde_json::Value| event["ev"] == "gate_wait_end";
    assert_eq!(rig.trace.count(ended), 0, "s1 must still be at the gate");
    let run_id = run.id.clone();
    conn.done(&run.id, 0).await;
    run.succeeds().await;
    assert_eq!(rig.trace.count(is("gate_wait_start", &run_id, None)), 0);

    pressure.send_replace(false);
    assert_eq!(conn.expect_subtask().await.key, "s1");
    conn.subtask_done(&parent.id, "s0").await;
    conn.subtask_done(&parent.id, "s1").await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// Frames for the run keep being handled while its weight is queued.
#[tokio::test]
async fn frames_keep_draining_while_the_resume_waits() {
    let rig = Rig::new(1);
    let (run, diagnostics) = rig.start_capturing_diagnostics("held", 1);
    let mut conn = rig.accept().await;
    conn.expect_run().await;
    conn.held(&run.id).await;
    let holder = rig.start("holder", 1);
    assert_eq!(conn.expect_run().await.id, holder.id);
    conn.ready(&run.id).await;
    requeued(&rig, &run.id, 2).await;

    conn.subtask_done(&run.id, "stray").await;
    let seen = wait_for_diagnostics(&diagnostics, 1).await;
    assert!(seen[0].contains("'stray'"), "{seen:?}");

    conn.done(&holder.id, 0).await;
    holder.succeeds().await;
    conn.expect_resume(&run.id).await;
    conn.done(&run.id, 0).await;
    run.succeeds().await;
    rig.finish_quiet().await;
}

#[tokio::test]
async fn holding_a_held_run_again_is_a_protocol_error() {
    for stage in STAGES {
        let mut held = HeldRun::at(stage).await;
        held.conn.held(&held.run.id).await;
        let detail = held.violates_and_retries_sibling().await;
        assert!(detail.contains("already held"), "{stage:?}: {detail}");
    }
}

#[tokio::test]
async fn spawning_subtasks_while_held_is_a_protocol_error() {
    for stage in STAGES {
        let mut held = HeldRun::at(stage).await;
        held.conn.spawn(&held.run.id, &[("a", 1)]).await;
        let detail = held.violates_and_retries_sibling().await;
        assert!(
            detail.contains("while the run is held"),
            "{stage:?}: {detail}"
        );
    }
}

#[tokio::test]
async fn second_run_ready_is_a_protocol_error() {
    let mut held = HeldRun::at(Stage::Waiting).await;
    held.conn.ready(&held.run.id).await;
    let detail = held.violates_and_retries_sibling().await;
    assert!(detail.contains("runReady received twice"), "{detail}");
}

/// A lone run sends one frame it may not send; returns the error detail.
async fn lone_run_violates(rig: Rig, frame: &str, spawn_first: bool) -> String {
    let (run, mut conn) = rig.start_on_new_worker("held", 2).await;
    if spawn_first {
        conn.spawn(&run.id, &[("a", 1)]).await;
        settle_grants(&mut conn, &run.id, 1).await;
    }
    conn.send_raw_frame(&format!(r#"{{"type":"{frame}","id":"{}"}}"#, run.id))
        .await;
    let detail = run.fails_with_protocol_error().await;
    conn.expect_closed().await;
    rig.finish_quiet().await;
    detail
}

#[tokio::test]
async fn run_ready_without_a_hold_is_a_protocol_error() {
    let detail = lone_run_violates(Rig::new(2), "runReady", false).await;
    assert!(detail.contains("isn't held"), "{detail}");
}

/// Even once every subtask has settled: the run has no weight left to give.
#[tokio::test]
async fn holding_after_announcing_subtasks_is_a_protocol_error() {
    let detail = lone_run_violates(Rig::new(2), "runHeld", true).await;
    assert!(detail.contains("after the run announced"), "{detail}");
}

#[tokio::test]
async fn hold_frames_without_an_offer_are_protocol_errors() {
    for frame in ["runHeld", "runReady"] {
        let rig = Rig::configured(2, |executor| executor.with_worker_subtasks(false));
        let detail = lone_run_violates(rig, frame, false).await;
        assert!(detail.contains("not offered"), "{frame}: {detail}");
    }
}

#[tokio::test]
async fn done_zero_while_held_is_a_protocol_error() {
    for stage in STAGES {
        let mut held = HeldRun::at(stage).await;
        held.conn.done(&held.run.id, 0).await;
        let HeldRun {
            rig,
            run,
            sibling,
            conn,
        } = held;
        let detail = run.fails_with_protocol_error().await;
        assert!(
            detail.contains("while the run was held"),
            "{stage:?}: {detail}"
        );
        finish_beside(rig, sibling, conn).await;
    }
}

/// Failing is legal in every state. It cancels the queued acquisition and
/// isn't retried.
#[tokio::test]
async fn done_nonzero_while_held_fails_the_task_and_cancels_the_resume() {
    for (stage, cancelled) in [(Stage::Held, 0), (Stage::Waiting, 1)] {
        let mut held = HeldRun::at(stage).await;
        held.conn.done(&held.run.id, 1).await;
        let id = held.run.id.clone();
        let HeldRun {
            rig,
            run,
            sibling,
            conn,
        } = held;
        let outcome = run.result().await.expect("an ordinary task failure");
        assert_eq!(outcome.status.code(), Some(1), "{stage:?}");
        assert_eq!(
            rig.trace.count(is("acquire_cancelled", &id, None)),
            cancelled,
            "{stage:?}"
        );
        finish_beside(rig, sibling, conn).await;
    }
}

/// A crash is retried with the run's own weight, once the sibling that
/// borrowed it is done, and the retry may be held again.
#[tokio::test]
async fn crash_while_held_retries_with_parent_weight() {
    for stage in STAGES {
        let held = HeldRun::at(stage).await;
        drop(held.conn);
        retries_with_parent_weight(held.rig, held.run, held.sibling).await;
    }
}

/// The same when the engine kills the worker for not answering a resolve.
#[tokio::test]
async fn kill_of_silent_worker_while_held_retries_with_parent_weight() {
    for stage in STAGES {
        let held = HeldRun::at(stage).await;
        let manager = &held.rig.manager;
        let handle = manager.get_or_spawn("fake").await.expect("live worker");
        manager.kill_unresponsive("fake", &handle).await;
        retries_with_parent_weight(held.rig, held.run, held.sibling).await;
    }
}

/// Both runs are retried on a fresh worker: the sibling first, then the held
/// run, which holds its weight and can be held again.
async fn retries_with_parent_weight(rig: Rig, run: Running, sibling: Running) {
    let mut fresh = rig.accept().await;
    assert_eq!(fresh.expect_run().await.id, sibling.id);
    fresh.done(&sibling.id, 0).await;
    sibling.succeeds().await;

    assert_eq!(fresh.expect_run().await.id, run.id);
    assert_eq!(rig.available(), 0, "the retry holds the run's weight");
    assert_eq!(run.starts.load(Ordering::SeqCst), 1, "on_start fires once");
    fresh.held(&run.id).await;
    fresh.ready(&run.id).await;
    fresh.expect_resume(&run.id).await;
    fresh.done(&run.id, 0).await;
    run.succeeds().await;
    rig.finish_quiet().await;
}

/// Fast-stop drops the executor future of a held run.
#[tokio::test]
async fn abort_while_held_releases_everything() {
    for stage in STAGES {
        let HeldRun {
            rig,
            run,
            sibling,
            conn,
        } = HeldRun::at(stage).await;
        run.abort();
        run.aborted().await;
        finish_beside(rig, sibling, conn).await;
    }
}

#[tokio::test]
async fn shutdown_while_held_fails_the_run_without_a_retry() {
    for stage in STAGES {
        let HeldRun {
            rig, run, sibling, ..
        } = HeldRun::at(stage).await;
        rig.manager.shutdown_immediate().await;
        assert!(run.result().await.is_err(), "{stage:?}");
        assert!(sibling.result().await.is_err(), "{stage:?}");
        assert_eq!(rig.trace.count(|event| event["attempt"] == 2), 0);
        rig.finish_quiet().await;
    }
}
