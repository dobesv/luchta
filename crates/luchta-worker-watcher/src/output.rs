//! The watcher's stdout: the frames it relays from its delegate, and the
//! terminals it writes for jobs the delegate can't answer any more.

use luchta_worker::{ProxyError, ResolveResult, WorkerResponse};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::generation::{Generation, InFlightKind};

pub struct ResponseWriter {
    stdout: Box<dyn AsyncWrite + Unpin + Send>,
}

impl ResponseWriter {
    pub fn new(stdout: Box<dyn AsyncWrite + Unpin + Send>) -> Self {
        Self { stdout }
    }

    pub async fn write_frame(&mut self, response: &WorkerResponse) -> Result<(), ProxyError> {
        let line = serde_json::to_string(response)?;
        self.stdout.write_all(line.as_bytes()).await?;
        self.stdout.write_all(b"\n").await?;
        self.stdout.flush().await?;
        Ok(())
    }

    /// Ends job `id` for the engine: `done(1)`, or a rejected `resolved`.
    pub async fn fail_job(&mut self, id: &str, kind: InFlightKind) -> Result<(), ProxyError> {
        self.write_frame(&failed_job_response(id, kind)).await
    }

    /// Fails whatever `generation` still has in flight.
    pub async fn fail_jobs_of(&mut self, generation: &Generation) -> Result<(), ProxyError> {
        for (id, kind) in generation.drain_in_flight() {
            self.fail_job(&id, kind).await?;
        }
        Ok(())
    }
}

fn failed_job_response(id: &str, kind: InFlightKind) -> WorkerResponse {
    match kind {
        InFlightKind::Run => WorkerResponse::done(id, 1),
        InFlightKind::Resolve => WorkerResponse::resolved(
            id,
            ResolveResult::reject("worker restarted before resolve completed"),
        ),
    }
}
