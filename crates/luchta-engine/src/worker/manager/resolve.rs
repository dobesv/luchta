//! `resolveTask` requests, which fail when the worker goes silent.
//!
//! A worker that is alive but never answers would otherwise hold up every
//! command that builds the task graph (#1413).

use std::{sync::Arc, time::Duration};

use tokio::time::Instant;

use super::{write_diagnostic, WorkerError, WorkerManager};
use crate::{
    worker::{
        handle::WorkerHandle,
        io_tasks::evict_worker_handle,
        protocol::{ResolveResult, ResolveTask, WorkerMessage, WorkerResponse},
    },
    TaskResolver,
};

impl TaskResolver for WorkerManager {
    /// Resolves a task by sending a `ResolveTask` to its worker and awaiting the
    /// single `Resolved` decision (logs are streamed). A crash is retried once
    /// on a fresh worker; a worker that stops answering is not.
    async fn resolve(&self, worker: &str, request: ResolveTask) -> Result<ResolveResult, String> {
        let first = self.resolve_once(worker, request.clone()).await;
        let outcome = if self.should_retry(&first, None) {
            self.resolve_once(worker, request).await
        } else {
            first
        };
        outcome.map_err(|error| error.to_string())
    }
}

impl WorkerManager {
    async fn resolve_once(
        &self,
        worker_name: &str,
        request: ResolveTask,
    ) -> Result<ResolveResult, WorkerError> {
        let id = request.id.clone();
        let handle = self.worker_for_job(worker_name, &id).await?;
        let exchange = self.exchange(
            worker_name,
            &handle,
            WorkerMessage::ResolveTask(request),
            None,
            WorkerResponse::into_resolve_result,
        );
        // Sending is inside the limit too: it blocks once a worker that doesn't
        // read its stdin has let the request queue fill up.
        let outcome = tokio::select! {
            biased;
            outcome = exchange => outcome,
            () = self.watch_for_silence(worker_name, &handle, &id) => {
                self.kill_unresponsive(&handle).await;
                return Err(self.resolve_timeout_error(worker_name, &handle, &id).await);
            }
        };
        match outcome {
            // Another request gave up on this process and killed it, so this
            // isn't a crash to retry.
            Err(WorkerError::Crashed { .. }) if handle.reply_clock.is_unresponsive() => {
                Err(self.resolve_timeout_error(worker_name, &handle, &id).await)
            }
            outcome => outcome,
        }
    }

    /// Returns once the worker has been silent for the whole limit, after
    /// warning about it on the way. Never returns if the worker is being
    /// stopped by then. That ends the request by itself, with the reason the
    /// worker was stopped for, which may be a crash to retry.
    async fn watch_for_silence(&self, worker_name: &str, handle: &WorkerHandle, id: &str) {
        let clock = &handle.reply_clock;
        let sent = Instant::now();
        if self.resolve_warning_delay < self.resolve_timeout {
            clock.silence(sent, self.resolve_warning_delay).await;
            if !handle.is_stopping() && clock.claim_warning() {
                write_diagnostic(
                    None,
                    &format!(
                        "warning: still waiting for worker '{worker_name}' to resolve task \
                         '{id}'; it has sent nothing for {}s",
                        self.resolve_warning_delay.as_secs_f64()
                    ),
                );
            }
        }
        clock.silence(sent, self.resolve_timeout).await;
        if handle.is_stopping() {
            std::future::pending::<()>().await;
        }
    }

    /// Evict the worker, so that later requests get a fresh process, and stop
    /// it. The other jobs on it fail or retry.
    pub(super) async fn kill_unresponsive(&self, handle: &Arc<WorkerHandle>) {
        handle.reply_clock.set_unresponsive();
        handle.start_teardown(Duration::ZERO);
        evict_worker_handle(&self.workers, handle).await;
        handle.shutdown(Duration::ZERO).await;
    }

    async fn resolve_timeout_error(
        &self,
        worker_name: &str,
        handle: &WorkerHandle,
        id: &str,
    ) -> WorkerError {
        let detail = handle
            .crash_state
            .lock()
            .await
            .unresponsive_detail(worker_name);
        WorkerError::ResolveTimeout {
            worker: worker_name.to_owned(),
            id: id.to_owned(),
            limit: self.resolve_timeout,
            detail,
        }
    }
}

#[cfg(test)]
pub(super) mod tests;
