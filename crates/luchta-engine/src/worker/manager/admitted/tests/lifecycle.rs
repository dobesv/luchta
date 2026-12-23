//! Teardown and retry paths: criteria (iv), (vii) and (x).

use std::sync::atomic::Ordering;

use super::harness::{is, keys, take_grants, wait_for_diagnostics, Rig};
use crate::{LogStream, WorkerResponse};

const FOUR: [(&str, u32); 4] = [("a", 1), ("b", 1), ("c", 1), ("d", 1)];

/// (iv), (vii) A crash with granted and queued subtask weight is retried once
/// on a fresh worker: the attempt's grants are released, the parent weight is
/// re-acquired, `on_start` is not re-fired, and the retry may announce the
/// same keys again.
#[tokio::test]
async fn crash_with_held_and_queued_subtasks_retries_with_parent_weight() {
    let rig = Rig::new(3);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 2).await;
    conn.spawn(&parent.id, &FOUR).await;
    take_grants(&mut conn, 3).await;
    rig.trace
        .wait_for("d waiting", is("acquire_requested", &parent.id, Some("d")))
        .await;

    drop(conn);
    let mut fresh = rig.accept().await;
    assert_eq!(fresh.expect_run().await.id, parent.id);
    let regrant = rig
        .trace
        .position(|event| {
            event["ev"] == "acquire_granted"
                && event["task"] == parent.id.as_str()
                && event["attempt"] == 2
        })
        .expect("parent weight re-acquired for the retry");
    assert_eq!(rig.trace.events()[regrant]["weight"], 2);
    assert_eq!(
        rig.trace.subtask_weight(&parent.id),
        0,
        "attempt 1 grants released"
    );
    assert_eq!(
        parent.starts.load(Ordering::SeqCst),
        1,
        "on_start fires once"
    );

    fresh.spawn(&parent.id, &FOUR).await;
    let grants = take_grants(&mut fresh, 3).await;
    for (key, _) in &grants {
        fresh.subtask_done(&parent.id, key).await;
    }
    let last = fresh.expect_subtask().await;
    assert!(!keys(&grants).contains(&last.key));
    fresh.subtask_done(&parent.id, &last.key).await;
    rig.trace
        .wait_for("last released", is("released", &parent.id, Some(&last.key)))
        .await;
    fresh.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// (iv) Fast-stop drops the executor future mid-job; every grant and the
/// pending acquisition go with it.
#[tokio::test]
async fn fast_stop_drops_attempt_and_releases_weight() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &FOUR).await;
    take_grants(&mut conn, 2).await;
    rig.trace
        .wait_for("c waiting", is("acquire_requested", &parent.id, Some("c")))
        .await;

    parent.abort();
    parent.aborted().await;
    rig.manager.shutdown_immediate().await;
    rig.finish_quiet().await;
}

/// (iv) `shutdown_immediate` while a job holds grants fails the job without a
/// retry and releases its weight.
#[tokio::test]
async fn shutdown_immediate_releases_granted_subtask_weight() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &FOUR).await;
    take_grants(&mut conn, 2).await;

    rig.manager.shutdown_immediate().await;
    assert!(parent.result().await.is_err());
    rig.finish_quiet().await;
}

/// (iv) Shutdown while a subtask acquisition is blocked indefinitely behind a
/// task that holds the whole budget.
#[tokio::test]
async fn shutdown_while_acquisition_blocked_behind_held_task_releases_everything() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    let holder = rig.start("holder", 2);
    rig.queued(&holder).await;
    conn.spawn(&parent.id, &[("big", 2)]).await;
    assert_eq!(conn.expect_run().await.id, holder.id);
    rig.trace
        .wait_for(
            "big waiting",
            is("acquire_requested", &parent.id, Some("big")),
        )
        .await;

    rig.manager.shutdown_immediate().await;
    assert!(parent.result().await.is_err());
    assert!(holder.result().await.is_err());
    rig.finish_quiet().await;
}

