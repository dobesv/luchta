use std::collections::VecDeque;
use std::time::{Duration, Instant};

use luchta_worker::{ProxyError, SharedWriter, StdinFailure, WorkerMessage, WorkerResponse};
use tokio::io::{stderr, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

use crate::generation::{in_flight_kind, Generation, InFlightKind};
use crate::held::{can_hold, Backlog, Resumed};
use crate::output::ResponseWriter;

pub enum RouterEvent {
    Inbound(WorkerMessage),
    Response(u64, WorkerResponse),
    StdoutClosed(u64),
    /// Writing to a generation's stdin failed after the router had already
    /// handed it a line. The delegate may still hold its stdout open, so this
    /// is the only signal that a job (or a `runSubtask` or `resumeRun` its run
    /// is waiting on) was lost.
    StdinFailed(u64, String),
    FileChanged,
    /// A generation has been draining longer than [`DRAIN_TIMEOUT`]; carries the
    /// draining generation's id so a stale timer for an already-finished drain is
    /// ignored.
    DrainTimeout(u64),
    ShutdownAll,
    /// The shutdown grace period ([`SHUTDOWN_GRACE`]) elapsed. A worker with
    /// nothing in flight is terminated at once. Otherwise output the delegate
    /// wrote before this may still be queued behind it, so the router asks the
    /// live generation's stdout reader to stop receiving within
    /// [`SHUTDOWN_OUTPUT_DRAIN`] and keeps taking events until the reader's
    /// last one: [`RouterEvent::ShutdownForce`], or
    /// [`RouterEvent::StdoutClosed`] or [`RouterEvent::StdinFailed`] if the
    /// generation ended before the drain did.
    ShutdownTimeout,
    /// The post-grace drain window ended and this generation's stdout reader
    /// has forwarded everything it received; force-terminate the worker and
    /// fail what it still had in flight. Carries the generation's id so the
    /// event of a generation that has already ended can't cut its
    /// replacement short.
    ShutdownForce(u64),
}

/// Restart throttle: after `RESTART_BURST` restarts within `RESTART_WINDOW`, each
/// further restart waits `RESTART_BACKOFF`, so a crash loop or a noisy file watch
/// cannot spawn worker processes without bound.
const RESTART_WINDOW: Duration = Duration::from_secs(10);
const RESTART_BURST: usize = 8;
const RESTART_BACKOFF: Duration = Duration::from_secs(1);

/// Safety valve for draining. A restart waits for the old worker to finish its
/// in-flight tasks before starting the replacement; if a task never completes (a
/// wedged worker), the drain would otherwise block all queued work forever. After
/// this long the old worker is force-terminated and its stragglers are failed.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(600);

/// Grace period for shutdown. On shutdown the live worker's stdin is closed so it
/// can finish in-flight work and exit on its own; a worker that ignores stdin EOF
/// (or hangs) would otherwise keep the process alive forever. After this long an
/// idle worker is force-terminated; a busy one gets [`SHUTDOWN_OUTPUT_DRAIN`]
/// more before its remaining jobs fail with `done(1)`, about 4 s in all. That
/// has to stay under the engine's 5 s budget for a worker's shutdown
/// (`WorkerManager::new` in luchta-engine), or the engine gives up on the
/// watcher before the watcher reports its jobs.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);

/// How long the live generation's stdout reader keeps receiving after
/// [`SHUTDOWN_GRACE`] expired while work is still in flight. The grace timer's
/// event shares the router's queue with the reader but not its order: when the
/// queue is full, a `done` the delegate wrote inside the grace can sit behind
/// the timeout in a parked reader. So the reader, not a timer, sends
/// [`RouterEvent::ShutdownForce`], after the last line it forwards. This
/// bounds only receiving from the delegate; forwarding the lines already
/// received takes as long as the router needs to accept them.
const SHUTDOWN_OUTPUT_DRAIN: Duration = Duration::from_secs(1);

/// Which live generation slot owns a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Current,
    Draining,
}

/// Connects the router with its generations' stdout readers.
struct ReaderLink {
    /// The router's own event queue, for readers and timers to send to.
    events_tx: mpsc::Sender<RouterEvent>,
    /// When stdout readers must stop receiving so the shutdown can be forced.
    /// `None` until the shutdown grace expires with work in flight. Every
    /// generation's reader watches this one value, so a replacement started
    /// after it was set is held to the same deadline.
    force_deadline: watch::Sender<Option<tokio::time::Instant>>,
}

pub struct MessageRouter {
    /// The single live worker. All new work is routed here. `None` only while a
    /// predecessor is draining before its replacement starts: there is never more
    /// than one worker process at a time.
    current: Option<Generation>,
    /// A predecessor finishing its in-flight tasks before the replacement starts.
    /// Present only while `current` is `None`; the two are never live together.
    draining: Option<Generation>,
    /// Work that arrived while draining.
    backlog: Backlog,
    next_gen_id: u64,
    command: Vec<String>,
    output: ResponseWriter,
    stderr_writer: SharedWriter,
    reader_link: ReaderLink,
    shutting_down: bool,
    /// Timestamps of recent restarts, pruned to `RESTART_WINDOW`, for throttling.
    restarts: VecDeque<Instant>,
    /// Opt-in lifecycle logging, enabled by `LUCHTA_WORKER_WATCHER_DEBUG`.
    debug: bool,
}

