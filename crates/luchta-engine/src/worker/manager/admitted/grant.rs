//! One subtask acquisition: wait on the pressure gate, take the weight, then
//! hand `runSubtask` to the worker's writer.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

use luchta_worker::{RunSubtask, MAX_SUBTASK_GRANT};
use serde_json::json;
use tokio::sync::{mpsc, watch};

use crate::{
    admission::{acquire_traced, GatePass, JobBudget, TracedPermit},
    sched_trace::{AcqInfo, SchedTrace},
    worker::{handle::SharedWriterTx, protocol::WorkerMessage},
};

/// Source of grant tokens. Process-wide, so a token is never reused by a later
/// run of the same job id on the same worker while that run could still
/// receive a late `subtaskDone` (wraps only after 2^53 - 1 grants).
static NEXT_GRANT: AtomicU64 = AtomicU64::new(1);

/// Issue the next grant token, in `1..=MAX_SUBTASK_GRANT`.
fn issue_grant_token() -> u64 {
    grant_token_from(&NEXT_GRANT)
}

/// Take the next token from `counter`. The counter itself runs 1, 2, ...;
/// folding it keeps tokens in range so they survive JSON number round trips
/// in every worker language.
fn grant_token_from(counter: &AtomicU64) -> u64 {
    let next = counter.fetch_add(1, Ordering::Relaxed);
    (next.wrapping_sub(1) % MAX_SUBTASK_GRANT) + 1
}

pub(super) type GrantFuture = Pin<Box<dyn Future<Output = Grant> + Send>>;

/// Result of one subtask acquisition.
pub(super) enum Grant {
    /// Weight granted and `runSubtask` handed to the writer.
    Sent {
        key: String,
        /// Token the worker must echo in `subtaskDone`.
        grant: u64,
        permit: Option<TracedPermit>,
    },
    /// The worker's writer is gone; treated as a crash.
    WriteFailed,
}

/// What every acquisition of one attempt shares.
#[derive(Clone)]
pub(super) struct GrantSource {
    pub(super) budget: Arc<JobBudget>,
    pub(super) attempt: u32,
    pub(super) job_id: Arc<str>,
    pub(super) writer_tx: SharedWriterTx,
}

impl GrantSource {
    /// Start acquiring `weight` for `key`. `running` counts the attempt's
    /// dispatched, unsettled subtasks for the gate's progress exception.
    pub(super) fn acquire(
        &self,
        running: watch::Receiver<usize>,
        key: String,
        weight: u32,
    ) -> GrantFuture {
        let ctx = GrantContext {
            source: self.clone(),
            running,
        };
        Box::pin(ctx.run(key, weight))
    }
}

/// An acquisition's owned state, so its future is `'static`.
struct GrantContext {
    source: GrantSource,
    running: watch::Receiver<usize>,
}

impl GrantContext {
    async fn run(mut self, key: String, weight: u32) -> Grant {
        let permit = if weight == 0 {
            None
        } else {
            self.wait_for_gate().await;
            let budget = &self.source.budget;
            let info = AcqInfo {
                task: budget.task.clone(),
                attempt: self.source.attempt,
                key: Some(key.clone()),
                weight,
            };
            match acquire_traced(&budget.semaphore, &budget.trace, info).await {
                Ok(permit) => Some(permit),
                Err(_) => return Grant::WriteFailed,
            }
        };
        let grant = issue_grant_token();
        if !self.send_run_subtask(&key, weight, grant).await {
            return Grant::WriteFailed;
        }
        let fields = self.trace_fields(json!({ "key": key, "weight": weight, "grant": grant }));
        self.source.budget.trace.emit("subtask_dispatched", fields);
        Grant::Sent { key, grant, permit }
    }

    /// The task/attempt identity of a trace event, merged with `extra`.
    fn trace_fields(&self, mut extra: serde_json::Value) -> serde_json::Value {
        extra["task"] = json!(self.source.budget.task);
        extra["attempt"] = json!(self.source.attempt);
        extra
    }

    /// Waits at the memory-pressure gate. Tracing uses `would_hold`'s pressure
    /// read; `pass` can still wait if pressure rises before its own read.
    async fn wait_for_gate(&mut self) {
        let gate = &self.source.budget.gate;
        let fields = gate
            .would_hold(*self.running.borrow())
            .then(|| self.trace_fields(json!({})));
        let mut span = GateWaitSpan::begin_wait(&self.source.budget.trace, fields);
        let pass = gate.pass(&mut self.running).await;
        span.close(gate_wait_reason(pass));
    }

    async fn send_run_subtask(&self, key: &str, weight: u32, grant: u64) -> bool {
        let writer_tx = &self.source.writer_tx;
        let sender: Option<mpsc::Sender<WorkerMessage>> = writer_tx.lock().await.clone();
        let Some(sender) = sender else {
            return false;
        };
        let job_id = self.source.job_id.to_string();
        let message = WorkerMessage::RunSubtask(RunSubtask::new(job_id, key, weight, grant));
        sender.send(message).await.is_ok()
    }
}

/// The `gate_wait_end` reason for how the gate let the acquisition through.
fn gate_wait_reason(pass: GatePass) -> &'static str {
    match pass {
        GatePass::Idle => "idle",
        GatePass::Open | GatePass::Cleared => "clear",
    }
}

/// A `gate_wait_start` that still owes its `gate_wait_end`. Dropped without
/// [`GateWaitSpan::close`], because the acquisition was cancelled while it
/// waited (the parent finished or failed first), it closes the wait with
/// reason `cancelled` so the trace never shows a wait left open.
struct GateWaitSpan<'a> {
    trace: &'a SchedTrace,
    /// The end event's fields; taken once the span is closed.
    fields: Option<serde_json::Value>,
}

impl<'a> GateWaitSpan<'a> {
    /// Emits `gate_wait_start` with `fields`; `None` means the gate won't
    /// hold, so nothing is traced and [`GateWaitSpan::close`] does nothing.
    fn begin_wait(trace: &'a SchedTrace, fields: Option<serde_json::Value>) -> Self {
        if let Some(fields) = &fields {
            trace.emit("gate_wait_start", fields.clone());
        }
        Self { trace, fields }
    }

    /// Emits the `gate_wait_end`; only the first call does anything.
    fn close(&mut self, reason: &str) {
        if let Some(mut fields) = self.fields.take() {
            fields["reason"] = json!(reason);
            self.trace.emit("gate_wait_end", fields);
        }
    }
}

impl Drop for GateWaitSpan<'_> {
    fn drop(&mut self) {
        self.close("cancelled");
    }
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn fresh_counter_issues_one_then_counts_up() {
        let counter = AtomicU64::new(1);
        let tokens: Vec<u64> = (0..3).map(|_| grant_token_from(&counter)).collect();
        assert_eq!(tokens, [1, 2, 3]);
    }

    #[test]
    fn token_after_the_largest_wraps_to_one() {
        let counter = AtomicU64::new(MAX_SUBTASK_GRANT);
        assert_eq!(grant_token_from(&counter), MAX_SUBTASK_GRANT);
        assert_eq!(grant_token_from(&counter), 1);
        assert_eq!(grant_token_from(&counter), 2);
    }

    #[test]
    fn tokens_stay_in_range_when_the_counter_overflows() {
        let counter = AtomicU64::new(u64::MAX);
        for _ in 0..3 {
            let token = grant_token_from(&counter);
            assert!((1..=MAX_SUBTASK_GRANT).contains(&token), "token {token}");
        }
    }
}
