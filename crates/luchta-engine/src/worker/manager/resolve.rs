//! `resolveTask` requests, which fail when the worker goes silent.
//!
//! A worker that is alive but never answers would otherwise hold up every
//! command that builds the task graph (#1413).

use std::{sync::Arc, time::Duration};

use tokio::time::Instant;

use super::{write_diagnostic, WorkerError, WorkerManager};
use crate::{
    worker::{
        handle::{KillGroupOnDrop, WorkerHandle},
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
                self.kill_unresponsive(worker_name, &handle).await;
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
    /// warning about it on the way.
    async fn watch_for_silence(&self, worker_name: &str, handle: &WorkerHandle, id: &str) {
        let clock = &handle.reply_clock;
        let sent = Instant::now();
        if self.resolve_warning_delay < self.resolve_timeout {
            clock.silence(sent, self.resolve_warning_delay).await;
            if clock.claim_warning() {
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
    }

    /// Evict the worker, so that later requests get a fresh process, and kill
    /// its process group. Closes the channels of the other jobs on it, so that
    /// they fail or retry. Does nothing if another request is already doing this.
    ///
    /// Both still happen if this future is dropped. The guard is out here, not
    /// in the task, so that dropping it kills the group at once; the task then
    /// sees the exit and closes the channels. Nothing else would close them:
    /// the reader, writer and reaper leave that to `shutdown` once it starts.
    pub(super) async fn kill_unresponsive(&self, worker_name: &str, handle: &Arc<WorkerHandle>) {
        if !handle.reply_clock.claim_kill() {
            return;
        }
        let _kill = KillGroupOnDrop(handle.pgid);
        self.evict_if_current(worker_name, handle).await;
        let handle = Arc::clone(handle);
        let shutdown = tokio::spawn(async move { handle.shutdown(Duration::ZERO).await });
        // Fails only if the runtime is stopping, which drops the jobs too.
        let _ = shutdown.await;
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
mod tests;
