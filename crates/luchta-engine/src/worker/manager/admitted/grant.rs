//! The acquisitions an attempt makes while its worker runs: a subtask's weight
//! (wait on the pressure gate, take the weight, hand `runSubtask` to the
//! worker's writer) and a held run's own weight (take it, hand over
//! `resumeRun`).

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

/// Result of one acquisition.
pub(super) enum Grant {
    /// Weight granted and `runSubtask` handed to the writer.
    Sent {
        key: String,
        /// Token the worker must echo in `subtaskDone`.
        grant: u64,
        permit: Option<TracedPermit>,
    },
    /// A held run's weight granted and `resumeRun` handed to the writer.
    Resumed(TracedPermit),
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
    /// Trace `event` for this task and attempt.
    pub(super) fn emit(&self, event: &str, extra: serde_json::Value) {
        self.budget.trace.emit(event, self.trace_fields(extra));
    }

    /// The task/attempt identity of a trace event, merged with `extra`.
    fn trace_fields(&self, mut extra: serde_json::Value) -> serde_json::Value {
        extra["task"] = json!(self.budget.task);
        extra["attempt"] = json!(self.attempt);
        extra
    }
}

/// Hand `message` to the worker's writer; `false` when it is gone.
async fn send(writer_tx: &SharedWriterTx, message: WorkerMessage) -> bool {
    let sender: Option<mpsc::Sender<WorkerMessage>> = writer_tx.lock().await.clone();
    let Some(sender) = sender else {
        return false;
    };
    sender.send(message).await.is_ok()
}

/// Start acquiring `weight` for `key`. `running` counts the attempt's
/// dispatched, unsettled subtasks for the gate's progress exception.
pub(super) fn acquire_subtask(
    source: GrantSource,
    running: watch::Receiver<usize>,
    key: String,
    weight: u32,
) -> GrantFuture {
    Box::pin(GrantContext { source, running }.run(key, weight))
}

/// Start taking a held run's own `weight` back. It queues like the run's
/// first acquisition did, without the pressure gate: the gate only delays
/// extra subtasks.
pub(super) fn resume_run(source: GrantSource, weight: u32) -> GrantFuture {
    Box::pin(async move {
        let acquired = source.budget.acquire_parent(source.attempt, weight).await;
        let Ok(permit) = acquired else {
            return Grant::WriteFailed;
        };
        let id = source.job_id.to_string();
        if !send(&source.writer_tx, WorkerMessage::ResumeRun { id }).await {
            return Grant::WriteFailed;
        }
        source.emit("run_resumed", json!({}));
        Grant::Resumed(permit)
    })
}

/// A subtask acquisition's owned state, so its future is `'static`.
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
        let job_id = self.source.job_id.to_string();
        let message = WorkerMessage::RunSubtask(RunSubtask::new(job_id, &*key, weight, grant));
        if !send(&self.source.writer_tx, message).await {
            return Grant::WriteFailed;
        }
        self.source.emit(
            "subtask_dispatched",
            json!({ "key": key, "weight": weight, "grant": grant }),
        );
        Grant::Sent { key, grant, permit }
    }

    /// Waits at the memory-pressure gate. Tracing uses `would_hold`'s pressure
    /// read; `pass` can still wait if pressure rises before its own read.
    async fn wait_for_gate(&mut self) {
        let gate = &self.source.budget.gate;
        let fields = gate
            .would_hold(*self.running.borrow())
            .then(|| self.source.trace_fields(json!({})));
        let mut span = GateWaitSpan::begin_wait(&self.source.budget.trace, fields);
        let pass = gate.pass(&mut self.running).await;
        span.close(gate_wait_reason(pass));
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

#[cfg(test)]
mod resume_tests {
    use tokio::sync::Semaphore;

    use super::*;
    use crate::admission::AdmissionGate;

    /// Trace output the test can read back.
    #[derive(Clone, Default)]
    struct TraceLines(Arc<std::sync::Mutex<Vec<u8>>>);

    impl TraceLines {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl std::io::Write for TraceLines {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn source(writer: Option<mpsc::Sender<WorkerMessage>>) -> (GrantSource, TraceLines) {
        let lines = TraceLines::default();
        let budget = JobBudget {
            semaphore: Arc::new(Semaphore::new(4)),
            max_weight: 4,
            gate: AdmissionGate::open(),
            trace: SchedTrace::from_writer(Box::new(lines.clone())),
            task: "a#b".to_owned(),
        };
        let source = GrantSource {
            budget: Arc::new(budget),
            attempt: 1,
            job_id: "a#b".into(),
            writer_tx: Arc::new(tokio::sync::Mutex::new(writer)),
        };
        (source, lines)
    }

    #[tokio::test]
    async fn resume_takes_the_weight_before_sending_resume_run() {
        let (tx, mut rx) = mpsc::channel(1);
        let (source, trace) = source(Some(tx));
        let Grant::Resumed(_permit) = resume_run(source.clone(), 3).await else {
            panic!("expected the run to resume");
        };
        assert_eq!(source.budget.semaphore.available_permits(), 1);
        let sent = rx.recv().await.expect("resumeRun sent");
        assert_eq!((sent.kind(), sent.id()), ("resumeRun", "a#b"));
        assert!(trace.text().contains("run_resumed"), "{}", trace.text());
    }

    #[tokio::test]
    async fn failed_resume_write_is_reported_and_returns_the_weight() {
        let (closed, _) = mpsc::channel(1);
        for writer in [None, Some(closed)] {
            let (source, trace) = source(writer);
            assert!(matches!(
                resume_run(source.clone(), 3).await,
                Grant::WriteFailed
            ));
            assert_eq!(source.budget.semaphore.available_permits(), 4);
            let trace = trace.text();
            assert!(trace.contains("acquire_granted"), "{trace}");
            assert!(!trace.contains("run_resumed"), "{trace}");
        }
    }
}
