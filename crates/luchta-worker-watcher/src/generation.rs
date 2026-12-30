use std::collections::{HashMap, HashSet};
use std::process::ExitStatus;

use luchta_worker::{
    ProxyError, RawDelegate, SharedWriter, StdinFailure, WorkerMessage, WorkerResponse,
};
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InFlightKind {
    Run,
    Resolve,
}

pub struct Generation {
    id: u64,
    command: Vec<String>,
    delegate: RawDelegate,
    in_flight: HashMap<String, InFlightKind>,
    /// Runs already failed by the router (a `runSubtask` or `resumeRun` for
    /// them could not be written). Late responses for them are dropped so the
    /// engine never sees a second terminal for the same id.
    abandoned: HashSet<String>,
}

impl Generation {
    pub fn new(
        id: u64,
        command: Vec<String>,
        stderr_writer: SharedWriter,
    ) -> Result<(Self, mpsc::Receiver<String>), ProxyError> {
        let mut delegate = RawDelegate::spawn_with_stderr(command.clone(), stderr_writer)?;
        let stdout = delegate
            .take_stdout()
            .ok_or(ProxyError::MissingPipe("stdout"))?;
        Ok((
            Self {
                id,
                command,
                delegate,
                in_flight: HashMap::new(),
                abandoned: HashSet::new(),
            },
            stdout,
        ))
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn command(&self) -> &[String] {
        &self.command
    }

    /// Resolves with the failure if a line this generation accepted could
    /// not be written to the delegate. See [`RawDelegate::take_stdin_failure`].
    pub fn take_stdin_failure(&mut self) -> Option<oneshot::Receiver<StdinFailure>> {
        self.delegate.take_stdin_failure()
    }

    pub async fn exit_status(&self) -> Option<ExitStatus> {
        self.delegate.exit_status().await
    }

    /// Writes a job-starting message (`run`/`resolveTask`) and tracks its id as
    /// in flight. Continuations go through [`Self::send_continuation`].
    pub fn send(&mut self, msg: &WorkerMessage) -> Result<(), ProxyError> {
        self.write(msg)?;
        if let Some(kind) = tracked_kind(msg) {
            self.abandoned.remove(msg.id());
            self.in_flight.insert(msg.id().to_owned(), kind);
        }
        Ok(())
    }

    /// Writes a continuation of an in-flight job (a `runSubtask` grant or
    /// `resumeRun`) without touching the in-flight set: the run's id stays
    /// tracked until its own terminal arrives.
    pub fn send_continuation(&self, msg: &WorkerMessage) -> Result<(), ProxyError> {
        self.write(msg)
    }

    fn write(&self, msg: &WorkerMessage) -> Result<(), ProxyError> {
        let line = serde_json::to_string(msg)?;
        self.delegate.send_line(line)
    }

    /// Whether `id` is a `run` job this generation is still executing.
    pub fn owns_run(&self, id: &str) -> bool {
        self.in_flight.get(id) == Some(&InFlightKind::Run)
    }

    /// Stops tracking `id` after the router has reported a terminal for it on
    /// the worker's behalf.
    pub fn abandon(&mut self, id: &str) {
        if self.in_flight.remove(id).is_some() {
            self.abandoned.insert(id.to_owned());
        }
    }

    /// Records a response against this generation's in-flight set, dropping the id
    /// once its terminal (`done`/`resolved`) arrives. Returns whether the
    /// response should be forwarded: responses for abandoned ids are not.
    pub fn on_response(&mut self, resp: &WorkerResponse) -> bool {
        let terminal = is_terminal(resp);
        if self.abandoned.contains(resp.id()) {
            if terminal {
                self.abandoned.remove(resp.id());
            }
            return false;
        }
        if terminal {
            self.in_flight.remove(resp.id());
        }
        true
    }

    pub fn in_flight_len(&self) -> usize {
        self.in_flight.len()
    }

    pub fn drain_in_flight(&self) -> Vec<(String, InFlightKind)> {
        self.in_flight
            .iter()
            .map(|(id, kind)| (id.clone(), *kind))
            .collect()
    }

    /// Closes the delegate's stdin without terminating it, so it can finish
    /// and exit on EOF. Used at shutdown; later writes fail with
    /// `StdinClosed`.
    pub async fn close_stdin(&self) {
        self.delegate.close_stdin().await;
    }

    pub async fn shutdown(self) -> Result<(), ProxyError> {
        self.delegate.shutdown().await
    }
}

/// The kind of job `message` belongs to: a continuation belongs to the `run`
/// it continues, so a failure to deliver it fails that run.
pub fn in_flight_kind(message: &WorkerMessage) -> InFlightKind {
    match message {
        WorkerMessage::Run(_) | WorkerMessage::RunSubtask(_) | WorkerMessage::ResumeRun { .. } => {
            InFlightKind::Run
        }
        WorkerMessage::ResolveTask(_) => InFlightKind::Resolve,
    }
}

/// The in-flight entry a message starts, if any. Continuations start nothing.
fn tracked_kind(message: &WorkerMessage) -> Option<InFlightKind> {
    match message {
        WorkerMessage::RunSubtask(_) | WorkerMessage::ResumeRun { .. } => None,
        WorkerMessage::Run(_) | WorkerMessage::ResolveTask(_) => Some(in_flight_kind(message)),
    }
}

fn is_terminal(resp: &WorkerResponse) -> bool {
    matches!(
        resp,
        WorkerResponse::Done { .. } | WorkerResponse::Resolved { .. }
    )
}

#[cfg(test)]
fn test_stderr_writer() -> SharedWriter {
    std::sync::Arc::new(tokio::sync::Mutex::new(Box::new(tokio::io::stderr())))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use luchta_worker::{
        LogStream, ResolveMode, ResolveTask, RunSubtask, TaskProgress, WorkerRequest,
    };

    use super::*;

    fn run_message(id: &str) -> WorkerMessage {
        WorkerMessage::Run(WorkerRequest::new(id, "build"))
    }

    fn resolve_message(id: &str) -> WorkerMessage {
        WorkerMessage::ResolveTask(ResolveTask {
            id: id.to_owned(),
            name: "build".to_owned(),
            command: String::new(),
            package: "pkg".to_owned(),
            cwd: None,
            scripts: Vec::new(),
            inputs: Vec::new(),
            mode: ResolveMode::Run,
        })
    }

    async fn cat_generation(id: u64) -> Generation {
        let (generation, _stdout) =
            Generation::new(id, vec!["cat".to_owned()], test_stderr_writer())
                .expect("spawn generation");
        generation
    }

    #[tokio::test]
    async fn terminal_response_removes_in_flight_id() {
        let mut generation = cat_generation(1).await;
        generation.send(&run_message("a")).expect("send succeeds");

        assert_eq!(generation.in_flight_len(), 1);
        generation.on_response(&WorkerResponse::done("a", 0));
        assert_eq!(generation.in_flight_len(), 0);

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn non_terminal_response_keeps_in_flight_id() {
        let mut generation = cat_generation(2).await;
        generation.send(&run_message("a")).expect("send succeeds");

        generation.on_response(&WorkerResponse::log("a", LogStream::Stdout, "line"));
        assert_eq!(generation.in_flight_len(), 1);

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn progress_response_keeps_in_flight_id() {
        let mut generation = cat_generation(20).await;
        generation.send(&run_message("a")).expect("send succeeds");

        generation.on_response(&WorkerResponse::progress(
            "a",
            TaskProgress {
                completed: 1,
                pending: 2,
                ..TaskProgress::default()
            },
        ));
        assert_eq!(generation.in_flight_len(), 1);

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn drain_in_flight_ids_returns_outstanding_ids() {
        let mut generation = cat_generation(6).await;
        generation.send(&run_message("a")).expect("send succeeds");
        generation
            .send(&resolve_message("b"))
            .expect("send succeeds");

        let mut in_flight = generation.drain_in_flight();
        in_flight.sort_by(|left, right| left.0.cmp(&right.0));
        assert_eq!(
            in_flight,
            vec![
                ("a".to_owned(), InFlightKind::Run),
                ("b".to_owned(), InFlightKind::Resolve),
            ]
        );

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn generation_exposes_command_and_exit_status() {
        let (generation, mut stdout) = Generation::new(
            8,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "printf 'ready\n'; exit 9".to_owned(),
            ],
            test_stderr_writer(),
        )
        .expect("spawn generation");
        assert_eq!(
            generation.command(),
            &[
                "sh".to_owned(),
                "-c".to_owned(),
                "printf 'ready\n'; exit 9".to_owned()
            ]
        );

        let line = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should complete")
            .expect("stdout line");
        assert_eq!(line, "ready");
        let closed = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should complete after exit");
        assert!(closed.is_none());

        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = generation
            .exit_status()
            .await
            .expect("exit status should be captured");
        assert_eq!(status.code(), Some(9));

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn continuations_keep_run_in_flight_without_new_entry() {
        let mut generation = cat_generation(30).await;
        generation.send(&run_message("a")).expect("send succeeds");
        generation
            .send_continuation(&WorkerMessage::RunSubtask(RunSubtask::new("a", "k", 1, 5)))
            .expect("grant written");
        generation
            .send(&WorkerMessage::RunSubtask(RunSubtask::new("a", "j", 1, 6)))
            .expect("grant written via send");
        let resume = WorkerMessage::ResumeRun { id: "a".to_owned() };
        generation.send(&resume).expect("resume written via send");

        assert_eq!(
            generation.drain_in_flight(),
            vec![("a".to_owned(), InFlightKind::Run)]
        );
        assert!(generation.owns_run("a"));
        assert!(
            generation.on_response(&WorkerResponse::subtask_done(&RunSubtask::new(
                "a", "k", 1, 5
            )))
        );
        assert!(generation.on_response(&WorkerResponse::run_held("a")));
        assert!(generation.on_response(&WorkerResponse::run_ready("a")));
        assert!(generation.owns_run("a"));

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn abandoned_run_drops_late_responses() {
        let mut generation = cat_generation(31).await;
        generation.send(&run_message("a")).expect("send succeeds");
        generation.abandon("a");

        assert_eq!(generation.in_flight_len(), 0);
        assert!(!generation.owns_run("a"));
        assert!(!generation.on_response(&WorkerResponse::log("a", LogStream::Stdout, "late")));
        assert!(!generation.on_response(&WorkerResponse::done("a", 0)));
        // Once the late terminal is consumed, the id is forgotten.
        assert!(generation.on_response(&WorkerResponse::done("a", 0)));

        generation.shutdown().await.expect("shutdown succeeds");
    }

    #[tokio::test]
    async fn new_returns_generation_id_and_stdout_receiver() {
        let (generation, mut stdout) =
            Generation::new(7, vec!["cat".to_owned()], test_stderr_writer())
                .expect("spawn generation");
        assert_eq!(generation.id(), 7);
        drop(generation);
        let closed = tokio::time::timeout(Duration::from_secs(2), stdout.recv())
            .await
            .expect("recv should complete after drop");
        assert!(closed.is_none());
    }
}
