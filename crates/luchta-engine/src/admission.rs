//! Weight admission shared by graph tasks and worker subtasks.
//!
//! Every graph task and every granted worker subtask holds a
//! [`TracedPermit`]: an owned slice of the executor's weight semaphore plus a
//! trace ticket. Dropping it returns the weight and logs the release, so
//! teardown on any path (success, failure, cancellation, crash) releases
//! weight without explicit bookkeeping.
//!
//! Worker jobs only run on Unix (see `worker::manager`), so on other targets
//! the executor still builds a [`RunAdmission`] but nothing reads the subtask
//! side of it.
#![cfg_attr(not(unix), allow(dead_code))]

use std::sync::Arc;

use tokio::sync::{watch, AcquireError, OwnedSemaphorePermit, Semaphore};

use crate::sched_trace::{AcqInfo, SchedTrace, TraceTicket};

/// Memory-pressure admission gate for new subtask acquisitions.
///
/// The CLI feeds it a `watch` channel that is `true` while the run should hold
/// new work back. The default gate is always open. The gate only delays new
/// subtask acquisitions: releases, `subtaskDone` handling and teardown never
/// wait on it.
#[derive(Debug, Clone, Default)]
pub struct AdmissionGate {
    held: Option<watch::Receiver<bool>>,
}

/// Why a gate wait ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GatePass {
    /// The gate was open when checked.
    Open,
    /// Pressure cleared while waiting.
    Cleared,
    /// The attempt had no running subtasks, so it may advance one subtask
    /// at a time regardless of pressure.
    Idle,
}

impl AdmissionGate {
    /// A gate that never holds.
    pub fn open() -> Self {
        Self::default()
    }

    /// A gate driven by `held` (`true` = hold new subtask acquisitions).
    pub fn from_watch(held: watch::Receiver<bool>) -> Self {
        Self { held: Some(held) }
    }

    fn is_held(&self) -> bool {
        self.held.as_ref().is_some_and(|rx| *rx.borrow())
    }

    /// Whether a new acquisition would have to wait right now, given the
    /// attempt's running subtask count.
    pub(crate) fn would_hold(&self, running: usize) -> bool {
        running > 0 && self.is_held()
    }

    /// Wait until a new subtask acquisition may proceed: the gate is clear,
    /// or the attempt has no running subtasks (`running` reaches 0). A closed
    /// pressure channel counts as clear.
    pub(crate) async fn pass(&self, running: &mut watch::Receiver<usize>) -> GatePass {
        let Some(held) = self.held.clone().filter(|_| self.is_held()) else {
            return GatePass::Open;
        };
        if *running.borrow() == 0 {
            return GatePass::Idle;
        }
        let mut held = held;
        tokio::select! {
            _ = held.wait_for(|held| !*held) => GatePass::Cleared,
            result = running.wait_for(|count| *count == 0) => match result {
                Ok(_) => GatePass::Idle,
                // The attempt went away; nothing more will be granted.
                Err(_) => GatePass::Cleared,
            },
        }
    }
}

/// Weight held by one graph task or subtask; released on drop.
#[derive(Debug)]
pub(crate) struct TracedPermit {
    // Field order matters: fields drop in declaration order, so the ticket
    // logs `released` before the permit goes back to the semaphore. Returning
    // the permit can wake a queued waiter, and its `acquire_granted` must
    // never appear ahead of the release that paid for it.
    _ticket: TraceTicket,
    _permit: OwnedSemaphorePermit,
}

/// Acquire `info.weight` permits in FIFO order, tracing the request, grant and
/// (on drop) the release or cancellation.
pub(crate) async fn acquire_traced(
    semaphore: &Arc<Semaphore>,
    trace: &SchedTrace,
    info: AcqInfo,
) -> Result<TracedPermit, AcquireError> {
    let weight = info.weight;
    let mut ticket = trace.request(info);
    let permit = Arc::clone(semaphore).acquire_many_owned(weight).await?;
    ticket.granted();
    Ok(TracedPermit {
        _ticket: ticket,
        _permit: permit,
    })
}

/// The shared budget a worker job charges its subtasks against.
#[derive(Debug)]
pub(crate) struct JobBudget {
    pub(crate) semaphore: Arc<Semaphore>,
    pub(crate) max_weight: u32,
    pub(crate) gate: AdmissionGate,
    pub(crate) trace: SchedTrace,
    pub(crate) task: String,
}

impl JobBudget {
    /// Clamp a requested subtask weight to the executor's budget.
    pub(crate) fn clamp(&self, weight: u32) -> u32 {
        weight.min(self.max_weight)
    }

    /// Acquire the task's own `weight` again after `attempt` gave it back.
    pub(crate) async fn acquire_parent(
        &self,
        attempt: u32,
        weight: u32,
    ) -> Result<TracedPermit, AcquireError> {
        let info = AcqInfo {
            task: self.task.clone(),
            attempt,
            key: None,
            weight,
        };
        acquire_traced(&self.semaphore, &self.trace, info).await
    }
}