/// (x) While one job's subtask acquisition waits, its response loop keeps
/// draining frames, so the shared worker stdout reader never stalls and a
/// sibling job's `done` still arrives.
#[tokio::test]
async fn frames_keep_draining_while_subtask_acquisition_waits() {
    let rig = Rig::new(2);
    let holder = rig.start("holder", 1);
    let parent = rig.start("parent", 1);
    let mut conn = rig.accept().await;
    conn.expect_run().await;
    conn.expect_run().await;
    conn.spawn(&parent.id, &[("wide", 2)]).await;
    rig.trace
        .wait_for(
            "wide waiting",
            is("acquire_requested", &parent.id, Some("wide")),
        )
        .await;

    // Well past the 64-frame job channel: a loop that stopped draining while
    // waiting would block the shared reader before the holder's done.
    for n in 0..200 {
        let line = format!("progress {n}");
        conn.send(WorkerResponse::log(&parent.id, LogStream::Stdout, line))
            .await;
    }
    conn.done(&holder.id, 0).await;
    holder.succeeds().await;

    let grant = conn.expect_subtask().await;
    assert_eq!((grant.key.as_str(), grant.weight), ("wide", 2));
    let dispatched = rig
        .trace
        .wait_for(
            "wide dispatched",
            is("subtask_dispatched", &parent.id, Some("wide")),
        )
        .await;
    assert_eq!(
        rig.trace.events()[dispatched]["grant"],
        grant.grant,
        "trace records the wire grant"
    );
    conn.subtask_done(&parent.id, "wide").await;
    rig.trace
        .wait_for("wide released", is("released", &parent.id, Some("wide")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.finish_quiet().await;
}

/// A `subtaskDone` that doesn't match a live grant of the current run releases
/// nothing and only warns: a late one carrying the previous run's grant for
/// the same job id and key on the same worker, and one whose key doesn't
/// match its (valid) grant.
#[tokio::test]
async fn stale_or_mismatched_subtask_done_releases_nothing() {
    let rig = Rig::new(3);
    let first = rig.start("job", 1);
    let mut conn = rig.accept().await;
    conn.expect_run().await;
    conn.spawn(&first.id, &[("a", 1)]).await;
    let old = conn.expect_subtask().await;
    // The worker gives up on the job without settling `a`; the engine
    // releases the grant at job end.
    conn.done(&first.id, 1).await;
    let outcome = first.result().await.expect("first run finishes");
    assert!(!outcome.status.success());
    rig.assert_quiet().await;

    let (second, diagnostics) = rig.start_capturing_diagnostics("job", 1);
    assert_eq!(conn.expect_run().await.id, second.id, "same worker reused");
    conn.spawn(&second.id, &[("a", 1)]).await;
    let current = conn.expect_subtask().await;
    assert_eq!(
        (current.id.as_str(), current.key.as_str()),
        (old.id.as_str(), "a")
    );
    assert_ne!(current.grant, old.grant);
    // `runSubtask` is written only after the weight is acquired.
    let available = rig.available();
    let held = rig.trace.subtask_weight(&second.id);
    assert_eq!(held, 1);

    conn.subtask_done_with_grant(&second.id, "a", old.grant)
        .await;
    conn.subtask_done_with_grant(&second.id, "b", current.grant)
        .await;
    let warnings = wait_for_diagnostics(&diagnostics, 2).await;
    assert!(
        warnings[0].starts_with("warning:")
            && warnings[0].contains(&format!("grant {}", old.grant)),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("was issued for subtask 'a'"),
        "{warnings:?}"
    );
    assert_eq!(
        rig.available(),
        available,
        "stale or mismatched done released weight"
    );
    assert_eq!(rig.trace.subtask_weight(&second.id), held);

    conn.subtask_done(&second.id, "a").await;
    rig.trace
        .wait_for("a released", is("released", &second.id, Some("a")))
        .await;
    conn.done(&second.id, 0).await;
    second.succeeds().await;
    rig.finish_quiet().await;
}
