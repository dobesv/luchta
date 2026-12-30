//! What a run still owes when a subtask or the run itself reports done.

use luchta_worker::WorkerDonePayload;

use super::Attempt;

impl Attempt<'_> {
    /// Release the weight of the subtask dispatched under `grant`. Nothing is
    /// released unless `grant` is a live grant of this attempt for `key`;
    /// otherwise the reason is returned for a warning.
    pub(super) fn on_subtask_done(&mut self, key: &str, grant: u64) -> Result<(), String> {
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

    pub(super) fn check_done(&self, done: WorkerDonePayload) -> Result<WorkerDonePayload, String> {
        if done.exit_code == 0 && self.held {
            return Err("done with exit code 0 while the run was held".to_owned());
        }
        let unsettled = self.unsettled();
        if done.exit_code == 0 && unsettled > 0 {
            return Err(format!(
                "done with exit code 0 while {unsettled} subtask(s) were unsettled"
            ));
        }
        Ok(done)
    }
}
