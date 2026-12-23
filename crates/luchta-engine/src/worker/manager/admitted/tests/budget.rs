//! Budget sharing between graph tasks and subtasks: criteria (i), (ii), (iii),
//! (v), (vi) and (xiii).

use super::harness::{is, keys, settle_grants, take_grants, Rig};
use crate::WorkerMessage;

const SIX: [(&str, u32); 6] = [
    ("s0", 1),
    ("s1", 1),
    ("s2", 1),
    ("s3", 1),
    ("s4", 1),
    ("s5", 1),
];

/// (i) Budget 4: a weight-3 parent spawns six weight-1 subtasks while a
/// weight-2 build is queued. The build starts before the parent finishes, at
/// most two subtasks run beside it, and after it releases the parent reaches
/// four running subtasks.
#[tokio::test]
async fn queued_build_starts_when_parent_spawns_and_subtasks_fill_budget_after() {
    let rig = Rig::new(4);
    let parent = rig.start("parent", 3);
    let mut conn = rig.accept().await;
    let request = conn.expect_run().await;
    assert_eq!(
        request.subtasks,
        Some(1),
        "engine offers subtasks on every run"
    );

    let build = rig.start("build", 2);
    rig.queued(&build).await;
    conn.spawn(&parent.id, &SIX).await;

    // FIFO: the build was queued first, so it takes 2 of the freed weight and
    // two subtasks get the rest. The build's `run` and the two grants race on
    // the shared writer, so classify the next three frames.
    let mut first = Vec::new();
    let mut build_runs = 0;
    for _ in 0..3 {
        match conn.recv().await {
            Some(WorkerMessage::Run(run)) if run.id == build.id => build_runs += 1,
            Some(WorkerMessage::RunSubtask(grant)) => first.push((grant.key, grant.weight)),
            other => panic!("unexpected frame {other:?}"),
        }
    }
    assert_eq!(build_runs, 1, "build starts before the parent finishes");
    assert_eq!(keys(&first), keys(&[("s0".into(), 1), ("s1".into(), 1)]));
    rig.trace
        .wait_for(
            "s2 waiting",
            is("acquire_requested", &parent.id, Some("s2")),
        )
        .await;
    assert_eq!(rig.trace.subtask_weight(&parent.id), 2);
    assert_eq!(
        rig.trace
            .count(is("acquire_granted", &parent.id, Some("s2"))),
        0
    );

    conn.done(&build.id, 0).await;
    build.succeeds().await;
    let more = take_grants(&mut conn, 2).await;
    assert_eq!(keys(&more), keys(&[("s2".into(), 1), ("s3".into(), 1)]));
    assert_eq!(
        rig.trace.subtask_weight(&parent.id),
        4,
        "subtasks fill the budget"
    );

    for (key, _) in first.iter().chain(&more) {
        conn.subtask_done(&parent.id, key).await;
    }
    // qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
    settle_grants(&mut conn, &parent.id, 2).await;
    rig.trace
        .wait_for("s5 released", is("released", &parent.id, Some("s5")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// (ii) Four weight-1 parents fill budget 4 and a full-budget task is queued.
/// All parents spawn at once: the large task is granted before any subtask
/// acquisition queued after it, and everything completes.
#[tokio::test]
async fn full_budget_task_queued_behind_parents_is_granted_before_later_subtasks() {
    let rig = Rig::new(4);
    let parents: Vec<_> = (0..4).map(|n| rig.start(&format!("p{n}"), 1)).collect();
    let mut conn = rig.accept().await;
    for _ in &parents {
        conn.expect_run().await;
    }
    let big = rig.start("big", 4);
    rig.queued(&big).await;
    let big_requested = rig
        .trace
        .position(is("acquire_requested", &big.id, None))
        .unwrap();

    for parent in &parents {
        conn.spawn(&parent.id, &[("a", 1), ("b", 1)]).await;
    }
    assert_eq!(conn.expect_run().await.id, big.id);
    let big_granted = rig
        .trace
        .position(is("acquire_granted", &big.id, None))
        .unwrap();
    for event in &rig.trace.events()[big_requested..big_granted] {
        assert!(
            !(event["ev"] == "acquire_granted" && event["kind"] == "subtask"),
            "subtask granted ahead of the queued full-budget task: {event}"
        );
    }

    conn.done(&big.id, 0).await;
    big.succeeds().await;
    // Each parent has one acquisition pending at a time; serve grants until
    // every parent's two subtasks are done.
    for _ in 0..8 {
        let grant = conn.expect_subtask().await;
        conn.subtask_done(&grant.id, &grant.key).await;
    }
    for parent in parents {
        rig.trace
            .wait_for("parent drained", |event| {
                event["ev"] == "released"
                    && event["task"] == parent.id.as_str()
                    && event["key"] == "b"
            })
            .await;
        conn.done(&parent.id, 0).await;
        parent.succeeds().await;
    }
    rig.finish_quiet().await;
}

/// (iii) One pending acquisition per attempt, and the next acquisition starts
/// as soon as the previous one is granted rather than after `subtaskDone`.
// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn next_acquisition_starts_right_after_grant() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &[("s0", 1), ("s1", 1), ("s2", 1), ("s3", 1)])
        .await;

    let grants = take_grants(&mut conn, 2).await;
    assert_eq!(keys(&grants), keys(&[("s0".into(), 1), ("s1".into(), 1)]));
    // No subtaskDone has been sent, yet s2 is already queued on the semaphore.
    rig.trace
        .wait_for(
            "s2 requested",
            is("acquire_requested", &parent.id, Some("s2")),
        )
        .await;
    assert_eq!(
        rig.trace
            .count(is("acquire_requested", &parent.id, Some("s3"))),
        0
    );

    for (key, _) in &grants {
        conn.subtask_done(&parent.id, key).await;
    }
    // qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
    settle_grants(&mut conn, &parent.id, 2).await;
    rig.trace
        .wait_for("s3 released", is("released", &parent.id, Some("s3")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// (v) and (xiii) Oversized subtask weights are clamped to the budget and the
/// clamped weight is what `runSubtask` carries; weight-0 subtasks need no
/// acquisition and are dispatched even when the budget is full.
// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn subtask_weights_are_clamped_and_zero_weight_skips_acquisition() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &[("a", 4), ("b", 4), ("c", 4), ("d", 4)])
        .await;

    for key in ["a", "b", "c", "d"] {
        let grant = conn.expect_subtask().await;
        assert_eq!((grant.key.as_str(), grant.weight), (key, 2));
        assert_eq!(
            rig.available(),
            0,
            "one clamped subtask holds the whole budget"
        );
        conn.subtask_done(&parent.id, key).await;
    }

    // Budget fully held by another task: weight-0 subtasks still go out.
    let holder = rig.start("holder", 2);
    rig.trace
        .wait_for("d released", is("released", &parent.id, Some("d")))
        .await;
    assert_eq!(conn.expect_run().await.id, holder.id);
    conn.spawn(&parent.id, &[("z0", 0), ("z1", 0)]).await;
    for key in ["z0", "z1"] {
        let grant = conn.expect_subtask().await;
        assert_eq!((grant.key.as_str(), grant.weight), (key, 0));
        conn.subtask_done(&parent.id, key).await;
    }
    assert_eq!(
        rig.trace
            .count(is("acquire_requested", &parent.id, Some("z0"))),
        0
    );
    rig.trace
        .wait_for(
            "z1 dispatched",
            is("subtask_dispatched", &parent.id, Some("z1")),
        )
        .await;

    conn.done(&holder.id, 0).await;
    holder.succeeds().await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

async fn parent_held_until_done(offer: bool) {
    let rig = Rig::configured(2, |executor| executor.with_worker_subtasks(offer));
    let job = rig.start("job", 2);
    let job_id = job.id.clone();
    let mut conn = rig.accept().await;
    assert_eq!(conn.expect_run().await.subtasks.is_some(), offer);
    let next = rig.start("next", 1);
    rig.queued(&next).await;
    // Log traffic keeps flowing but the job never spawns: its weight stays.
    conn.send(crate::WorkerResponse::log(
        &job.id,
        crate::LogStream::Stdout,
        "working",
    ))
    .await;
    conn.done(&job.id, 0).await;
    job.succeeds().await;
    assert_eq!(conn.expect_run().await.id, next.id);
    let job_released = rig.trace.position(is("released", &job_id, None)).unwrap();
    let next_granted = rig
        .trace
        .position(is("acquire_granted", &next.id, None))
        .unwrap();
    assert!(
        job_released < next_granted,
        "parent weight held for the whole job"
    );
    conn.done(&next.id, 0).await;
    next.succeeds().await;
    rig.finish_quiet().await;
}

/// (vi) A job that is not offered subtasks holds its parent permit for the
/// whole job.
#[tokio::test]
async fn non_opt_in_job_holds_parent_weight_for_whole_job() {
    parent_held_until_done(false).await;
}

/// (vi) An offered job that never spawns holds its parent permit too.
#[tokio::test]
async fn offered_job_that_never_spawns_holds_parent_weight() {
    parent_held_until_done(true).await;
}

/// An empty `spawnSubtasks` announces nothing, so the parent keeps its own
/// weight until a non-empty batch arrives.
#[tokio::test]
async fn empty_spawn_keeps_parent_weight() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 2).await;
    conn.spawn(&parent.id, &[]).await;
    conn.spawn(&parent.id, &[("s", 1)]).await;

    let grant = conn.expect_subtask().await;
    assert_eq!((grant.key.as_str(), grant.weight), ("s", 1));
    let parent_released = |event: &serde_json::Value| {
        is("released", &parent.id, None)(event) && event["kind"] == "task"
    };
    let released = rig.trace.position(parent_released).unwrap();
    let announced = rig
        .trace
        .position(is("subtasks_announced", &parent.id, None))
        .unwrap();
    assert_eq!(
        rig.trace.count(is("subtasks_announced", &parent.id, None)),
        1,
        "the empty batch announces nothing"
    );
    assert!(
        announced < released,
        "parent weight held until the non-empty batch"
    );

    conn.subtask_done(&parent.id, "s").await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}