impl MessageRouter {
    pub async fn new(
        command: Vec<String>,
        events_tx: mpsc::Sender<RouterEvent>,
        stdout: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Result<Self, ProxyError> {
        Self::with_router_stderr(command, events_tx, stdout, shared_stderr_writer()).await
    }

    /// Like [`MessageRouter::new`], with the router's and its delegates'
    /// stderr going to `stderr_writer`.
    async fn with_router_stderr(
        command: Vec<String>,
        events_tx: mpsc::Sender<RouterEvent>,
        stdout: Box<dyn AsyncWrite + Unpin + Send>,
        stderr_writer: SharedWriter,
    ) -> Result<Self, ProxyError> {
        let reader_link = ReaderLink {
            events_tx,
            force_deadline: watch::Sender::new(None),
        };
        let current = start_generation(0, &command, &stderr_writer, &reader_link)?;
        Ok(Self {
            current: Some(current),
            draining: None,
            backlog: Backlog::default(),
            next_gen_id: 1,
            command,
            output: ResponseWriter::new(stdout),
            stderr_writer,
            reader_link,
            shutting_down: false,
            restarts: VecDeque::new(),
            debug: std::env::var_os("LUCHTA_WORKER_WATCHER_DEBUG").is_some(),
        })
    }

    /// Handles events until shutdown is complete or an error means the router
    /// can't go on, for example because the replacement didn't start or stdout
    /// is broken.
    ///
    /// After an error the watcher exits without answering the jobs it still
    /// has. The engine treats that as a worker crash and retries them, held
    /// runs included, while a `done(1)` would fail them for good. The
    /// delegates are shut down either way: dropping one doesn't reach the
    /// processes it started.
    pub async fn run(
        mut self,
        mut events_rx: mpsc::Receiver<RouterEvent>,
    ) -> Result<(), ProxyError> {
        let mut outcome = Ok(());
        while let Some(event) = events_rx.recv().await {
            outcome = self.handle_event(event).await;
            if outcome.is_err() || self.should_stop() {
                break;
            }
        }
        let stopped = self.shutdown_remaining().await;
        outcome.and(stopped)
    }

    async fn handle_event(&mut self, event: RouterEvent) -> Result<(), ProxyError> {
        match event {
            RouterEvent::Inbound(message) => self.handle_inbound(message).await,
            RouterEvent::Response(gen_id, response) => self.handle_response(gen_id, response).await,
            RouterEvent::StdoutClosed(gen_id) => self.handle_stdout_closed(gen_id).await,
            RouterEvent::StdinFailed(gen_id, error) => {
                self.handle_stdin_failed(gen_id, error).await
            }
            RouterEvent::FileChanged => self.restart().await,
            RouterEvent::DrainTimeout(gen_id) => self.handle_drain_timeout(gen_id).await,
            RouterEvent::ShutdownAll => self.handle_shutdown_all().await,
            RouterEvent::ShutdownTimeout => self.handle_shutdown_timeout().await,
            RouterEvent::ShutdownForce(gen_id) => self.handle_shutdown_force(gen_id).await,
        }
    }

    async fn handle_inbound(&mut self, message: WorkerMessage) -> Result<(), ProxyError> {
        // Generations relay subtask frames through luchta-worker's types, so
        // never offer the worker more than this build can relay.
        let message = message.clamp_subtask_offer();
        let can_start = self.current.is_some();
        if let Some(resumed) = self.backlog.held.resume(&message, can_start) {
            // No generation has this run yet, so it can't be routed like the
            // continuations below.
            return self.continue_held_run(resumed).await;
        }
        if message.is_continuation() {
            // Routed even while shutting down: the run may need it to finish.
            return self.route_continuation(message).await;
        }
        if self.shutting_down {
            return Ok(());
        }
        if self.current.is_some() {
            self.send_to_current(message).await
        } else {
            self.queue_during_drain(message).await
        }
    }

    /// Keeps new work until the replacement starts.
    ///
    /// The engine gave a `run` its weight before sending it. If the draining
    /// worker has a job with subtasks left to start, those need weight too,
    /// and a queued run that kept its own could leave too little for the drain
    /// ever to finish. So a run gives its weight back where the engine
    /// supports that. An engine or wrapper that offers no more than version 1
    /// can't take it back, and a `resolveTask` has no weight.
    async fn queue_during_drain(&mut self, message: WorkerMessage) -> Result<(), ProxyError> {
        if !can_hold(&message) {
            self.backlog.pending.push_back(message);
            return Ok(());
        }
        let id = message.id().to_owned();
        self.backlog.held.hold(message);
        self.log_lifecycle(format!("holding run {id} until the replacement starts"))
            .await;
        self.output.write_frame(&WorkerResponse::run_held(id)).await
    }

    /// Answers a `resumeRun` for a held run: the engine has given it weight
    /// again.
    async fn continue_held_run(&mut self, resumed: Resumed) -> Result<(), ProxyError> {
        match resumed {
            Resumed::Start(message) => self.send_to_current(message).await,
            Resumed::HeldAgain(id) => self.output.write_frame(&WorkerResponse::run_held(id)).await,
        }
    }

    /// Ends every held run with `done(1)` at shutdown. Allowed at any point of
    /// a hold, including after `runReady`.
    async fn fail_held_runs(&mut self) -> Result<(), ProxyError> {
        for id in self.backlog.held.take_all() {
            log_router_error(
                &self.stderr_writer,
                format!("worker-watcher: failing held run {id}: the watcher is shutting down"),
            )
            .await;
            self.output.fail_job(&id, InFlightKind::Run).await?;
        }
        Ok(())
    }

    async fn send_to_current(&mut self, message: WorkerMessage) -> Result<(), ProxyError> {
        let id = message.id().to_owned();
        let kind = in_flight_kind(&message);
        match self.current.as_mut() {
            Some(current) => {
                if let Err(error) = current.send(&message) {
                    let gen_id = current.id();
                    log_router_error(
                        &self.stderr_writer,
                        format!(
                            "router failed to send message {id} to generation {gen_id}: {error}"
                        ),
                    )
                    .await;
                    self.output.fail_job(&id, kind).await?;
                }
                Ok(())
            }
            // No live worker (only reachable during shutdown teardown). Fail the job
            // so the engine is not left waiting for a response.
            None => self.output.fail_job(&id, kind).await,
        }
    }

    /// Delivers a `runSubtask` or `resumeRun` to the generation that has the run.
    ///
    /// Both continue an in-flight run, so they are never queued in the backlog
    /// (that would deadlock a draining run waiting for one) and never go to a
    /// generation that doesn't own the run. If no generation owns it, the run
    /// already finished or was failed when its generation was reaped, so the
    /// message is dropped.
    ///
    /// If the message can't be written, the run can't finish. When the
    /// generation's end is already on its way (an earlier write failed, so
    /// `StdinFailed` follows the output the delegate already wrote, or the
    /// router is shutting down, which ends with stdout closing or the forced
    /// shutdown after the grace and output drain), the run stays in
    /// flight and that end fails it, unless a `done` the delegate wrote
    /// first gets there before. Shutdown
    /// is how stdin gets closed on purpose (`StdinClosed`), so that case is
    /// covered too. Any other error (a message that can't be serialized, or a
    /// poisoned stdin channel) leaves nothing that would end the run, so
    /// the router fails it with `done(1)` at once.
    async fn route_continuation(&mut self, message: WorkerMessage) -> Result<(), ProxyError> {
        let id = message.id().to_owned();
        let kind = message.kind();
        let shutting_down = self.shutting_down;
        let Some(slot) = self.run_owner(&id) else {
            log_router_error(
                &self.stderr_writer,
                format!("worker-watcher: dropping {kind} for {id}: no worker generation is running that job"),
            )
            .await;
            return Ok(());
        };
        let Some(generation) = self.slot_mut(slot) else {
            return Ok(());
        };
        let Err(error) = generation.send_continuation(&message) else {
            return Ok(());
        };
        let gen_id = generation.id();
        if shutting_down || matches!(error, ProxyError::StdinWriterFailed) {
            log_router_error(
                &self.stderr_writer,
                format!("router failed to send {kind} for {id} to generation {gen_id}: {error}; {id} ends with the generation"),
            )
            .await;
            return Ok(());
        }
        generation.abandon(&id);
        log_router_error(
            &self.stderr_writer,
            format!("router failed to send {kind} for {id} to generation {gen_id}: {error}"),
        )
        .await;
        self.output.fail_job(&id, InFlightKind::Run).await?;
        match slot {
            Slot::Draining => self.finish_drain_if_idle().await,
            Slot::Current => Ok(()),
        }
    }

    fn run_owner(&self, id: &str) -> Option<Slot> {
        if self.current.as_ref().is_some_and(|c| c.owns_run(id)) {
            return Some(Slot::Current);
        }
        if self.draining.as_ref().is_some_and(|d| d.owns_run(id)) {
            return Some(Slot::Draining);
        }
        None
    }

    fn slot_mut(&mut self, slot: Slot) -> Option<&mut Generation> {
        match slot {
            Slot::Current => self.current.as_mut(),
            Slot::Draining => self.draining.as_mut(),
        }
    }

    async fn handle_response(
        &mut self,
        gen_id: u64,
        response: WorkerResponse,
    ) -> Result<(), ProxyError> {
        if self.current.as_ref().is_some_and(|c| c.id() == gen_id) {
            if self.current.as_mut().unwrap().on_response(&response) {
                self.output.write_frame(&response).await?;
            }
            return Ok(());
        }
        if self.draining.as_ref().is_some_and(|d| d.id() == gen_id) {
            if self.draining.as_mut().unwrap().on_response(&response) {
                self.output.write_frame(&response).await?;
            }
            return self.finish_drain_if_idle().await;
        }
        // A straggler from an already-reaped generation: its in-flight ids were
        // terminated when it was reaped, so drop this to avoid double-reporting.
        Ok(())
    }

    /// Once the draining worker has no in-flight tasks left, terminates it and
    /// starts the replacement, replaying any work queued during the drain.
    async fn finish_drain_if_idle(&mut self) -> Result<(), ProxyError> {
        let Some(drained) = self.draining.take_if(|d| d.in_flight_len() == 0) else {
            return Ok(());
        };
        self.log_lifecycle(format!(
            "generation {} finished draining; terminating",
            drained.id()
        ))
        .await;
        drained.shutdown().await?;
        self.complete_drain().await
    }

    /// A generation that can't be written to can't finish anything it was
    /// sent after the failure, and the delegate may never close its stdout
    /// (it could be waiting for a grant that was lost). Treat it as crashed:
    /// fail its in-flight jobs, terminate it and move on. The stdout reader
    /// sends this as the generation's last event, after forwarding whatever
    /// the delegate wrote before the failure, so there's no `StdoutClosed`
    /// after it.
    async fn handle_stdin_failed(&mut self, gen_id: u64, error: String) -> Result<(), ProxyError> {
        self.end_generation(gen_id, GenerationEnd::StdinFailed(error))
            .await
    }

    async fn handle_stdout_closed(&mut self, gen_id: u64) -> Result<(), ProxyError> {
        self.end_generation(gen_id, GenerationEnd::StdoutClosed)
            .await
    }

    async fn end_generation(&mut self, gen_id: u64, end: GenerationEnd) -> Result<(), ProxyError> {
        let Some((slot, generation)) = self.take_generation(gen_id) else {
            return Ok(());
        };
        match (slot, self.shutting_down) {
            // Ended after stdin EOF during shutdown: fail any stragglers, reap.
            (Slot::Current, true) => self.reap(generation).await,
            (Slot::Current, false) => self.restart_ended(generation, end).await,
            (Slot::Draining, _) => self.finish_ended_drain(generation, end).await,
        }
    }

    fn take_generation(&mut self, gen_id: u64) -> Option<(Slot, Generation)> {
        if let Some(current) = self.current.take_if(|c| c.id() == gen_id) {
            return Some((Slot::Current, current));
        }
        self.draining
            .take_if(|d| d.id() == gen_id)
            .map(|drained| (Slot::Draining, drained))
    }

    /// The live worker crashed or can't be written to. Fail its in-flight
    /// tasks (the engine treats a done/resolved as terminal) and respawn.
    async fn restart_ended(
        &mut self,
        current: Generation,
        end: GenerationEnd,
    ) -> Result<(), ProxyError> {
        log_generation_end(&current, &end, true, &self.stderr_writer).await;
        self.reap(current).await?;
        self.throttle_restart().await;
        self.spawn_current().await
    }

    /// The draining worker ended on its own. If it still had in-flight tasks
    /// it crashed mid-drain: fail them. Then start the replacement. A clean
    /// exit is the expected end of a drain, so only a stdin failure is logged.
    async fn finish_ended_drain(
        &mut self,
        drained: Generation,
        end: GenerationEnd,
    ) -> Result<(), ProxyError> {
        log_generation_end(&drained, &end, false, &self.stderr_writer).await;
        self.reap(drained).await?;
        self.complete_drain().await
    }

    /// Fails whatever the generation still had in flight and terminates it.
    async fn reap(&mut self, generation: Generation) -> Result<(), ProxyError> {
        // Shut it down even if stdout is broken: once this returns, nothing
        // else can.
        let reported = self.output.fail_jobs_of(&generation).await;
        let stopped = generation.shutdown().await;
        reported.and(stopped)
    }

    /// Begins replacing the current worker when a watched file changes.
    ///
    /// There is only ever one worker process. If the current worker is idle it is
    /// terminated at once and the replacement starts immediately. If it is busy, it
    /// is moved to the draining slot to finish its in-flight tasks; new work is
    /// queued (see [`Self::queue_during_drain`]) until it has finished and exited, at
    /// which point the replacement starts and the queue is replayed. Running two
    /// worker versions at once is deliberately avoided: it is low value (a restart
    /// only happens when the worker source is edited or rebuilt) and a correctness
    /// hazard. An earlier model let idle draining generations accumulate — one per
    /// restart — because an idle generation was reaped only on a response or stdout
    /// close that never came.
    async fn restart(&mut self) -> Result<(), ProxyError> {
        if self.shutting_down {
            return Ok(());
        }
        if self.draining.is_some() {
            // Already draining a predecessor; its replacement will be fresh. Nothing
            // to do — coalesce this change into the restart already in progress.
            self.log_lifecycle("watched file changed while draining; coalescing".to_owned())
                .await;
            return Ok(());
        }
        let Some(old) = self.current.take() else {
            return Ok(());
        };
        if old.in_flight_len() == 0 {
            self.log_lifecycle(format!(
                "watched file changed; generation {} idle, terminating",
                old.id()
            ))
            .await;
            old.shutdown().await?;
            return self.complete_drain().await;
        }
        self.log_lifecycle(format!(
            "watched file changed; draining generation {} ({} in-flight), queueing new work",
            old.id(),
            old.in_flight_len()
        ))
        .await;
        let gen_id = old.id();
        self.draining = Some(old);
        self.schedule_event(DRAIN_TIMEOUT, RouterEvent::DrainTimeout(gen_id));
        Ok(())
    }

    async fn handle_drain_timeout(&mut self, gen_id: u64) -> Result<(), ProxyError> {
        if !self.draining.as_ref().is_some_and(|d| d.id() == gen_id) {
            // The drain already finished; this is a stale timer.
            return Ok(());
        }
        let drained = self.draining.take().unwrap();
        log_router_error(
            &self.stderr_writer,
            format!(
                "worker-watcher: generation {} did not finish draining within {DRAIN_TIMEOUT:?}; force-terminating and failing {} in-flight task(s)",
                drained.id(),
                drained.in_flight_len()
            ),
        )
        .await;
        self.reap(drained).await?;
        self.complete_drain().await
    }

    /// Starts the replacement worker once a predecessor has finished draining and
    /// replays work queued during the drain, then announces the held runs. The
    /// caller has already reaped the drained generation. During shutdown this
    /// still runs queued work — so the engine is not left waiting — then closes
    /// the replacement's stdin so it exits.
    async fn complete_drain(&mut self) -> Result<(), ProxyError> {
        if self.shutting_down && self.backlog.pending.is_empty() {
            return Ok(());
        }
        self.throttle_restart().await;
        self.spawn_current().await?;
        let pending = std::mem::take(&mut self.backlog.pending);
        for message in pending {
            self.send_to_current(message).await?;
        }
        for id in self.backlog.held.mark_ready() {
            self.output
                .write_frame(&WorkerResponse::run_ready(id))
                .await?;
        }
        if self.shutting_down {
            if let Some(current) = self.current.as_ref() {
                current.close_stdin().await;
            }
        }
        Ok(())
    }

    async fn spawn_current(&mut self) -> Result<(), ProxyError> {
        let next = start_generation(
            self.next_gen_id,
            &self.command,
            &self.stderr_writer,
            &self.reader_link,
        )?;
        self.log_lifecycle(format!("started worker generation {}", self.next_gen_id))
            .await;
        self.current = Some(next);
        self.next_gen_id += 1;
        Ok(())
    }

    /// Rate-limits restarts so a crash loop (a worker that exits immediately) or a
    /// noisy file watch cannot spawn workers as fast as the CPU allows. After
    /// `RESTART_BURST` restarts within `RESTART_WINDOW`, each further restart waits
    /// `RESTART_BACKOFF` and logs a warning.
    async fn throttle_restart(&mut self) {
        let now = Instant::now();
        while self
            .restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            self.restarts.pop_front();
        }
        if self.restarts.len() >= RESTART_BURST {
            log_router_error(
                &self.stderr_writer,
                format!(
                    "worker-watcher: {} restarts within {RESTART_WINDOW:?}; backing off {RESTART_BACKOFF:?} before the next (possible crash loop or noisy watch)",
                    self.restarts.len(),
                ),
            )
            .await;
            tokio::time::sleep(RESTART_BACKOFF).await;
        }
        self.restarts.push_back(Instant::now());
    }