/// Admission context for one worker `run` job: the parent task's weight and
/// the budget its subtasks are charged against.
#[derive(Debug)]
pub(crate) struct RunAdmission {
    pub(crate) budget: Arc<JobBudget>,
    pub(crate) parent_weight: u32,
    /// The parent permit; dropped at the attempt's first non-empty
    /// `spawnSubtasks`, and between `runHeld` and `resumeRun`.
    pub(crate) parent: Option<TracedPermit>,
}

impl RunAdmission {
    /// Re-acquire the parent weight for a retry attempt if the previous
    /// attempt released it.
    pub(crate) async fn restore_parent(&mut self, attempt: u32) -> Result<(), AcquireError> {
        if self.parent.is_some() {
            return Ok(());
        }
        let permit = self.budget.acquire_parent(attempt, self.parent_weight);
        self.parent = Some(permit.await?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn open_gate_passes_immediately() {
        let (_tx, mut running) = watch::channel(3usize);
        assert_eq!(
            AdmissionGate::open().pass(&mut running).await,
            GatePass::Open
        );
    }

    #[tokio::test(start_paused = true)]
    async fn held_gate_with_no_running_subtasks_passes_as_idle() {
        let (_held_tx, held_rx) = watch::channel(true);
        let (_tx, mut running) = watch::channel(0usize);
        let gate = AdmissionGate::from_watch(held_rx);
        assert_eq!(gate.pass(&mut running).await, GatePass::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn held_gate_waits_until_last_running_subtask_settles() {
        let (_held_tx, held_rx) = watch::channel(true);
        let (running_tx, mut running) = watch::channel(1usize);
        let gate = AdmissionGate::from_watch(held_rx);
        let waiter = tokio::spawn(async move { gate.pass(&mut running).await });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!waiter.is_finished(), "gate must hold while a subtask runs");
        running_tx.send_replace(0);
        assert_eq!(waiter.await.unwrap(), GatePass::Idle);
    }

    #[tokio::test(start_paused = true)]
    async fn held_gate_opens_when_pressure_clears() {
        let (held_tx, held_rx) = watch::channel(true);
        let (_running_tx, mut running) = watch::channel(2usize);
        let gate = AdmissionGate::from_watch(held_rx);
        let waiter = tokio::spawn(async move { gate.pass(&mut running).await });
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(!waiter.is_finished());
        held_tx.send_replace(false);
        assert_eq!(waiter.await.unwrap(), GatePass::Cleared);
    }

    #[tokio::test(start_paused = true)]
    async fn closed_pressure_channel_counts_as_clear() {
        let (held_tx, held_rx) = watch::channel(true);
        let (_running_tx, mut running) = watch::channel(2usize);
        let gate = AdmissionGate::from_watch(held_rx);
        drop(held_tx);
        assert_eq!(gate.pass(&mut running).await, GatePass::Cleared);
    }

    #[tokio::test]
    async fn dropping_traced_permit_returns_weight() {
        let semaphore = Arc::new(Semaphore::new(4));
        let info = AcqInfo {
            task: "a#b".to_owned(),
            attempt: 1,
            key: None,
            weight: 3,
        };
        let permit = acquire_traced(&semaphore, &SchedTrace::disabled(), info)
            .await
            .unwrap();
        assert_eq!(semaphore.available_permits(), 1);
        drop(permit);
        assert_eq!(semaphore.available_permits(), 4);
    }

    /// Records the semaphore's free permits at the moment each trace event
    /// is written.
    struct FreeAtEvent {
        semaphore: Arc<Semaphore>,
        seen: Arc<std::sync::Mutex<Vec<(String, usize)>>>,
    }

    impl std::io::Write for FreeAtEvent {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let event: serde_json::Value = serde_json::from_slice(buf).expect("trace line is JSON");
            let name = event["ev"].as_str().unwrap_or_default().to_owned();
            let free = self.semaphore.available_permits();
            self.seen.lock().unwrap().push((name, free));
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn released_is_traced_before_weight_returns_to_semaphore() {
        let semaphore = Arc::new(Semaphore::new(4));
        let seen = Arc::default();
        let trace = SchedTrace::from_writer(Box::new(FreeAtEvent {
            semaphore: Arc::clone(&semaphore),
            seen: Arc::clone(&seen),
        }));
        let info = AcqInfo {
            task: "a#b".to_owned(),
            attempt: 1,
            key: None,
            weight: 3,
        };
        let permit = acquire_traced(&semaphore, &trace, info).await.unwrap();
        drop(permit);

        // A waiter woken by the returned weight logs its grant only after the
        // weight is back, so `released` must be written while it's still held.
        let released = seen
            .lock()
            .unwrap()
            .iter()
            .find(|(name, _)| name == "released")
            .map(|(_, free)| *free);
        assert_eq!(released, Some(1));
        assert_eq!(semaphore.available_permits(), 4);
    }
}
