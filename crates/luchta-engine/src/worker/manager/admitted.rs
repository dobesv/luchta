//! Worker `run` jobs whose subtasks share the executor's weight budget.
//!
//! The executor hands the job its parent permit inside a [`RunAdmission`].
//! Each attempt owns its subtask grants, a FIFO queue of announced keys and at
//! most one pending acquisition. The first non-empty `spawnSubtasks` frame of
//! an attempt drops the parent permit; from then on the job is charged only for
//! granted, unsettled subtasks. The pending acquisition is polled alongside
//! the job's response channel, so frames keep draining while it waits on the
//! pressure gate, the semaphore or a backpressured writer.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};

use luchta_worker::{SubtaskSpec, WorkerDonePayload};
use serde_json::json;
use tokio::sync::watch;

use super::{write_diagnostic, WorkerError, WorkerManager};
use crate::{
    admission::{RunAdmission, TracedPermit},
    worker::{
        handle::{SharedWriterTx, WorkerHandle},
        protocol::{WorkerMessage, WorkerRequest, WorkerResponse},
    },
    ExecutionLogSink,
};

mod grant;
mod version;

use grant::{Grant, GrantFuture, GrantSource};
use version::check_spawn_version;

enum AttemptEvent {
    Grant(Grant),
    Frame(Option<WorkerResponse>),
}

/// Per-attempt subtask state. Dropping it cancels the pending acquisition and
/// releases every grant.
struct Attempt<'a> {
    admission: &'a mut RunAdmission,
    attempt: u32,
    /// Highest subtask protocol version offered on the `run` frame, if any.
    offered: Option<u32>,
    job_id: String,
    source: GrantSource,
    announced: HashSet<String>,
    queue: VecDeque<(String, u32)>,
    pending: Option<GrantFuture>,
    /// Dispatched, unsettled subtasks by grant token, with their key.
    dispatched: HashMap<u64, (String, Option<TracedPermit>)>,
    running: watch::Sender<usize>,
}

impl<'a> Attempt<'a> {
    fn new(
        admission: &'a mut RunAdmission,
        attempt: u32,
        offered: Option<u32>,
        job: (String, SharedWriterTx),
    ) -> Self {
        let (job_id, writer_tx) = job;
        let source = GrantSource {
            budget: Arc::clone(&admission.budget),
            attempt,
            job_id: job_id.as_str().into(),
            writer_tx,
        };
        Self {
            admission,
            attempt,
            offered,
            job_id,
            source,
            announced: HashSet::new(),
            queue: VecDeque::new(),
            pending: None,
            dispatched: HashMap::new(),
            running: watch::channel(0).0,
        }
    }

    async fn next_grant(&mut self) -> Grant {
        let Some(pending) = self.pending.as_mut() else {
            return std::future::pending().await;
        };
        let grant = pending.await;
        self.pending = None;
        grant
    }

    fn start_next(&mut self) {
        if self.pending.is_some() {
            return;
        }
        let Some((key, weight)) = self.queue.pop_front() else {
            return;
        };
        self.pending = Some(self.source.acquire(self.running.subscribe(), key, weight));
    }

    fn on_granted(&mut self, key: String, grant: u64, permit: Option<TracedPermit>) {
        self.dispatched.insert(grant, (key, permit));
        self.running.send_modify(|count| *count += 1);
        self.start_next();
    }

    /// Accept a `spawnSubtasks` batch, or describe the protocol violation.
    fn on_spawn(&mut self, version: Option<u32>, subtasks: Vec<SubtaskSpec>) -> Result<(), String> {
        check_spawn_version(self.offered, version)?;
        let mut batch = HashSet::new();
        if let Some(duplicate) = subtasks
            .iter()
            .find(|spec| self.announced.contains(&spec.key) || !batch.insert(spec.key.as_str()))
        {
            return Err(format!("subtask key '{}' announced twice", duplicate.key));
        }
        // An empty batch announces nothing, so the job keeps running on its
        // own weight. Dropping the parent permit here would leave it running
        // with no capacity charged.
        if subtasks.is_empty() {
            return Ok(());
        }
        let budget = &self.source.budget;
        budget.trace.emit(
            "subtasks_announced",
            json!({ "task": budget.task, "attempt": self.attempt, "count": subtasks.len() }),
        );
        for spec in subtasks {
            let weight = budget.clamp(spec.weight);
            self.announced.insert(spec.key.clone());
            self.queue.push_back((spec.key, weight));
        }
        // The job now borrows weight per subtask instead of holding its own.
        self.admission.parent = None;
        self.start_next();
        Ok(())
    }