    async fn log_lifecycle(&mut self, message: String) {
        if self.debug {
            log_router_error(&self.stderr_writer, format!("worker-watcher: {message}")).await;
        }
    }

    async fn handle_shutdown_all(&mut self) -> Result<(), ProxyError> {
        if self.shutting_down {
            return Ok(());
        }
        self.shutting_down = true;
        // Stdin is closed, so no `resumeRun` can arrive any more.
        self.fail_held_runs().await?;
        // Stop new dispatch and let the live worker finish its in-flight jobs and
        // exit on its own: closing stdin signals EOF, and the run loop reaps it when
        // its stdout closes (see `handle_stdout_closed`). If a drain is in progress
        // it finishes normally, any queued work still runs on the replacement (which
        // is then closed too, see `complete_drain`), and `should_stop` ends the loop
        // once nothing remains. A worker that ignores stdin EOF is force-terminated
        // after `SHUTDOWN_GRACE` if idle, or `SHUTDOWN_GRACE` plus
        // `SHUTDOWN_OUTPUT_DRAIN` if it still has jobs in flight (see
        // `handle_shutdown_timeout`), so shutdown cannot hang.
        if let Some(current) = self.current.as_ref() {
            current.close_stdin().await;
        }
        self.schedule_event(SHUTDOWN_GRACE, RouterEvent::ShutdownTimeout);
        Ok(())
    }

    fn schedule_event(&self, delay: Duration, event: RouterEvent) {
        let events_tx = self.reader_link.events_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = events_tx.send(event).await;
        });
    }

    /// With nothing in flight there is no output left to wait for, so a
    /// worker that ignores stdin EOF is terminated at once. Otherwise the
    /// router asks the stdout reader to finish and keeps handling events,
    /// forwarding any terminal still queued behind this one, until the
    /// reader's `ShutdownForce` arrives. A reader that has already ended
    /// ignores the request; its terminal event is queued and ends the
    /// generation instead.
    async fn handle_shutdown_timeout(&mut self) -> Result<(), ProxyError> {
        if self.in_flight_len() == 0 {
            return self.force_shutdown().await;
        }
        let deadline = tokio::time::Instant::now() + SHUTDOWN_OUTPUT_DRAIN;
        self.reader_link.force_deadline.send_replace(Some(deadline));
        Ok(())
    }

    async fn handle_shutdown_force(&mut self, gen_id: u64) -> Result<(), ProxyError> {
        let mut live = self.current.iter().chain(self.draining.iter());
        if !live.any(|generation| generation.id() == gen_id) {
            // That generation already ended. If it has a replacement, the
            // replacement's own reader forces it at the same deadline.
            return Ok(());
        }
        self.force_shutdown().await
    }

    fn in_flight_len(&self) -> usize {
        self.current
            .iter()
            .chain(self.draining.iter())
            .map(Generation::in_flight_len)
            .sum()
    }

    async fn force_shutdown(&mut self) -> Result<(), ProxyError> {
        if let Some(current) = self.current.take() {
            log_router_error(
                &self.stderr_writer,
                format!(
                    "worker-watcher: generation {} did not exit within the {SHUTDOWN_GRACE:?} shutdown grace; force-terminating",
                    current.id()
                ),
            )
            .await;
            self.reap(current).await?;
        }
        if let Some(draining) = self.draining.take() {
            self.reap(draining).await?;
        }
        self.backlog.pending.clear();
        Ok(())
    }

    /// Held runs don't count: shutdown failed them all when it began.
    fn should_stop(&self) -> bool {
        self.shutting_down
            && self.current.is_none()
            && self.draining.is_none()
            && self.backlog.pending.is_empty()
    }

    async fn shutdown_remaining(&mut self) -> Result<(), ProxyError> {
        if let Some(current) = self.current.take() {
            current.shutdown().await?;
        }
        if let Some(draining) = self.draining.take() {
            draining.shutdown().await?;
        }
        Ok(())
    }
}

fn shared_stderr_writer() -> SharedWriter {
    std::sync::Arc::new(tokio::sync::Mutex::new(Box::new(stderr())))
}

/// Spawns generation `id` and the tasks that feed its stdout and stdin
/// failures into the router's event loop.
fn start_generation(
    id: u64,
    command: &[String],
    stderr_writer: &SharedWriter,
    link: &ReaderLink,
) -> Result<Generation, ProxyError> {
    let (mut generation, stdout_rx) =
        Generation::new(id, command.to_vec(), std::sync::Arc::clone(stderr_writer))?;
    let signals = StopSignals {
        force_deadline: link.force_deadline.subscribe(),
        stdin_failure: generation.take_stdin_failure(),
    };
    spawn_stdout_reader(
        id,
        stdout_rx,
        signals,
        link.events_tx.clone(),
        std::sync::Arc::clone(stderr_writer),
    );
    Ok(generation)
}

/// How long the stdout reader keeps receiving the delegate's output after a
/// stdin write failed. Anything the delegate wrote before the failure (say a
/// `done` for a job that finished) is normally already in the pipe and arrives
/// well within this. The deadline bounds only receiving from the delegate:
/// forwarding a received line to the router is never cut short, so a stalled
/// router can't turn a `done` the reader already holds into a lost line.
const STDIN_FAILURE_STDOUT_GRACE: Duration = Duration::from_millis(500);

/// Why a stdout reader has to stop before the delegate closes its stdout.
enum StopCause {
    /// The router is shutting down and its grace period ran out.
    Shutdown,
    /// Writing to the delegate's stdin failed with this error.
    StdinFailed(String),
}

/// Tells a stdout reader to stop receiving at `deadline`.
struct StopRequest {
    deadline: tokio::time::Instant,
    cause: StopCause,
}

/// How receiving ended after a [`StopRequest`].
enum StdoutEnd {
    /// The delegate closed its stdout before the deadline.
    Closed,
    /// The deadline passed and later output is discarded.
    Expired,
}

impl StopCause {
    /// The reader's last event, given how receiving ended.
    fn into_event(self, gen_id: u64, end: StdoutEnd) -> RouterEvent {
        match (self, end) {
            (Self::StdinFailed(error), _) => RouterEvent::StdinFailed(gen_id, error),
            (Self::Shutdown, StdoutEnd::Closed) => RouterEvent::StdoutClosed(gen_id),
            (Self::Shutdown, StdoutEnd::Expired) => RouterEvent::ShutdownForce(gen_id),
        }
    }

    /// Why receiving stopped, for the log. A replacement can start after the
    /// shutdown drain is over, so that text gives no time since the grace.
    fn describe(&self) -> String {
        match self {
            Self::Shutdown => {
                format!("because the {SHUTDOWN_OUTPUT_DRAIN:?} shutdown output drain is over")
            }
            Self::StdinFailed(_) => {
                format!("{STDIN_FAILURE_STDOUT_GRACE:?} after a stdin write failure")
            }
        }
    }
}

/// What can make a stdout reader stop early.
struct StopSignals {
    /// See [`ReaderLink::force_deadline`].
    force_deadline: watch::Receiver<Option<tokio::time::Instant>>,
    stdin_failure: Option<oneshot::Receiver<StdinFailure>>,
}

/// Resolves once the reader has to stop. A pending shutdown wins over a stdin
/// failure: the failure's own deadline could otherwise fall after the
/// shutdown's and hold the forced shutdown back.
async fn next_stop_request(signals: &mut StopSignals) -> StopRequest {
    tokio::select! {
        biased;
        deadline = wait_for_force_deadline(&mut signals.force_deadline) => StopRequest {
            deadline,
            cause: StopCause::Shutdown,
        },
        failure = wait_for_stdin_failure(&mut signals.stdin_failure) => StopRequest {
            deadline: failure.at + STDIN_FAILURE_STDOUT_GRACE,
            cause: StopCause::StdinFailed(failure.error),
        },
    }
}

/// Forwards one generation's stdout lines to the router as events, then
/// reports how the generation ended.
///
/// A stdin write failure and the forced shutdown are reported from this task,
/// not a separate one, so they can't overtake responses the delegate wrote
/// before them. After either [`StopRequest`] the reader keeps receiving until
/// the request's deadline (see [`forward_stdout`]), then closes the stdout
/// receiver and forwards only the lines already buffered in it before sending
/// `StdinFailed` or `ShutdownForce`. Closing the receiver means the
/// delegate's own stdout task can't stay parked on a full channel while the
/// router shuts the generation down.
fn spawn_stdout_reader(
    gen_id: u64,
    mut rx: mpsc::Receiver<String>,
    mut signals: StopSignals,
    events_tx: mpsc::Sender<RouterEvent>,
    stderr_writer: SharedWriter,
) {
    tokio::spawn(async move {
        let ending = loop {
            // Check the stop signals first: a delegate that never stops
            // writing keeps `rx` ready, and polling it first would starve
            // them. Ordering is kept by `forward_stdout`, which forwards what
            // the delegate already wrote before the reader reports its end.
            tokio::select! {
                biased;
                request = next_stop_request(&mut signals) => {
                    let Some(end) = forward_stdout(gen_id, &request, &mut rx, &events_tx, &stderr_writer).await else {
                        return;
                    };
                    break request.cause.into_event(gen_id, end);
                }
                line = rx.recv() => match line {
                    Some(line) => {
                        if !forward_stdout_line(gen_id, &line, &events_tx, &stderr_writer).await {
                            return;
                        }
                    }
                    None => break RouterEvent::StdoutClosed(gen_id),
                },
            }
        };
        let _ = events_tx.send(ending).await;
    });
}

/// Resolves with the forced shutdown's deadline once the router has set one.
/// Waits forever if the router goes away without setting it.
async fn wait_for_force_deadline(
    force_deadline: &mut watch::Receiver<Option<tokio::time::Instant>>,
) -> tokio::time::Instant {
    let deadline = force_deadline
        .wait_for(Option::is_some)
        .await
        .ok()
        .and_then(|deadline| *deadline);
    match deadline {
        Some(deadline) => deadline,
        None => std::future::pending().await,
    }
}

/// Resolves with the stdin writer's error. Waits forever once the writer
/// stopped cleanly.
async fn wait_for_stdin_failure(
    failure: &mut Option<oneshot::Receiver<StdinFailure>>,
) -> StdinFailure {
    if let Some(receiver) = failure.as_mut() {
        let result = receiver.await;
        *failure = None;
        if let Ok(failure) = result {
            return failure;
        }
    }
    std::future::pending().await
}

/// One receive from a generation's stdout while a stop request's deadline runs.
enum GraceReceive {
    Line(String),
    Closed,
    Expired,
}

