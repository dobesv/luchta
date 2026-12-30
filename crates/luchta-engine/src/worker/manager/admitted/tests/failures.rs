//! Protocol failures (E5): criteria (iv) and (xi).

use super::harness::{is, settle_grants, take_grants, Conn, Rig};

/// After a failure, a task needing the whole budget can still run.
async fn full_budget_task_runs(rig: &Rig, conn: &mut Conn, max: u32) {
    let full = rig.start("full", max);
    assert_eq!(conn.expect_run().await.id, full.id);
    conn.done(&full.id, 0).await;
    full.succeeds().await;
}

/// (xi) E5(c) A key announced twice is a live protocol violation: the task
/// fails in bounded time even though the worker keeps waiting for grants, the
/// worker is terminated, a sibling job on it goes through crash retry, and all
/// weight comes back.
#[tokio::test]
async fn duplicate_subtask_key_fails_task_terminates_worker_and_releases_weight() {
    let rig = Rig::new(3);
    let parent = rig.start("parent", 1);
    let sibling = rig.start("sibling", 1);
    let mut conn = rig.accept().await;
    conn.expect_run().await;
    conn.expect_run().await;

    conn.spawn(&parent.id, &[("a", 1)]).await;
    assert_eq!(conn.expect_subtask().await.key, "a");
    conn.spawn(&parent.id, &[("a", 1)]).await;

    let detail = parent.fails_with_protocol_error().await;
    assert!(detail.contains("announced twice"), "{detail}");
    conn.expect_closed().await;

    let mut fresh = rig.accept().await;
    assert_eq!(
        fresh.expect_run().await.id,
        sibling.id,
        "sibling retried once"
    );
    fresh.done(&sibling.id, 0).await;
    sibling.succeeds().await;

    rig.assert_quiet().await;
    full_budget_task_runs(&rig, &mut fresh, 3).await;
    rig.finish_quiet().await;
}

/// A `spawnSubtasks` whose `version` field is `version_json` (or absent) is a
/// live protocol violation handled like a duplicate key: the task fails in
/// bounded time, the worker is terminated, and a sibling job on it is retried.
async fn bad_spawn_version_fails_task_and_retries_sibling(version_json: Option<&str>) -> String {
    let rig = Rig::new(3);
    let parent = rig.start("parent", 1);
    let sibling = rig.start("sibling", 1);
    let mut conn = rig.accept().await;
    conn.expect_run().await;
    conn.expect_run().await;

    let version = version_json.map_or(String::new(), |json| format!(r#""version":{json},"#));
    conn.send_raw_frame(&format!(
        r#"{{"type":"spawnSubtasks","id":"{}",{version}"subtasks":[{{"key":"a","weight":1}}]}}"#,
        parent.id
    ))
    .await;

    let detail = parent.fails_with_protocol_error().await;
    conn.expect_closed().await;
    let mut fresh = rig.accept().await;
    assert_eq!(
        fresh.expect_run().await.id,
        sibling.id,
        "sibling retried once"
    );
    fresh.done(&sibling.id, 0).await;
    sibling.succeeds().await;
    rig.assert_quiet().await;
    full_budget_task_runs(&rig, &mut fresh, 3).await;
    rig.finish_quiet().await;
    detail
}

#[tokio::test]
async fn spawn_without_version_is_a_protocol_error() {
    let detail = bad_spawn_version_fails_task_and_retries_sibling(None).await;
    assert!(detail.contains("no subtask protocol version"), "{detail}");
}

#[tokio::test]
async fn spawn_with_null_version_is_a_protocol_error() {
    let detail = bad_spawn_version_fails_task_and_retries_sibling(Some("null")).await;
    assert!(detail.contains("no subtask protocol version"), "{detail}");
}

#[tokio::test]
async fn spawn_with_version_zero_is_a_protocol_error() {
    let detail = bad_spawn_version_fails_task_and_retries_sibling(Some("0")).await;
    assert!(
        detail.contains("subtask protocol version 0; offered 1..=2"),
        "{detail}"
    );
}

#[tokio::test]
async fn spawn_with_unsupported_version_is_a_protocol_error() {
    let detail = bad_spawn_version_fails_task_and_retries_sibling(Some("3")).await;
    assert!(
        detail.contains("subtask protocol version 3; offered 1..=2"),
        "{detail}"
    );
}

/// A version 1 worker answers a version 2 offer at version 1.
#[tokio::test]
async fn spawn_at_version_one_is_accepted_under_a_later_offer() {
    let rig = Rig::new(1);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.send_raw_frame(&format!(
        r#"{{"type":"spawnSubtasks","id":"{}","version":1,"subtasks":[{{"key":"a","weight":1}}]}}"#,
        parent.id
    ))
    .await;
    settle_grants(&mut conn, &parent.id, 1).await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// (xi) E5(c) `spawnSubtasks` on a job that was not offered subtasks gets the
/// same bounded failure.
#[tokio::test]
async fn unoffered_spawn_fails_task_terminates_worker_and_releases_weight() {
    let rig = Rig::configured(2, |executor| executor.with_worker_subtasks(false));
    let parent = rig.start("parent", 2);
    let mut conn = rig.accept().await;
    assert_eq!(conn.expect_run().await.subtasks, None);
    conn.spawn(&parent.id, &[("a", 1), ("b", 1)]).await;

    let detail = parent.fails_with_protocol_error().await;
    assert!(detail.contains("not offered"), "{detail}");
    conn.expect_closed().await;
    assert_eq!(rig.trace.count(|event| event["kind"] == "subtask"), 0);

    rig.assert_quiet().await;
    let full = rig.start("full", 2);
    let mut fresh = rig.accept().await;
    assert_eq!(fresh.expect_run().await.id, full.id);
    fresh.done(&full.id, 0).await;
    full.succeeds().await;
    rig.finish_quiet().await;
}

/// (xi) E5(a) `done(0)` while a subtask is still queued (and another
/// dispatched) is a protocol error; nothing hangs or leaks and the worker
/// stays usable.
// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn done_zero_with_queued_subtask_is_protocol_error() {
    let rig = Rig::new(1);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    // qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
    conn.spawn(&parent.id, &[("a", 1), ("b", 1)]).await;
    assert_eq!(conn.expect_subtask().await.key, "a");
    rig.trace
        .wait_for("b waiting", is("acquire_requested", &parent.id, Some("b")))
        .await;
    conn.done(&parent.id, 0).await;

    let detail = parent.fails_with_protocol_error().await;
    assert!(detail.contains("2 subtask(s) were unsettled"), "{detail}");
    rig.assert_quiet().await;
    full_budget_task_runs(&rig, &mut conn, 1).await;
    rig.finish_quiet().await;
}

/// (xi) E5(a2) `done(0)` while a dispatched subtask is unsettled is a
/// protocol error without hang or leak.
#[tokio::test]
async fn done_zero_with_dispatched_subtask_is_protocol_error() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 2).await;
    conn.spawn(&parent.id, &[("a", 1)]).await;
    assert_eq!(conn.expect_subtask().await.key, "a");
    conn.done(&parent.id, 0).await;

    let detail = parent.fails_with_protocol_error().await;
    assert!(detail.contains("1 subtask(s) were unsettled"), "{detail}");
    rig.assert_quiet().await;
    full_budget_task_runs(&rig, &mut conn, 2).await;
    rig.finish_quiet().await;
}

