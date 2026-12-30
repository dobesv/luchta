//! Work that arrives while the delegate drains and waits for its replacement.

use std::collections::VecDeque;

use luchta_worker::{WorkerMessage, HELD_RUNS_VERSION};

/// Whether the engine offered `message` a version that lets the watcher hold
/// it. Sending `runHeld` without that offer is a protocol error, and the
/// engine answers one by killing the watcher.
pub fn can_hold(message: &WorkerMessage) -> bool {
    matches!(message, WorkerMessage::Run(request)
        if request.subtask_version() >= Some(HELD_RUNS_VERSION))
}

/// What the watcher keeps back during a drain.
#[derive(Default)]
pub struct Backlog {
    /// Replayed to the replacement once the old worker has finished and exited
    /// (no work runs on two worker versions at once). A `run` in here keeps the
    /// weight the engine gave it, so it's only for messages that fail
    /// [`can_hold`].
    pub pending: VecDeque<WorkerMessage>,
    /// Runs that gave their weight back. They outlive the drain: each waits
    /// here for its `resumeRun`. Always empty once shutdown has begun.
    pub held: HeldRuns,
}

struct HeldRun {
    message: WorkerMessage,
    /// `runReady` was sent for the current hold, so the engine is getting the
    /// run's weight back and will answer with `resumeRun`. A second
    /// `runReady` before that answer would be a protocol error.
    ready_sent: bool,
}

/// What follows from a `resumeRun` for a held run.
pub enum Resumed {
    /// Send the stored `run` to the current worker.
    Start(WorkerMessage),
    /// Answer `runHeld` for this id.
    HeldAgain(String),
}

/// Held runs in arrival order. The engine has their weight back; each one
/// waits here from `runHeld` until `resumeRun` or a failing `done`.
#[derive(Default)]
pub struct HeldRuns {
    runs: Vec<HeldRun>,
}

impl HeldRuns {
    pub fn hold(&mut self, message: WorkerMessage) {
        self.runs.push(HeldRun {
            message,
            ready_sent: false,
        });
    }

    /// Looks up the run a `resumeRun` is for. Returns `None` for any other
    /// message, and for a run that isn't held here.
    ///
    /// Without a worker to start it on (`can_start` is false), another drain
    /// has begun since the run's `runReady`, and the run is held again:
    /// keeping its weight would bring back the stall that holding prevents. It
    /// keeps its place in the order.
    pub fn resume(&mut self, message: &WorkerMessage, can_start: bool) -> Option<Resumed> {
        let WorkerMessage::ResumeRun { id } = message else {
            return None;
        };
        let position = self.runs.iter().position(|run| run.message.id() == id)?;
        if can_start {
            return Some(Resumed::Start(self.runs.remove(position).message));
        }
        self.runs[position].ready_sent = false;
        Some(Resumed::HeldAgain(id.clone()))
    }

    /// Ids of the runs that need a `runReady`, marked as having got it.
    pub fn mark_ready(&mut self) -> Vec<String> {
        self.runs
            .iter_mut()
            .filter(|run| !run.ready_sent)
            .map(|run| {
                run.ready_sent = true;
                run.message.id().to_owned()
            })
            .collect()
    }

    /// Forgets every held run and returns their ids, for the caller to fail.
    pub fn take_all(&mut self) -> Vec<String> {
        self.runs
            .drain(..)
            .map(|run| run.message.id().to_owned())
            .collect()
    }
}