/// Receives the next stdout line unless `deadline` has passed. The deadline is
/// checked before receiving, so a delegate that keeps the channel ready can't
/// extend it.
async fn receive_stdout_before(
    rx: &mut mpsc::Receiver<String>,
    deadline: tokio::time::Instant,
) -> GraceReceive {
    if tokio::time::Instant::now() >= deadline {
        return GraceReceive::Expired;
    }
    match tokio::time::timeout_at(deadline, rx.recv()).await {
        Ok(Some(line)) => GraceReceive::Line(line),
        Ok(None) => GraceReceive::Closed,
        Err(_) => GraceReceive::Expired,
    }
}

/// Forwards stdout after a stop request. Receiving stops at the request's
/// deadline, which counts from the stdin failure or the end of the shutdown
/// grace (not from when this reader noticed it, which can be later when it was
/// busy forwarding); forwarding a line that was already received has no
/// deadline. When receiving stops early, the lines already buffered in the
/// channel are forwarded too (see [`forward_buffered_stdout`]). Returns `None`
/// once the router has stopped listening.
async fn forward_stdout(
    gen_id: u64,
    request: &StopRequest,
    rx: &mut mpsc::Receiver<String>,
    events_tx: &mpsc::Sender<RouterEvent>,
    stderr_writer: &SharedWriter,
) -> Option<StdoutEnd> {
    loop {
        let line = match receive_stdout_before(rx, request.deadline).await {
            GraceReceive::Line(line) => line,
            GraceReceive::Closed => return Some(StdoutEnd::Closed),
            GraceReceive::Expired => break,
        };
        if !forward_stdout_line(gen_id, &line, events_tx, stderr_writer).await {
            return None;
        }
    }
    forward_buffered_stdout(gen_id, &request.cause, rx, events_tx, stderr_writer)
        .await
        .then_some(StdoutEnd::Expired)
}

/// Closes the stdout receiver, forwards the lines already buffered in it and
/// logs that anything the delegate writes after this is discarded. Returns
/// false once the router has stopped listening.
async fn forward_buffered_stdout(
    gen_id: u64,
    cause: &StopCause,
    rx: &mut mpsc::Receiver<String>,
    events_tx: &mpsc::Sender<RouterEvent>,
    stderr_writer: &SharedWriter,
) -> bool {
    rx.close();
    let mut forwarded = 0_usize;
    while let Some(line) = rx.recv().await {
        if !forward_stdout_line(gen_id, &line, events_tx, stderr_writer).await {
            return false;
        }
        forwarded += 1;
    }
    log_router_error(
        stderr_writer,
        format!(
            "router stopped reading generation {gen_id} stdout {}; forwarded {forwarded} buffered lines, later output is discarded",
            cause.describe()
        ),
    )
    .await;
    true
}

/// Returns false once the router has stopped listening.
async fn forward_stdout_line(
    gen_id: u64,
    line: &str,
    events_tx: &mpsc::Sender<RouterEvent>,
    stderr_writer: &SharedWriter,
) -> bool {
    match serde_json::from_str::<WorkerResponse>(line) {
        Ok(response) => events_tx
            .send(RouterEvent::Response(gen_id, response))
            .await
            .is_ok(),
        Err(error) => {
            log_router_error(
                stderr_writer,
                format!(
                    "router failed to parse generation {gen_id} stdout line as worker response: {error}"
                ),
            )
            .await;
            true
        }
    }
}

async fn log_router_error(stderr_writer: &SharedWriter, message: String) {
    let mut stderr = stderr_writer.lock().await;
    let _ = stderr.write_all(message.as_bytes()).await;
    let _ = stderr.write_all(b"\n").await;
    let _ = stderr.flush().await;
}

/// Why a generation stopped before the router asked it to.
enum GenerationEnd {
    StdoutClosed,
    StdinFailed(String),
}

/// Logs why a generation ended. `log_stdout_close` is false where a clean
/// exit is expected and not worth reporting.
async fn log_generation_end(
    generation: &Generation,
    end: &GenerationEnd,
    log_stdout_close: bool,
    stderr_writer: &SharedWriter,
) {
    let message = match end {
        GenerationEnd::StdoutClosed if !log_stdout_close => return,
        GenerationEnd::StdoutClosed => {
            let exit = generation
                .exit_status()
                .await
                .map(|status| status.to_string())
                .unwrap_or_else(|| "<unknown>".to_owned());
            format!(
                "delegate exited: command={:?}, exit={exit}",
                generation.command()
            )
        }
        GenerationEnd::StdinFailed(error) => format!(
            "router failed to write to delegate stdin, terminating it: command={:?}, generation={}, error={error}",
            generation.command(),
            generation.id()
        ),
    };
    log_router_error(stderr_writer, message).await;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use luchta_worker::{
        LogStream, ResolveDecision, ResolveMode, ResolveResult, ResolveTask, RunSubtask,
        WorkerRequest,
    };
    use tokio::io::{duplex, AsyncBufReadExt, AsyncReadExt, BufReader, DuplexStream};

    use super::*;

    fn run_message(id: &str, command: &str) -> WorkerMessage {
        WorkerMessage::Run(WorkerRequest::new(id, command))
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

    fn read_lines_task(reader: DuplexStream) -> tokio::task::JoinHandle<Vec<String>> {
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            let mut out = Vec::new();
            while let Some(line) = lines.next_line().await.expect("read line") {
                out.push(line);
            }
            out
        })
    }

    fn loopback_delegate_command() -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"while IFS= read -r line; do
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
    case $line in
        *'"type":"run"'*)
            printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
            ;;
        *)
            printf '{"type":"resolved","id":"%s","result":{"decision":"accept"}}\n' "$id"
            ;;
    esac
done
"#
            .to_owned(),
        ]
    }

    fn delayed_loopback_delegate_command() -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"while IFS= read -r line; do
    id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
    cmd=$(printf '%s\n' "$line" | sed -n 's/.*"command":"\([^"]*\)".*/\1/p')
    case $cmd in
        slow*)
            sleep 0.2
            ;;
        *)
            ;;
    esac
    case $line in
        *'"type":"run"'*)
            printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
            ;;
        *)
            printf '{"type":"resolved","id":"%s","result":{"decision":"accept"}}\n' "$id"
            ;;
    esac
done
"#
            .to_owned(),
        ]
    }

    fn crash_delegate_command() -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"IFS= read -r _line
