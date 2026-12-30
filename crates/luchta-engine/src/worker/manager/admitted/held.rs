//! A worker offered version 2 can also hold the run before it starts:
//! `runHeld` drops the parent permit, `runReady` queues one ordinary FIFO
//! acquisition of the parent weight, and `resumeRun` tells the worker it was
//! granted. The run holds nothing while it waits, so it can't deadlock with
//! the work it waits for.

use serde_json::json;

use super::{grant::resume_run, version::check_hold_version, Attempt};
use crate::admission::TracedPermit;

impl Attempt<'_> {
    /// Accept `runHeld` and give the parent weight back, or describe the
    /// protocol violation.
    pub(super) fn on_held(&mut self) -> Result<(), String> {
        check_hold_version(self.offered, "runHeld")?;
        if self.held {
            return Err("runHeld received but the run is already held".to_owned());
        }
        if !self.announced.is_empty() {
            return Err("runHeld received after the run announced subtasks".to_owned());
        }
        self.held = true;
        // Traced first: dropping the permit can wake a queued acquisition on
        // another thread, and its grant must not appear ahead of the hold.
        self.source.emit("run_held", json!({}));
        self.admission.parent = None;
        Ok(())
    }

    /// Accept `runReady` and queue for the parent weight, or describe the
    /// protocol violation.
    pub(super) fn on_ready(&mut self) -> Result<(), String> {
        check_hold_version(self.offered, "runReady")?;
        if !self.held {
            return Err("runReady received but the run isn't held".to_owned());
        }
        if self.pending.is_some() {
            return Err("runReady received twice for one hold".to_owned());
        }
        self.pending = Some(resume_run(
            self.source.clone(),
            self.admission.parent_weight,
        ));
        Ok(())
    }

    /// The parent weight is back and `resumeRun` is on its way.
    pub(super) fn on_resumed(&mut self, permit: TracedPermit) {
        self.admission.parent = Some(permit);
        self.held = false;
    }
}