/// (xi) E5(b) `done(1)` with grants outstanding and a key queued: the task
/// fails as an ordinary failure with no retry, the worker is not killed, and
/// a second job on the same worker completes afterwards.
// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn done_nonzero_with_outstanding_grants_fails_without_retry() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &[("a", 1), ("b", 1), ("c", 1)])
        .await;
    take_grants(&mut conn, 2).await;
    rig.trace
        .wait_for("c waiting", is("acquire_requested", &parent.id, Some("c")))
        .await;
    conn.done(&parent.id, 1).await;

    let parent_id = parent.id.clone();
    let outcome = parent
        .result()
        .await
        .expect("non-zero done is a task failure");
    assert_eq!(outcome.status.code(), Some(1));
    assert_eq!(
        rig.trace
            .count(is("acquire_cancelled", &parent_id, Some("c"))),
        1
    );
    rig.assert_quiet().await;

    // Same connection: the worker was not killed, and the next frame is the
    // second job's run, not a retry of the failed one.
    let second = rig.start("second", 1);
    assert_eq!(conn.expect_run().await.id, second.id);
    conn.done(&second.id, 0).await;
    second.succeeds().await;
    rig.finish_quiet().await;
}

/// E5(d) `subtaskDone` for an unknown key, or for a key that is queued but
/// not yet dispatched, is ignored and releases nothing.
// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn subtask_done_for_unknown_or_undispatched_key_is_ignored() {
    let rig = Rig::new(1);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    // qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
    conn.spawn(&parent.id, &[("a", 1), ("b", 1)]).await;
    assert_eq!(conn.expect_subtask().await.key, "a");
    rig.trace
        .wait_for("b waiting", is("acquire_requested", &parent.id, Some("b")))
        .await;
    conn.subtask_done(&parent.id, "nope").await;
    conn.subtask_done(&parent.id, "b").await;
    conn.subtask_done(&parent.id, "a").await;
    assert_eq!(conn.expect_subtask().await.key, "b");
    assert_eq!(
        rig.trace
            .count(|event| event["ev"] == "released" && event["kind"] == "subtask"),
        1
    );
    conn.subtask_done(&parent.id, "b").await;
    rig.trace
        .wait_for("b released", is("released", &parent.id, Some("b")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}
