//! A worker that is slow to stop after a protocol violation, seen from the
//! other jobs on it.

use std::{sync::Arc, time::Duration};

use super::harness::{is, within, Conn, Rig, Running};
use crate::worker::{handle::WorkerHandle, manager::resolve::tests::is_running};

/// Two jobs on a worker whose teardown has begun, because the first one broke
/// the protocol, and which is still running.
async fn violated() -> (Rig, Running, Running, Conn) {
    let rig = Rig::stubborn(4);
    let (offender, mut conn) = rig.start_on_new_worker("offender", 1).await;
    let sibling = rig.start("sibling", 1);
    conn.expect_run().await;
    violate(&rig, &offender, &mut conn).await;
    (rig, offender, sibling, conn)
}

/// Breaks the protocol and waits until the worker's teardown has begun.
async fn violate(rig: &Rig, offender: &Running, conn: &mut Conn) {
    let handle = rig.manager.get_or_spawn("fake").await.expect("live worker");
    conn.spawn(&offender.id, &[("a", 1), ("a", 1)]).await;
    within("the teardown to start", writer_closed(&handle)).await;
}

async fn writer_closed(handle: &Arc<WorkerHandle>) {
    while handle.writer_tx.lock().await.is_some() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The sibling's retry gets a new worker, and by then the old one is gone.
async fn assert_sibling_retries_alone(rig: &Rig, sibling: Running, old: &Conn) {
    let mut conn = rig.accept().await;
    assert!(!is_running(&old.pid), "retried next to the old worker");
    conn.expect_run().await;
    conn.done(&sibling.id, 0).await;
    sibling.succeeds().await;
}

#[tokio::test]
async fn aborting_the_job_that_stops_a_worker_does_not_strand_its_sibling() {
    let (rig, offender, sibling, conn) = violated().await;
    offender.abort();
    offender.aborted().await;

    assert_sibling_retries_alone(&rig, sibling, &conn).await;
    rig.finish_quiet().await;
}

/// The subtask can't be granted because the worker's stdin is closed. That
/// counts as a crash at once, long before the worker is gone.
#[tokio::test]
async fn retry_after_a_failed_grant_waits_for_the_old_worker_to_stop() {
    let (rig, offender, sibling, mut conn) = violated().await;
    conn.spawn(&sibling.id, &[("b", 1)]).await;
    let granted = is("acquire_granted", &sibling.id, Some("b"));
    rig.trace
        .wait_for("the grant that can't be sent", granted)
        .await;

    assert_sibling_retries_alone(&rig, sibling, &conn).await;
    offender.fails_with_protocol_error().await;
    rig.finish_quiet().await;
}

/// The job stops reading its frames when its grant fails. They must not block
/// the worker's reader, which still has another job's result to read.
#[tokio::test]
async fn frames_of_a_job_whose_grant_failed_do_not_hold_up_another_jobs_result() {
    let rig = Rig::stubborn(4);
    let (offender, mut conn) = rig.start_on_new_worker("offender", 1).await;
    let [flooder, other] = ["flooder", "other"].map(|name| rig.start(name, 1));
    conn.expect_run().await;
    conn.expect_run().await;
    violate(&rig, &offender, &mut conn).await;

    conn.spawn(&flooder.id, &[("b", 1)]).await;
    let log = format!(
        r#"{{"type":"log","id":"{}","stream":"stdout","line":"x"}}"#,
        flooder.id
    );
    // More than the job's channel holds.
    conn.send_raw_frame(&vec![log; 200].join("\n")).await;
    conn.done(&other.id, 0).await;

    // A lost result would need a second worker, which nobody has accepted yet.
    other.succeeds().await;
    assert_sibling_retries_alone(&rig, flooder, &conn).await;
    offender.fails_with_protocol_error().await;
    rig.finish_quiet().await;
}