    /// Release the weight of the subtask dispatched under `grant`. Nothing is
    /// released unless `grant` is a live grant of this attempt for `key`;
    /// otherwise the reason is returned for a warning.
    fn on_subtask_done(&mut self, key: &str, grant: u64) -> Result<(), String> {
        match self.dispatched.get(&grant) {
            None => {
                return Err(format!(
                    "grant {grant} is not an unsettled grant of this run"
                ))
            }
            Some((granted_key, _)) if granted_key != key => {
                return Err(format!(
                    "grant {grant} was issued for subtask '{granted_key}'"
                ))
            }
            Some(_) => {}
        }
        self.dispatched.remove(&grant);
        self.running.send_modify(|count| *count -= 1);
        Ok(())
    }

    fn unsettled(&self) -> usize {
        let pending = usize::from(self.pending.is_some());
        [self.queue.len(), self.dispatched.len(), pending]
            .into_iter()
            .sum()
    }

    /// Stop granting: cancel the pending acquisition and drop queued keys.
    fn stop_granting(&mut self) {
        self.pending = None;
        self.queue.clear();
    }

    fn check_done(&self, done: WorkerDonePayload) -> Result<WorkerDonePayload, String> {
        let unsettled = self.unsettled();
        if done.exit_code == 0 && unsettled > 0 {
            return Err(format!(
                "done with exit code 0 while {unsettled} subtask(s) were unsettled"
            ));
        }
        Ok(done)
    }
}

fn protocol_error(worker_name: &str, job_id: &str, detail: String) -> WorkerError {
    WorkerError::Protocol {
        worker: worker_name.to_owned(),
        id: job_id.to_owned(),
        detail,
    }
}

impl WorkerManager {
    /// Run a worker job whose parent permit is held in `admission`. Subtask
    /// weight is acquired from the same budget. A crash is retried once on a
    /// fresh worker; the retry re-acquires the parent weight if the first
    /// attempt had released it.
    // qual:allow(iosp) — the retry decision needs the parent weight back
    // before the second attempt; both steps stay together for clarity.
    pub(crate) async fn run_job_admitted(
        &self,
        worker_name: &str,
        mut request: WorkerRequest,
        sink: Option<&ExecutionLogSink>,
        admission: &mut RunAdmission,
    ) -> Result<WorkerDonePayload, WorkerError> {
        request.progress = sink.is_some();
        let first = self
            .run_attempt(worker_name, request.clone(), sink, (&mut *admission, 1))
            .await;
        if !self.should_retry(&first, sink) || admission.restore_parent(2).await.is_err() {
            return first;
        }
        self.run_attempt(worker_name, request, sink, (&mut *admission, 2))
            .await
    }

    fn should_retry(
        &self,
        outcome: &Result<WorkerDonePayload, WorkerError>,
        sink: Option<&ExecutionLogSink>,
    ) -> bool {
        // A channel close observed during manager shutdown is teardown, not a
        // crash; surface it without a retry.
        let Err(WorkerError::Crashed { worker, id, .. }) = outcome else {
            return false;
        };
        if self.is_shutdown() {
            return false;
        }
        write_diagnostic(
            sink,
            &format!("warning: worker '{worker}' crashed during job '{id}', retrying once"),
        );
        true
    }

