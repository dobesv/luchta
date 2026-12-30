//! Memory-pressure admission gate (E4): criteria (viii) and (xii).

use tokio::sync::watch;

use super::harness::{is, Rig};
use crate::admission::AdmissionGate;

/// A rig under memory pressure until `false` is sent.
pub(super) fn gated_rig(max: u32) -> (Rig, watch::Sender<bool>) {
    let (held_tx, held_rx) = watch::channel(true);
    let rig = Rig::configured(max, |executor| {
        executor.with_admission_gate(AdmissionGate::from_watch(held_rx))
    });
    (rig, held_tx)
}

const THREE: [(&str, u32); 3] = [("s0", 1), ("s1", 1), ("s2", 1)];

/// (viii) Pressure blocks new subtask acquisitions while a subtask runs, but
/// never blocks releases or `done`; clearing it lets acquisitions resume.
#[tokio::test]
async fn pressure_blocks_new_acquisitions_but_not_releases_or_done() {
    let (rig, held) = gated_rig(4);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &THREE).await;

    // Nothing running yet, so the first subtask is let through.
    assert_eq!(conn.expect_subtask().await.key, "s0");
    rig.trace
        .wait_for("s1 at gate", is("gate_wait_start", &parent.id, None))
        .await;
    assert_eq!(
        rig.trace
            .count(is("acquire_requested", &parent.id, Some("s1"))),
        0
    );

    held.send_replace(false);
    assert_eq!(conn.expect_subtask().await.key, "s1");
    assert_eq!(conn.expect_subtask().await.key, "s2");
    let end = rig.trace.events()[rig
        .trace
        .position(is("gate_wait_end", &parent.id, None))
        .unwrap()]
    .clone();
    assert_eq!(end["reason"], "clear");

    // Pressure returns: releases and the final done still go through.
    held.send_replace(true);
    for key in ["s0", "s1", "s2"] {
        conn.subtask_done(&parent.id, key).await;
    }
    rig.trace
        .wait_for("s2 released", is("released", &parent.id, Some("s2")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    // The one wait closed once, as `clear`; nothing added a `cancelled`.
    assert_eq!(rig.trace.count(|event| event["ev"] == "gate_wait_end"), 1);
    rig.finish_quiet().await;
}

/// (xii) Under sustained pressure an attempt still advances one subtask at a
/// time: the attempt entering the gate with one running subtask gets its next
/// grant as soon as that subtask settles, and reaches `done`.
#[tokio::test]
async fn sustained_pressure_advances_one_subtask_at_a_time() {
    let (rig, _held) = gated_rig(4);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &THREE).await;

    for (index, key) in ["s0", "s1", "s2"].into_iter().enumerate() {
        let grant = conn.expect_subtask().await;
        assert_eq!(grant.key, key);
        assert_eq!(
            rig.trace.subtask_weight(&parent.id),
            1,
            "one subtask at a time"
        );
        if index < 2 {
            rig.trace
                .wait_until("next subtask at gate", |events| {
                    events
                        .iter()
                        .filter(|event| event["ev"] == "gate_wait_start")
                        .count()
                        == index + 1
                })
                .await;
        }
        conn.subtask_done(&parent.id, key).await;
    }
    rig.trace
        .wait_for("s2 released", is("released", &parent.id, Some("s2")))
        .await;
    assert_eq!(
        rig.trace
            .count(|event| event["ev"] == "gate_wait_end" && event["reason"] == "idle"),
        2
    );
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    // Both waits closed once, as `idle`; nothing added a `cancelled`.
    assert_eq!(rig.trace.count(|event| event["ev"] == "gate_wait_end"), 2);
    rig.finish_quiet().await;
}

/// (xii) Shutdown while an acquisition is held at the gate releases all
/// weight.
#[tokio::test]
async fn shutdown_while_paused_releases_all_weight() {
    let (rig, _held) = gated_rig(4);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 2).await;
    conn.spawn(&parent.id, &THREE).await;
    assert_eq!(conn.expect_subtask().await.key, "s0");
    rig.trace
        .wait_for("s1 at gate", is("gate_wait_start", &parent.id, None))
        .await;

    rig.manager.shutdown_immediate().await;
    assert!(parent.result().await.is_err());
    rig.finish_quiet().await;
}

/// A parent that finishes while one of its acquisitions waits at the gate
/// cancels that wait, and the trace closes it with reason `cancelled` instead
/// of leaving a `gate_wait_start` without an end.
#[tokio::test]
async fn parent_done_during_gate_wait_closes_the_wait_as_cancelled() {
    let (rig, _held) = gated_rig(4);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 1).await;
    conn.spawn(&parent.id, &THREE).await;
    assert_eq!(conn.expect_subtask().await.key, "s0");
    rig.trace
        .wait_for("s1 at gate", is("gate_wait_start", &parent.id, None))
        .await;

    conn.done(&parent.id, 1).await;
    let parent_id = parent.id.clone();
    let outcome = parent.result().await.expect("done(1) is a task failure");
    assert_eq!(outcome.status.code(), Some(1));
    rig.trace
        .wait_for("gate wait closed", is("gate_wait_end", &parent_id, None))
        .await;
    let ends: Vec<_> = rig
        .trace
        .events()
        .into_iter()
        .filter(|event| is("gate_wait_end", &parent_id, None)(event))
        .map(|event| event["reason"].clone())
        .collect();
    assert_eq!(ends, ["cancelled"]);
    rig.finish_quiet().await;
}