exit 1
"#
            .to_owned(),
        ]
    }

    async fn collect_json_lines(
        reader_task: tokio::task::JoinHandle<Vec<String>>,
    ) -> Vec<WorkerResponse> {
        reader_task
            .await
            .expect("reader task joins")
            .into_iter()
            .map(|line| serde_json::from_str(&line).expect("json response"))
            .collect()
    }

    async fn spawn_router(
        command: Vec<String>,
    ) -> (
        mpsc::Sender<RouterEvent>,
        tokio::task::JoinHandle<Result<(), ProxyError>>,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let (writer, reader) = duplex(16 * 1024);
        let reader_task = read_lines_task(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let router = MessageRouter::new(command, events_tx.clone(), Box::new(writer))
            .await
            .expect("create router");
        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        (events_tx, router_task, reader_task)
    }

    async fn finish_router(
        events_tx: mpsc::Sender<RouterEvent>,
        router_task: tokio::task::JoinHandle<Result<(), ProxyError>>,
        reader_task: tokio::task::JoinHandle<Vec<String>>,
    ) -> Vec<WorkerResponse> {
        events_tx
            .send(RouterEvent::ShutdownAll)
            .await
            .expect("send shutdown");
        drop(events_tx);
        finish_router_without_shutdown(router_task, reader_task).await
    }

    async fn finish_router_without_shutdown(
        router_task: tokio::task::JoinHandle<Result<(), ProxyError>>,
        reader_task: tokio::task::JoinHandle<Vec<String>>,
    ) -> Vec<WorkerResponse> {
        tokio::time::timeout(Duration::from_secs(3), router_task)
            .await
            .expect("router should finish")
            .expect("router join")
            .expect("router ok");
        collect_json_lines(reader_task).await
    }

    async fn run_loopback_router(message: WorkerMessage) -> Vec<WorkerResponse> {
        let (events_tx, router_task, reader_task) = spawn_router(loopback_delegate_command()).await;
        events_tx
            .send(RouterEvent::Inbound(message))
            .await
            .expect("send inbound");
        finish_router(events_tx, router_task, reader_task).await
    }

    #[tokio::test]
    async fn inbound_routes_to_current_generation() {
        let output = run_loopback_router(run_message("job-1", "build")).await;
        assert!(output.contains(&WorkerResponse::done("job-1", 0)));
    }

    #[tokio::test]
    async fn response_is_forwarded_to_stdout_verbatim() {
        let output = run_loopback_router(resolve_message("resolve-1")).await;
        assert!(output.contains(&WorkerResponse::resolved(
            "resolve-1",
            ResolveResult::accept()
        )));
    }

    #[tokio::test]
    async fn restart_queues_new_work_until_old_worker_drains() {
        let (events_tx, router_task, reader_task) =
            spawn_router(delayed_loopback_delegate_command()).await;

        events_tx
            .send(RouterEvent::Inbound(run_message("old", "slow-build")))
            .await
            .expect("send slow inbound");
        events_tx
            .send(RouterEvent::FileChanged)
            .await
            .expect("send file change");
        events_tx
            .send(RouterEvent::Inbound(run_message("new", "build")))
            .await
            .expect("send new inbound");

        let output = finish_router(events_tx, router_task, reader_task).await;
        // Single-worker model: the old worker keeps running its in-flight job to
        // completion (no spurious failure), while new work is queued during the
        // drain and then runs on the fresh worker once the old one has finished.
        assert!(output.contains(&WorkerResponse::done("old", 0)));
        assert!(output.contains(&WorkerResponse::done("new", 0)));
    }

    #[tokio::test]
    async fn repeated_file_changes_keep_routing_and_do_not_wedge() {
        // Regression test for the generation leak: before the single-worker fix,
        // each FileChanged spawned a new generation and left the old one draining
        // forever. Here many changes must still leave exactly one working worker
        // that routes new work to completion.
        let (events_tx, router_task, reader_task) = spawn_router(loopback_delegate_command()).await;

        for _ in 0..5 {
            events_tx
                .send(RouterEvent::FileChanged)
                .await
                .expect("send file change");
        }
        events_tx
            .send(RouterEvent::Inbound(run_message("after", "build")))
            .await
            .expect("send inbound after rotations");

        let output = finish_router(events_tx, router_task, reader_task).await;
        assert!(output.contains(&WorkerResponse::done("after", 0)));
    }

    #[tokio::test]
    async fn shutdown_force_terminates_worker_that_ignores_stdin_eof() {
        // A delegate that never exits on stdin EOF must not hang shutdown: after the
        // grace period the run loop force-terminates it and stops.
        let (events_tx, router_task, reader_task) =
            spawn_router(vec!["sleep".to_owned(), "30".to_owned()]).await;

        events_tx
            .send(RouterEvent::ShutdownAll)
            .await
            .expect("send shutdown");
        drop(events_tx);

        tokio::time::timeout(SHUTDOWN_GRACE + Duration::from_secs(3), router_task)
            .await
            .expect("router shuts down within the grace period plus margin")
            .expect("router join")
            .expect("router ok");
        let output = collect_json_lines(reader_task).await;
        assert!(output.is_empty(), "no responses expected, got {output:?}");
    }

    #[tokio::test]
    async fn crash_synthesizes_terminal_done_for_outstanding_id() {
        let (events_tx, router_task, reader_task) = spawn_router(crash_delegate_command()).await;

        events_tx
            .send(RouterEvent::Inbound(run_message("crash-id", "build")))
            .await
            .expect("send inbound");

        let output = finish_router(events_tx, router_task, reader_task).await;
        assert!(output.contains(&WorkerResponse::done("crash-id", 1)));
    }

    #[tokio::test]
    async fn send_failure_synthesizes_terminal_done_for_inbound_id() {
        let output = run_failed_send_router(run_message("send-fail", "build")).await;
        assert!(output.contains(&WorkerResponse::done("send-fail", 1)));
    }

    #[tokio::test]
    async fn resolve_send_failure_synthesizes_rejected_resolved_response() {
        let output = run_failed_send_router(resolve_message("resolve-fail")).await;
        assert!(output.iter().any(|response| {
            matches!(
                response,
                WorkerResponse::Resolved { id, result }
                    if id == "resolve-fail"
                        && matches!(
                            result.decision,
                            ResolveDecision::Reject { ref message }
                                if message == "worker restarted before resolve completed"
                        )
            )
        }));
    }

    async fn run_failed_send_router(message: WorkerMessage) -> Vec<WorkerResponse> {
        let (writer, reader) = duplex(16 * 1024);
        let reader_task = read_lines_task(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(
            loopback_delegate_command(),
            events_tx.clone(),
            Box::new(writer),
        )
        .await
        .expect("create router");

        let current = router.current.as_mut().expect("current generation");
        current.close_stdin().await;

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        events_tx
            .send(RouterEvent::Inbound(message))
            .await
            .expect("send inbound");
        finish_router(events_tx, router_task, reader_task).await
    }

    fn parent_run_message(id: &str) -> WorkerMessage {
        WorkerMessage::Run(WorkerRequest::new(id, "build").with_subtasks(true))
    }

    /// A grant whose token is derived from its weight, so tests can rebuild it.
    fn test_grant(id: &str, key: &str, weight: u32) -> RunSubtask {
        RunSubtask::new(id, key, weight, 100 + u64::from(weight))
    }

    fn grant_message(id: &str, key: &str, weight: u32) -> WorkerMessage {
        WorkerMessage::RunSubtask(test_grant(id, key, weight))
    }

    fn position(output: &[WorkerResponse], expected: &WorkerResponse) -> usize {
        output
            .iter()
            .position(|response| response == expected)
            .unwrap_or_else(|| panic!("missing {expected:?} in {output:?}"))
    }

    fn done_codes_for(output: &[WorkerResponse], wanted: &str) -> Vec<i32> {
        output
            .iter()
            .filter_map(|response| match response {
                WorkerResponse::Done { id, exit_code, .. } if id == wanted => Some(*exit_code),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn subtask_offer_is_clamped_to_this_build_before_forwarding() {
        let (events_tx, router_task, reader_task) =
            spawn_router(luchta_test_support::subtasks::offer_echo_delegate_command()).await;
        for (id, offer) in [("future", Some(7)), ("zero", Some(0)), ("current", Some(1))] {
            let mut request = WorkerRequest::new(id, "build");
            request.subtasks = offer;
            events_tx
                .send(RouterEvent::Inbound(WorkerMessage::Run(request)))
                .await
                .expect("send inbound");
        }
        let output = finish_router(events_tx, router_task, reader_task).await;
        // The delegate exits with the offer it received, 0 for none.
        let version = i32::try_from(luchta_worker::SUBTASK_PROTOCOL_VERSION).expect("small");
        assert_eq!(done_codes_for(&output, "future"), [version], "{output:?}");
        assert_eq!(done_codes_for(&output, "zero"), [0], "{output:?}");
        assert_eq!(done_codes_for(&output, "current"), [1], "{output:?}");
    }

    #[tokio::test]
    async fn draining_generation_receives_subtask_grant_while_new_work_waits() {
        let (events_tx, router_task, reader_task) =
            spawn_router(luchta_test_support::subtasks::subtask_delegate_command()).await;

        for event in [
            RouterEvent::Inbound(parent_run_message("old")),
            RouterEvent::FileChanged,
            RouterEvent::Inbound(run_message("new", "build")),
            RouterEvent::Inbound(grant_message("old", "a", 1)),
            RouterEvent::Inbound(grant_message("old", "b", 2)),
        ] {
            events_tx.send(event).await.expect("send event");
        }

        let output = finish_router(events_tx, router_task, reader_task).await;
        // The grants must reach the draining worker that owns `old`: if either
        // went to the replacement, `old` would never finish, the drain would
        // never complete and `new` would stay pending.
        let old_done = position(&output, &WorkerResponse::done("old", 0));
        let new_done = position(&output, &WorkerResponse::done("new", 0));
        assert!(old_done < new_done, "{output:?}");
        // Each grant token survives the round trip through the watcher.
        let done_a = WorkerResponse::subtask_done(&test_grant("old", "a", 1));
        let done_b = WorkerResponse::subtask_done(&test_grant("old", "b", 2));
        assert!(output.contains(&done_a), "{output:?}");
        assert!(output.contains(&done_b), "{output:?}");
        assert_eq!(done_codes_for(&output, "old"), [0], "{output:?}");
    }

    #[tokio::test]
    async fn draining_generation_receives_resume_run_while_new_work_waits() {
        let (events_tx, router_task, reader_task) =
            spawn_router(luchta_test_support::subtasks::subtask_delegate_command()).await;
        let held = |id: &str| {
            let command = luchta_test_support::subtasks::HELD_COMMAND;
            WorkerMessage::Run(WorkerRequest::new(id, command).with_subtasks(true))
        };
        let resume = |id: &str| WorkerMessage::ResumeRun { id: id.to_owned() };

        for event in [
            RouterEvent::Inbound(held("old")),
            RouterEvent::FileChanged,
            RouterEvent::Inbound(run_message("new", "build")),
            // No generation runs this one, so it is dropped.
            RouterEvent::Inbound(resume("stranger")),
            RouterEvent::Inbound(resume("old")),
        ] {
            events_tx.send(event).await.expect("send event");
        }

        let output = finish_router(events_tx, router_task, reader_task).await;
        // As with grants: sent to the replacement or queued, the resume would
        // leave `old` in flight and `new` pending.
        assert_eq!(
            output,
            [
                WorkerResponse::run_held("old"),
                WorkerResponse::run_ready("old"),
                WorkerResponse::done("old", 0),
                WorkerResponse::done("new", 0),
            ]
        );
    }

    /// The draining worker can't take the grant, and it keeps stdout open, so
    /// no stdout-closed event will end the drain. Failing the grant must
    /// finish the drain itself, or the queued `new` job never starts.
    #[tokio::test]
    async fn failed_subtask_grant_write_fails_parent_and_spares_pending_work() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("first-generation-started");
        let new_done = serde_json::to_string(&WorkerResponse::done("new", 0)).expect("json");
        // First generation: take the run, close stdin, hold stdout open.
        // Later generations: answer every request with `done(new, 0)`.
        let command = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"if [ -e "$1" ]; then
  while IFS= read -r _line; do printf '%s\n' "$2"; done
  exit 0
fi
IFS= read -r _line || exit 0
exec 0<&-
touch "$1"
exec sleep 30
"#
            .to_owned(),
            "sh".to_owned(),
            marker.display().to_string(),
            new_done,
        ];
        let (writer, reader) = duplex(16 * 1024);
        let reader_task = read_lines_task(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(command, events_tx.clone(), Box::new(writer))
            .await
            .expect("create router");

        router
            .handle_event(RouterEvent::Inbound(parent_run_message("old")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;
        for event in [
            RouterEvent::FileChanged,
            RouterEvent::Inbound(run_message("new", "build")),
        ] {
            router.handle_event(event).await.expect("handle event");
        }
        router
            .draining
            .as_ref()
            .expect("old generation drains while `old` is in flight")
            .close_stdin()
            .await;
        router
            .handle_event(RouterEvent::Inbound(grant_message("old", "a", 1)))
            .await
            .expect("failed grant write is handled, not propagated");
        assert!(
            router.draining.is_none(),
            "failing the last in-flight job must finish the drain"
        );

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let output = finish_router(events_tx, router_task, reader_task).await;
        assert_eq!(done_codes_for(&output, "old"), [1], "{output:?}");
        assert_eq!(done_codes_for(&output, "new"), [0], "{output:?}");
    }

    /// A delegate that reads one line, closes its stdin, touches `marker`
    /// and then keeps stdout open without answering. Any later write to it
    /// fails in the pipe writer, after `send_line` has already reported
    /// success. A fresh instance that sees stdin EOF exits at once.
    fn stdin_closing_delegate_command(marker: &std::path::Path) -> Vec<String> {
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            r#"IFS= read -r _line || exit 0
exec 0<&-
touch "$1"
exec sleep 30
"#
            .to_owned(),
            "sh".to_owned(),
            marker.display().to_string(),
        ]
    }

    /// Streams router output lines so a test can see responses while the
    /// router is still running.
    fn stream_lines(reader: DuplexStream) -> mpsc::UnboundedReceiver<WorkerResponse> {
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let response = serde_json::from_str(&line).expect("json response");
                if tx.send(response).is_err() {
                    return;
                }
            }
        });
        rx
    }

    async fn next_response(rx: &mut mpsc::UnboundedReceiver<WorkerResponse>) -> WorkerResponse {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("router answers within 5s")
            .expect("router output open")
    }

    async fn wait_for_file(path: &std::path::Path) {
        for _ in 0..500 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{} never appeared", path.display());
    }

    async fn drain_remaining(
        events_tx: mpsc::Sender<RouterEvent>,
        router_task: tokio::task::JoinHandle<Result<(), ProxyError>>,
        mut rx: mpsc::UnboundedReceiver<WorkerResponse>,
    ) -> Vec<WorkerResponse> {
        events_tx
            .send(RouterEvent::ShutdownAll)
            .await
            .expect("send shutdown");
        drop(events_tx);
        tokio::time::timeout(
            SHUTDOWN_GRACE + SHUTDOWN_OUTPUT_DRAIN + Duration::from_secs(3),
            router_task,
        )
        .await
        .expect("router should finish")
        .expect("router join")
        .expect("router ok");
        let mut rest = Vec::new();
        while let Some(response) = rx.recv().await {
            rest.push(response);
        }
        rest
    }

    /// The grant's `send_line` fails immediately (stdin channel closed) while
    /// the delegate still holds stdout open, so no stdout-closed event can
    /// rescue the parent: the router itself must fail it, exactly once, and
    /// stop tracking it.
    #[tokio::test]
    async fn rejected_grant_write_fails_parent_while_delegate_stdout_stays_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("stdin-closed");
        let (writer, reader) = duplex(16 * 1024);
        let mut output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(
            stdin_closing_delegate_command(&marker),
            events_tx.clone(),
            Box::new(writer),
        )
        .await
        .expect("create router");

        router
            .handle_event(RouterEvent::Inbound(parent_run_message("p")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;
        let current = router.current.as_ref().expect("current generation");
        current.close_stdin().await;
        router
            .handle_event(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("failed grant write is handled, not propagated");

        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("p", 1)
        );
        assert!(!router.current.as_ref().unwrap().owns_run("p"));

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(done_codes_for(&rest, "p").is_empty(), "{rest:?}");
    }

    /// An earlier write already failed, so the grant's `send_line` is
    /// rejected, but the delegate wrote `done(p, 0)` before that. The parent
    /// keeps the delegate's own `done`: the router leaves it to the
    /// generation's `StdinFailed`, which comes after the delegate's output,
    /// instead of failing it first and dropping that `done` as a late reply.
    #[tokio::test]
    async fn rejected_grant_after_write_failure_keeps_delegate_done() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("stdin-closed");
        let command = stdin_closing_script_command(
            &marker,
            "touch \"$1\"\nprintf '%s\\n' \"$3\"\nexec sleep 30",
        );
        let (writer, reader) = duplex(16 * 1024);
        let mut output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(command, events_tx.clone(), Box::new(writer))
            .await
            .expect("create router");
        router
            .handle_event(RouterEvent::Inbound(parent_run_message("p")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;

        // Queue lines until the stdin writer has failed on one and stops
        // accepting more.
        let current = router.current.as_ref().expect("current generation");
        let mut rejected = None;
        for _ in 0..500 {
            if let Err(error) = current.send_continuation(&grant_message("p", "x", 1)) {
                rejected = Some(error);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            matches!(rejected, Some(ProxyError::StdinWriterFailed)),
            "{rejected:?}"
        );
        router
            .handle_event(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("rejected grant is handled, not propagated");
        assert!(
            router.current.as_ref().unwrap().owns_run("p"),
            "p stays in flight until the generation ends"
        );

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("p", 0)
        );
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(done_codes_for(&rest, "p").is_empty(), "{rest:?}");
    }

    /// Starts a router whose delegate reads the run, touches a marker and
    /// then runs `script` (`$2` = `done(p, 0)`), sends it the parent run `p`, waits for the marker, then
    /// shuts the router down and sends `p` a grant that can't be written
    /// because shutdown closed the delegate's stdin.
    async fn grant_after_shutdown(script: &str) -> GrantAfterShutdown {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("marker");
        let done = serde_json::to_string(&WorkerResponse::done("p", 0)).expect("done json");
        let command = vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("IFS= read -r _line || exit 0\ntouch \"$1\"\n{script}\n"),
            "sh".to_owned(),
            marker.display().to_string(),
            done,
        ];
        let (writer, reader) = duplex(16 * 1024);
        let output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(command, events_tx.clone(), Box::new(writer))
            .await
            .expect("create router");
        router
            .handle_event(RouterEvent::Inbound(parent_run_message("p")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;
        let shutdown_at = tokio::time::Instant::now();
        router
            .handle_event(RouterEvent::ShutdownAll)
            .await
            .expect("handle shutdown");
        router
            .handle_event(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("rejected grant is handled, not propagated");
        assert!(
            router.current.as_ref().unwrap().owns_run("p"),
            "p stays in flight until the generation ends"
        );
        GrantAfterShutdown {
            _dir: dir,
            router,
            output,
            events_tx,
            events_rx,
            shutdown_at,
        }
    }

    struct GrantAfterShutdown {
        _dir: tempfile::TempDir,
        router: MessageRouter,
        output: mpsc::UnboundedReceiver<WorkerResponse>,
        events_tx: mpsc::Sender<RouterEvent>,
        events_rx: mpsc::Receiver<RouterEvent>,
        /// Taken just before `ShutdownAll`, so before the timeout was armed.
        shutdown_at: tokio::time::Instant,
    }

    /// During shutdown a grant can't be written because shutdown closed the
    /// delegate's stdin. The delegate answers the EOF with its own
    /// `done(p, 0)`; that is the parent's only terminal, not a `done(1)`
    /// the router made up first.
    #[tokio::test]
    async fn grant_rejected_during_shutdown_keeps_delegate_done() {
        let GrantAfterShutdown {
            _dir,
            router,
            output,
            events_tx,
            events_rx,
            ..
        } = grant_after_shutdown("cat >/dev/null\nprintf '%s\\n' \"$2\"").await;
        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let all = drain_remaining(events_tx, router_task, output).await;
        assert_eq!(done_codes_for(&all, "p"), [0], "{all:?}");
    }

    /// Like `grant_rejected_during_shutdown_keeps_delegate_done`, but the
    /// delegate ignores stdin EOF and never answers. The parent ends with
    /// exactly one `done(p, 1)`, when the shutdown grace and the output
    /// drain that follows it for a busy worker have both run out, not before.
    #[tokio::test]
    async fn grant_rejected_during_shutdown_fails_silent_parent_at_timeout() {
        let GrantAfterShutdown {
            _dir,
            router,
            mut output,
            events_tx,
            events_rx,
            shutdown_at,
        } = grant_after_shutdown("exec sleep 30").await;
        // Real time until here: the delegate had to start. From now on only
        // the router's timers matter.
        tokio::time::pause();
        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("p", 1)
        );
        assert!(
            shutdown_at.elapsed() >= SHUTDOWN_GRACE + SHUTDOWN_OUTPUT_DRAIN,
            "p failed after {:?}, before the shutdown grace and output drain ran out",
            shutdown_at.elapsed()
        );
        // Terminating the delegate waits on a real process; auto-advancing
        // time would expire `drain_remaining`'s timeout first.
        tokio::time::resume();
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(done_codes_for(&rest, "p").is_empty(), "{rest:?}");
    }

    /// The grant is accepted into the stdin queue, then the pipe write fails
    /// because the delegate closed its stdin. The delegate keeps stdout open
    /// and never answers, so only the writer's failure report can end the
    /// parent, with exactly one `done(1)`.
    #[tokio::test]
    async fn failed_grant_pipe_write_fails_parent_while_delegate_stdout_stays_open() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("stdin-closed");
        let (writer, reader) = duplex(16 * 1024);
        let mut output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(
            stdin_closing_delegate_command(&marker),
            events_tx.clone(),
            Box::new(writer),
        )
        .await
        .expect("create router");
        router
            .handle_event(RouterEvent::Inbound(parent_run_message("p")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        events_tx
            .send(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("send grant");

        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("p", 1)
        );
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(done_codes_for(&rest, "p").is_empty(), "{rest:?}");
    }

    /// Like `stdin_closing_delegate_command`, but after closing stdin the
    /// delegate runs `body` with `$1` = marker, `$2` = a `log` line for `p`
    /// and `$3` = `done(p, 0)`.
    fn stdin_closing_script_command(marker: &std::path::Path, body: &str) -> Vec<String> {
        let log = serde_json::to_string(&WorkerResponse::log("p", LogStream::Stdout, "noise"))
            .expect("log json");
        let done = serde_json::to_string(&WorkerResponse::done("p", 0)).expect("done json");
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            format!("IFS= read -r _line || exit 0\nexec 0<&-\n{body}\n"),
            "sh".to_owned(),
            marker.display().to_string(),
            log,
            done,
        ]
    }

    struct ScriptedParent {
        _dir: tempfile::TempDir,
        router: MessageRouter,
        output: mpsc::UnboundedReceiver<WorkerResponse>,
        events_tx: mpsc::Sender<RouterEvent>,
        events_rx: mpsc::Receiver<RouterEvent>,
        /// Everything the router and the delegate wrote to stderr so far.
        stderr: std::sync::Arc<std::sync::Mutex<String>>,
    }

    /// A stderr writer whose lines are collected as they arrive, so a test
    /// can check them while the router still runs.
    fn collected_stderr() -> (SharedWriter, std::sync::Arc<std::sync::Mutex<String>>) {
        let (writer, reader) = duplex(64 * 1024);
        let text = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let collected = std::sync::Arc::clone(&text);
        tokio::spawn(async move {
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let mut text = collected.lock().expect("stderr text");
                text.push_str(&line);
                text.push('\n');
            }
        });
        let writer: SharedWriter = std::sync::Arc::new(tokio::sync::Mutex::new(Box::new(writer)));
        (writer, text)
    }

    /// Waits up to 5s for `needle` to show up in `stderr`.
    async fn wait_for_stderr(stderr: &std::sync::Mutex<String>, needle: &str) {
        for _ in 0..500 {
            if stderr.lock().expect("stderr text").contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!(
            "stderr never contained {needle:?}: {:?}",
            stderr.lock().expect("stderr text")
        );
    }

    /// Starts a router over `stdin_closing_script_command(marker, body)`,
    /// sends it the parent run `p` and waits until `body` touches the marker.
    /// The router's event channel holds `capacity` events; `filler` of them
    /// are taken by placeholder `FileChanged` events before the run is sent,
    /// so the channel can start out full.
    async fn start_scripted_parent(body: &str, capacity: usize, filler: usize) -> ScriptedParent {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("marker");
        let (writer, reader) = duplex(16 * 1024);
        let output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(capacity);
        for _ in 0..filler {
            events_tx
                .try_send(RouterEvent::FileChanged)
                .expect("event channel has room for filler");
        }
        let (stderr_writer, stderr) = collected_stderr();
        let mut router = MessageRouter::with_router_stderr(
            stdin_closing_script_command(&marker, body),
            events_tx.clone(),
            Box::new(writer),
            stderr_writer,
        )
        .await
        .expect("create router");
        router
            .handle_event(RouterEvent::Inbound(parent_run_message("p")))
            .await
            .expect("handle run");
        wait_for_file(&marker).await;
        ScriptedParent {
            _dir: dir,
            router,
            output,
            events_tx,
            events_rx,
            stderr,
        }
    }

    /// Skips `p`'s log lines and returns its terminal `done`. The overall
    /// deadline matters when the delegate floods: each line arrives quickly,
    /// so a per-line timeout alone would never fire.
    async fn next_done_for_p(rx: &mut mpsc::UnboundedReceiver<WorkerResponse>) -> WorkerResponse {
        let find = async {
            loop {
                let response = next_response(rx).await;
                if !done_codes_for(std::slice::from_ref(&response), "p").is_empty() {
                    return response;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(10), find)
            .await
            .expect("done for p within 10s")
    }

    /// The delegate floods stdout after its stdin closes. Failing the parent
    /// must not wait on a stdout reader that is parked on a full event
    /// channel the router itself has to drain.
    #[tokio::test]
    async fn failed_grant_write_finishes_while_delegate_floods_stdout() {
        let ScriptedParent {
            _dir,
            router,
            mut output,
            events_tx,
            events_rx,
            ..
        } = start_scripted_parent(
            r#"touch "$1"
exec yes "$2""#,
            128,
            0,
        )
        .await;

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        events_tx
            .send(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("send grant");

        assert_eq!(
            next_done_for_p(&mut output).await,
            WorkerResponse::done("p", 1)
        );
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(done_codes_for(&rest, "p").is_empty(), "{rest:?}");
    }

    /// Which event a stdout reader produced, for asserting their order.
    #[derive(Debug, PartialEq)]
    enum Seen {
        Response(WorkerResponse),
        StdinFailed,
        StdoutClosed,
        ShutdownForce(u64),
        Other,
    }

    fn seen(event: &RouterEvent) -> Seen {
        match event {
            RouterEvent::Response(_, response) => Seen::Response(response.clone()),
            RouterEvent::StdinFailed(..) => Seen::StdinFailed,
            RouterEvent::StdoutClosed(_) => Seen::StdoutClosed,
            RouterEvent::ShutdownForce(gen_id) => Seen::ShutdownForce(*gen_id),
            _ => Seen::Other,
        }
    }

    /// Longer than the reader's post-failure deadline, so a stall this long
    /// expires it.
    const ROUTER_STALL: Duration = Duration::from_millis(700);

    /// The delegate writes two log lines and `done(p, 0)`, then the grant
    /// write fails because it closed its stdin. The router's event channel
    /// stays full for longer than the reader's 500 ms deadline before every
    /// event the router takes, both before and after the reader sees the
    /// failure, so the reader holds a received line on a full channel when
    /// its deadline expires. Everything the delegate wrote must still reach
    /// the router in order and ahead of `StdinFailed`, and `p` must end with
    /// its own exit code.
    #[tokio::test]
    async fn done_written_before_stdin_failure_keeps_its_exit_code() {
        let ScriptedParent {
            _dir,
            mut router,
            output,
            events_tx,
            mut events_rx,
            stderr,
        } = start_scripted_parent(
            r#"printf '%s\n' "$2" "$2" "$3"
touch "$1"
exec sleep 30"#,
            1,
            1,
        )
        .await;
        router
            .handle_event(RouterEvent::Inbound(grant_message("p", "a", 1)))
            .await
            .expect("handle grant");

        let mut order = Vec::new();
        loop {
            tokio::time::sleep(ROUTER_STALL).await;
            let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
                .await
                .expect("stdout reader reports within 5s")
                .expect("event channel open");
            let kind = seen(&event);
            if kind == Seen::Other {
                // The placeholder that kept the channel full; not router work.
                continue;
            }
            router.handle_event(event).await.expect("handle event");
            let stdin_failed = kind == Seen::StdinFailed;
            order.push(kind);
            if stdin_failed {
                break;
            }
        }
        let log = WorkerResponse::log("p", LogStream::Stdout, "noise");
        assert_eq!(
            order,
            [
                Seen::Response(log.clone()),
                Seen::Response(log),
                Seen::Response(WorkerResponse::done("p", 0)),
                Seen::StdinFailed,
            ]
        );
        // The deadline runs from the failed grant write, so it had passed by
        // the time the stalled reader got the first `log` through: the
        // second `log` and `done` came through the post-failure path as the
        // two lines left buffered, still ahead of the failure.
        wait_for_stderr(
            &stderr,
            "stopped reading generation 0 stdout 500ms after a stdin write failure; forwarded 2 buffered lines",
        )
        .await;

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let all = drain_remaining(events_tx, router_task, output).await;
        assert_eq!(done_codes_for(&all, "p"), [0], "{all:?}");
    }

    /// The delegate writes a `log` and `done(p, 0)` but ignores stdin EOF,
    /// and the router's one-slot event channel stays full through the whole
    /// shutdown grace, so the grace timer's `ShutdownTimeout` can reach the
    /// router before the stdout reader has forwarded `done`. Whatever the
    /// order, `p` must end with the delegate's `done(p, 0)` and no
    /// `done(p, 1)` of the router's own.
    #[tokio::test]
    async fn shutdown_timeout_forwards_done_buffered_behind_full_channel() {
        let ScriptedParent {
            _dir,
            mut router,
            output,
            events_tx,
            events_rx,
            ..
        } = start_scripted_parent(
            r#"printf '%s\n' "$2" "$3"
touch "$1"
exec sleep 30"#,
            1,
            1,
        )
        .await;
        router
            .handle_event(RouterEvent::ShutdownAll)
            .await
            .expect("handle shutdown");
        // Real time until here: the delegate had to start. Let the grace
        // timer fire and queue its event behind the parked reader.
        tokio::time::pause();
        tokio::time::sleep(SHUTDOWN_GRACE + Duration::from_millis(100)).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // Terminating the delegate waits on a real process.
        tokio::time::resume();
        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let all = drain_remaining(events_tx, router_task, output).await;
        assert_eq!(done_codes_for(&all, "p"), [0], "{all:?}");
    }

    /// Handles queued events until the grace timer's `ShutdownTimeout` has
    /// been handled, leaving everything behind it queued.
    async fn handle_through_shutdown_timeout(
        router: &mut MessageRouter,
        events_rx: &mut mpsc::Receiver<RouterEvent>,
    ) {
        loop {
            let event = events_rx.recv().await.expect("event channel open");
            let timed_out = matches!(event, RouterEvent::ShutdownTimeout);
            router.handle_event(event).await.expect("handle event");
            if timed_out {
                return;
            }
        }
    }

    /// The router handles `ShutdownTimeout` while `done(p, 0)` is still
    /// several lines back in the stdout reader, then takes no events for
    /// longer than [`SHUTDOWN_OUTPUT_DRAIN`]. The forced shutdown must still
    /// come after that `done`, so `p` ends with the delegate's exit code only.
    #[tokio::test]
    async fn done_held_back_past_output_drain_keeps_its_exit_code() {
        let ScriptedParent {
            _dir,
            mut router,
            output,
            events_tx,
            mut events_rx,
            ..
        } = start_scripted_parent(
            r#"printf '%s\n' "$2" "$2" "$2" "$2" "$2" "$3"
touch "$1"
exec sleep 30"#,
            1,
            1,
        )
        .await;
        router
            .handle_event(RouterEvent::ShutdownAll)
            .await
            .expect("handle shutdown");
        // Real time until here: the delegate had to start.
        tokio::time::pause();
        tokio::time::sleep(SHUTDOWN_GRACE + Duration::from_millis(100)).await;
        handle_through_shutdown_timeout(&mut router, &mut events_rx).await;
        assert!(
            router.current.as_ref().unwrap().owns_run("p"),
            "done(p) is still queued when the timeout is handled"
        );
        tokio::time::sleep(SHUTDOWN_OUTPUT_DRAIN + Duration::from_millis(500)).await;
        // Terminating the delegate waits on a real process.
        tokio::time::resume();
        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        let all = drain_remaining(events_tx, router_task, output).await;
        assert_eq!(done_codes_for(&all, "p"), [0], "{all:?}");
    }

    /// A delegate that takes one line, never answers and ignores stdin EOF.
    fn silent_delegate_command() -> Vec<String> {
        ["sh", "-c", "IFS= read -r _line\nexec sleep 30"]
            .map(str::to_owned)
            .to_vec()
    }

    /// Leaves generation 0 draining with `old` in flight and `new` queued for
    /// its replacement, then expires the shutdown grace. The events are
    /// handled directly, not through the queue. Returns the force deadline.
    async fn shut_down_while_draining(router: &mut MessageRouter) -> tokio::time::Instant {
        for event in [
            RouterEvent::Inbound(run_message("old", "build")),
            RouterEvent::FileChanged,
            RouterEvent::Inbound(run_message("new", "build")),
            RouterEvent::ShutdownAll,
            RouterEvent::ShutdownTimeout,
        ] {
            router.handle_event(event).await.expect("handle event");
        }
        let draining = router.draining.as_ref().expect("generation 0 drains");
        assert_eq!(draining.id(), 0);
        assert!(draining.owns_run("old"));
        let deadline = *router.reader_link.force_deadline.borrow();
        deadline.expect("deadline set")
    }

    /// The forced shutdown reaches a generation that is still draining: its
    /// job fails, it is terminated and the router has nothing left to run.
    #[tokio::test]
    async fn shutdown_force_ends_a_draining_generation() {
        let (writer, reader) = duplex(16 * 1024);
        let mut output = stream_lines(reader);
        let (events_tx, _events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(silent_delegate_command(), events_tx, Box::new(writer))
            .await
            .expect("create router");
        shut_down_while_draining(&mut router).await;
        router
            .handle_event(RouterEvent::ShutdownForce(0))
            .await
            .expect("handle force");
        assert!(router.draining.is_none(), "generation 0 was terminated");
        assert!(router.should_stop(), "the router's loop ends");
        drop(router);
        let mut all = Vec::new();
        while let Some(response) = output.recv().await {
            all.push(response);
        }
        assert_eq!(done_codes_for(&all, "old"), [1], "{all:?}");
    }

    /// The draining generation finishes after the grace expired, so its
    /// replacement starts with the queued work while the forced shutdown's
    /// deadline is already running. The old generation's late `ShutdownForce`
    /// must not end the replacement, and the replacement, which never
    /// answers, must still be ended at that deadline.
    #[tokio::test]
    async fn replacement_started_after_the_grace_keeps_the_force_deadline() {
        let (writer, reader) = duplex(16 * 1024);
        let mut output = stream_lines(reader);
        let (events_tx, events_rx) = mpsc::channel(128);
        let mut router = MessageRouter::new(
            silent_delegate_command(),
            events_tx.clone(),
            Box::new(writer),
        )
        .await
        .expect("create router");
        let deadline = shut_down_while_draining(&mut router).await;
        // `old` finishes and the replacement starts.
        for event in [
            RouterEvent::Response(0, WorkerResponse::done("old", 0)),
            RouterEvent::ShutdownForce(0),
        ] {
            router.handle_event(event).await.expect("handle event");
        }
        let current = router.current.as_ref().expect("replacement still runs");
        assert_eq!(current.id(), 1);
        assert!(current.owns_run("new"));
        assert_eq!(
            *router.reader_link.force_deadline.borrow(),
            Some(deadline),
            "starting the replacement leaves the deadline alone"
        );
        // On a loaded machine the replacement may start after the deadline.
        let latest = deadline.max(tokio::time::Instant::now()) + Duration::from_secs(1);

        let router_task = tokio::spawn(async move { router.run(events_rx).await });
        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("old", 0)
        );
        assert_eq!(
            next_response(&mut output).await,
            WorkerResponse::done("new", 1)
        );
        let forced_at = tokio::time::Instant::now();
        assert!(
            forced_at >= deadline,
            "forced {:?} early",
            deadline - forced_at
        );
        assert!(
            forced_at < latest,
            "forced {:?} after the deadline",
            forced_at - deadline
        );
        let rest = drain_remaining(events_tx, router_task, output).await;
        assert!(rest.is_empty(), "{rest:?}");
    }

    /// A stdout reader for generation 7 whose router event channel holds one
    /// event and starts out full, so the router is stalled until the test
    /// takes events. The reader logs to `log`.
    struct StalledReader {
        lines: mpsc::Sender<String>,
        failure: Option<oneshot::Sender<StdinFailure>>,
        force_deadline: watch::Sender<Option<tokio::time::Instant>>,
        events: mpsc::Receiver<RouterEvent>,
        log: DuplexStream,
    }

    /// Builds the reader without letting it run: on the current-thread test
    /// runtime it first runs when the test awaits something that yields.
    fn stalled_stdout_reader() -> StalledReader {
        let (lines, lines_rx) = mpsc::channel(64);
        let (failure, failure_rx) = oneshot::channel();
        let (force_deadline, deadline_rx) = watch::channel(None);
        let signals = StopSignals {
            force_deadline: deadline_rx,
            stdin_failure: Some(failure_rx),
        };
        let (events_tx, events) = mpsc::channel(1);
        events_tx
            .try_send(RouterEvent::FileChanged)
            .expect("fill event channel");
        let (log_writer, log) = duplex(64 * 1024);
        let log_writer: SharedWriter =
            std::sync::Arc::new(tokio::sync::Mutex::new(Box::new(log_writer)));
        spawn_stdout_reader(7, lines_rx, signals, events_tx, log_writer);
        StalledReader {
            lines,
            failure: Some(failure),
            force_deadline,
            events,
            log,
        }
    }

    fn fail_stdin(failure: &mut Option<oneshot::Sender<StdinFailure>>) {
        let failure = failure.take().expect("stdin fails once");
        let sent = failure.send(StdinFailure {
            error: "broken pipe".to_owned(),
            at: tokio::time::Instant::now(),
        });
        assert!(sent.is_ok(), "reader is waiting for the failure");
    }

    /// Asks the reader to finish as the router does when the shutdown grace
    /// expires, and returns the deadline it was given.
    fn request_force(reader: &StalledReader) -> tokio::time::Instant {
        let deadline = tokio::time::Instant::now() + SHUTDOWN_OUTPUT_DRAIN;
        reader.force_deadline.send_replace(Some(deadline));
        deadline
    }

    /// Takes events until the reader's terminal event, skipping the
    /// placeholder that filled the channel, then checks nothing follows.
    async fn events_through_terminal(events: &mut mpsc::Receiver<RouterEvent>) -> Vec<Seen> {
        let mut order = Vec::new();
        loop {
            let event = events.recv().await.expect("terminal event");
            let kind = seen(&event);
            if kind == Seen::Other {
                continue;
            }
            let terminal = !matches!(kind, Seen::Response(_));
            order.push(kind);
            if terminal {
                break;
            }
        }
        assert!(
            events.recv().await.is_none(),
            "the reader ends after one terminal event"
        );
        order
    }

    /// Everything the reader logged. Call after the reader has ended.
    async fn reader_log(log: DuplexStream) -> String {
        let mut text = String::new();
        BufReader::new(log)
            .read_to_string(&mut text)
            .await
            .expect("read reader log");
        text
    }

    fn line_json(response: &WorkerResponse) -> String {
        serde_json::to_string(response).expect("response json")
    }

    /// The reader takes `done(p, 0)` after the stdin failure, inside its
    /// deadline, then finds the router stalled for longer than the deadline.
    /// The line it holds must still be delivered, ahead of `StdinFailed`.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_delivers_received_done_through_router_stall() {
        let mut reader = stalled_stdout_reader();
        fail_stdin(&mut reader.failure);
        // The reader sees the failure and waits for output within its deadline.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let done = WorkerResponse::done("p", 0);
        reader.lines.try_send(line_json(&done)).expect("queue done");
        while reader.lines.capacity() < reader.lines.max_capacity() {
            tokio::task::yield_now().await;
        }
        // `done` is taken and parked on the full event channel; stall past the deadline.
        tokio::time::sleep(Duration::from_secs(2)).await;

        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::Response(done), Seen::StdinFailed]
        );
    }

    /// When the deadline expires with lines still buffered in the stdout
    /// channel, those lines are delivered in order before `StdinFailed`, the
    /// channel is closed to later output and the discard is logged.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_drains_buffered_lines_after_deadline() {
        let mut reader = stalled_stdout_reader();
        let mut expected = Vec::new();
        for index in 0..10 {
            let log = WorkerResponse::log("p", LogStream::Stdout, format!("line {index}"));
            reader.lines.try_send(line_json(&log)).expect("queue log");
            expected.push(Seen::Response(log));
        }
        let done = WorkerResponse::done("p", 0);
        reader.lines.try_send(line_json(&done)).expect("queue done");
        expected.push(Seen::Response(done));
        expected.push(Seen::StdinFailed);
        // Failing before the reader first runs makes it see the failure
        // first (it checks the failure before stdout), take one line inside
        // the deadline and park it on the full event channel.
        fail_stdin(&mut reader.failure);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let mut order = Vec::new();
        while let Some(event) = reader.events.recv().await {
            let kind = seen(&event);
            if kind == Seen::Other {
                continue;
            }
            order.push(kind);
            if order.len() == 2 {
                // The second line can only come from the post-deadline drain,
                // and the reader is still alive draining the rest, so a
                // closed channel here means the drain closed it.
                assert!(
                    reader.lines.is_closed(),
                    "the channel is closed to output after the deadline"
                );
            }
        }
        assert_eq!(order, expected);
        let logged = reader_log(reader.log).await;
        assert!(
            logged.contains("forwarded 10 buffered lines, later output is discarded"),
            "{logged}"
        );
    }

    /// The deadline runs from the write failure, not from when the reader
    /// gets to it. A reader stuck forwarding a line when stdin fails, and
    /// stalled past the deadline, reports the failure as soon as it resumes
    /// instead of opening a fresh 500 ms window.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_deadline_counts_from_the_failure() {
        let mut reader = stalled_stdout_reader();
        let log = WorkerResponse::log("p", LogStream::Stdout, "before");
        reader.lines.try_send(line_json(&log)).expect("queue log");
        while reader.lines.capacity() < reader.lines.max_capacity() {
            tokio::task::yield_now().await;
        }
        // The reader holds `log`, parked on the full event channel.
        fail_stdin(&mut reader.failure);
        tokio::time::sleep(STDIN_FAILURE_STDOUT_GRACE * 2).await;

        let resumed = tokio::time::Instant::now();
        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::Response(log), Seen::StdinFailed]
        );
        assert!(
            resumed.elapsed() < STDIN_FAILURE_STDOUT_GRACE,
            "the reader waited {:?} after resuming",
            resumed.elapsed()
        );
    }

    /// The delegate closes stdout inside the deadline after a stdin write
    /// failure: the lines it wrote are delivered, then one `StdinFailed`, and
    /// nothing is reported as discarded.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_reports_failure_when_stdout_closes_inside_deadline() {
        let start = tokio::time::Instant::now();
        let mut reader = stalled_stdout_reader();
        fail_stdin(&mut reader.failure);
        // The reader sees the failure and waits for output within its deadline.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let log = WorkerResponse::log("p", LogStream::Stdout, "last words");
        let done = WorkerResponse::done("p", 0);
        reader.lines.try_send(line_json(&log)).expect("queue log");
        reader.lines.try_send(line_json(&done)).expect("queue done");
        drop(reader.lines);

        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::Response(log), Seen::Response(done), Seen::StdinFailed]
        );
        assert!(
            start.elapsed() < STDIN_FAILURE_STDOUT_GRACE,
            "the reader saw the close before its deadline"
        );
        let logged = reader_log(reader.log).await;
        assert!(!logged.contains("discarded"), "{logged}");
        assert!(!logged.contains("stopped reading"), "{logged}");
    }

    /// Floods the reader's stdout, triggers `stop`, stalls the router past
    /// the deadline and checks that the reader then delivers at most the line
    /// it holds plus the channel's buffered lines. Returns its last event.
    async fn terminal_after_flood(stop: impl FnOnce(&mut StalledReader)) -> Seen {
        let mut reader = stalled_stdout_reader();
        let flood = reader.lines.clone();
        let log = line_json(&WorkerResponse::log("p", LogStream::Stdout, "flood"));
        let producer = tokio::spawn(async move {
            let mut sent = 0_usize;
            while flood.send(log.clone()).await.is_ok() {
                sent += 1;
            }
            sent
        });
        stop(&mut reader);
        tokio::time::sleep(Duration::from_secs(2)).await;

        let mut order = tokio::time::timeout(
            Duration::from_secs(1),
            events_through_terminal(&mut reader.events),
        )
        .await
        .expect("a terminal event in bounded time once the router reads again");
        let terminal = order.pop().expect("terminal event");
        let responses = order.len();
        let bound = 1 + reader.lines.max_capacity();
        assert!(responses <= bound, "{responses} responses, bound {bound}");
        let sent = producer.await.expect("producer joins");
        assert!(sent <= bound, "{sent} lines accepted, bound {bound}");
        let logged = reader_log(reader.log).await;
        assert!(logged.contains("later output is discarded"), "{logged}");
        terminal
    }

    /// A delegate that never stops writing can't hold off `StdinFailed`.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_reports_failure_while_delegate_floods() {
        let terminal = terminal_after_flood(|reader| fail_stdin(&mut reader.failure)).await;
        assert_eq!(terminal, Seen::StdinFailed);
    }

    /// A delegate that never stops writing can't hold off the forced shutdown.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_forces_shutdown_while_delegate_floods() {
        let terminal = terminal_after_flood(|reader| {
            request_force(reader);
        })
        .await;
        assert_eq!(terminal, Seen::ShutdownForce(7));
    }

    /// The router takes no events for longer than the output drain after it
    /// asked for the forced shutdown. Everything the reader holds still
    /// arrives, in order, before `ShutdownForce`.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_forwards_held_lines_before_forcing_shutdown() {
        let mut reader = stalled_stdout_reader();
        let mut responses: Vec<_> = (0..10)
            .map(|index| WorkerResponse::log("p", LogStream::Stdout, format!("line {index}")))
            .collect();
        responses.push(WorkerResponse::done("p", 0));
        for response in &responses {
            reader
                .lines
                .try_send(line_json(response))
                .expect("queue line");
        }
        request_force(&reader);
        tokio::time::sleep(SHUTDOWN_OUTPUT_DRAIN * 2).await;

        let mut expected: Vec<_> = responses.into_iter().map(Seen::Response).collect();
        expected.push(Seen::ShutdownForce(7));
        assert_eq!(events_through_terminal(&mut reader.events).await, expected);
        let logged = reader_log(reader.log).await;
        assert!(
            logged.contains(
                "stdout because the 1s shutdown output drain is over; forwarded 10 buffered lines"
            ),
            "{logged}"
        );
    }

    /// A silent delegate is forced when the drain ends, neither before nor
    /// later.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_forces_silent_delegate_at_the_deadline() {
        let mut reader = stalled_stdout_reader();
        let deadline = request_force(&reader);
        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::ShutdownForce(7)]
        );
        let now = tokio::time::Instant::now();
        assert!(now >= deadline, "forced {:?} early", deadline - now);
        assert!(
            now - deadline < Duration::from_millis(100),
            "forced {:?} late",
            now - deadline
        );
    }

    /// The reader subscribes before a deadline is set, but by the time it
    /// first runs the deadline has already passed, as a replacement started
    /// late in a shutdown finds it. It reports the forced shutdown at once,
    /// and a stdin failure at the same time doesn't buy it another 500 ms.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_forces_at_once_when_the_deadline_has_passed() {
        let mut reader = stalled_stdout_reader();
        let deadline = tokio::time::Instant::now();
        reader.force_deadline.send_replace(Some(deadline));
        fail_stdin(&mut reader.failure);
        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::ShutdownForce(7)]
        );
        assert!(deadline.elapsed() < Duration::from_millis(100));
    }

    /// The delegate exits during the output drain: its generation ends as a
    /// closed stdout, before the deadline, and nothing is reported discarded.
    #[tokio::test(start_paused = true)]
    async fn stdout_reader_reports_close_during_shutdown_drain() {
        let mut reader = stalled_stdout_reader();
        let deadline = request_force(&reader);
        // The reader sees the request and waits for output.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let done = WorkerResponse::done("p", 0);
        reader.lines.try_send(line_json(&done)).expect("queue done");
        drop(reader.lines);
        assert_eq!(
            events_through_terminal(&mut reader.events).await,
            [Seen::Response(done), Seen::StdoutClosed]
        );
        assert!(tokio::time::Instant::now() < deadline);
        let logged = reader_log(reader.log).await;
        assert!(!logged.contains("discarded"), "{logged}");
    }
}