    // qual:allow(iosp) — the attempt's event loop: races the pending grant
    // against the next frame and hands each event to `attempt_step`.
    async fn run_attempt(
        &self,
        worker_name: &str,
        request: WorkerRequest,
        sink: Option<&ExecutionLogSink>,
        (admission, attempt): (&mut RunAdmission, u32),
    ) -> Result<WorkerDonePayload, WorkerError> {
        let offered = request.subtask_version();
        let (handle, job_id, mut rx) = self
            .dispatch_message(worker_name, WorkerMessage::Run(request))
            .await?;
        let writer_tx = Arc::clone(&handle.writer_tx);
        let mut state = Attempt::new(admission, attempt, offered, (job_id.clone(), writer_tx));

        let outcome = loop {
            let event = tokio::select! {
                biased;
                grant = state.next_grant() => AttemptEvent::Grant(grant),
                response = rx.recv() => AttemptEvent::Frame(response),
            };
            if let Some(outcome) = self
                .attempt_step(worker_name, (&handle, sink), &mut state, event)
                .await
            {
                break outcome;
            }
        };

        self.finish_job(&handle, &job_id, sink).await;
        // Grants are released only after the job channel is gone.
        drop(state);
        outcome
    }

    async fn attempt_step(
        &self,
        worker_name: &str,
        (handle, sink): (&Arc<WorkerHandle>, Option<&ExecutionLogSink>),
        state: &mut Attempt<'_>,
        event: AttemptEvent,
    ) -> Option<Result<WorkerDonePayload, WorkerError>> {
        match event {
            AttemptEvent::Grant(Grant::Sent { key, grant, permit }) => {
                state.on_granted(key, grant, permit);
                None
            }
            AttemptEvent::Grant(Grant::WriteFailed) | AttemptEvent::Frame(None) => Some(Err(self
                .crashed_error_for(worker_name, handle, &state.job_id)
                .await)),
            AttemptEvent::Frame(Some(response)) => {
                let response =
                    self.consume_stream_frame(worker_name, &state.job_id, sink, response)?;
                self.attempt_frame(worker_name, (handle, sink), state, response)
                    .await
            }
        }
    }

    async fn attempt_frame(
        &self,
        worker_name: &str,
        (handle, sink): (&Arc<WorkerHandle>, Option<&ExecutionLogSink>),
        state: &mut Attempt<'_>,
        response: WorkerResponse,
    ) -> Option<Result<WorkerDonePayload, WorkerError>> {
        let kind = response.kind();
        match response {
            WorkerResponse::SpawnSubtasks {
                version, subtasks, ..
            } => {
                let detail = state.on_spawn(version, subtasks).err()?;
                Some(Err(self
                    .abort_violating_worker(worker_name, handle, state, detail)
                    .await))
            }
            WorkerResponse::SubtaskDone { key, grant, .. } => {
                if let Err(reason) = state.on_subtask_done(&key, grant) {
                    write_diagnostic(
                        sink,
                        &format!(
                            "warning: worker '{worker_name}' reported subtaskDone for subtask '{key}' grant {grant} of job '{}', but {reason}; ignoring",
                            state.job_id
                        ),
                    );
                }
                None
            }
            other => Some(match other.into_done() {
                Some(done) => state
                    .check_done(done)
                    .map_err(|detail| protocol_error(worker_name, &state.job_id, detail)),
                None => Err(protocol_error(
                    worker_name,
                    &state.job_id,
                    format!("unexpected '{kind}' response"),
                )),
            }),
        }
    }

    /// A live protocol violation: stop granting, evict and terminate the
    /// worker so sibling jobs go through crash handling (including their
    /// retry), and fail this job. The attempt's weight is released by the
    /// caller once the job is torn down.
    async fn abort_violating_worker(
        &self,
        worker_name: &str,
        handle: &Arc<WorkerHandle>,
        state: &mut Attempt<'_>,
        detail: String,
    ) -> WorkerError {
        state.stop_granting();
        self.remove_job(handle, &state.job_id).await;
        self.evict_if_current(worker_name, handle).await;
        handle.shutdown(Duration::ZERO).await;
        protocol_error(worker_name, &state.job_id, detail)
    }
}

#[cfg(test)]
mod tests;
