//! What a cycle left undone when a change cut it short.

use std::collections::HashSet;

use luchta_types::{PackageName, TaskId};

/// How often changes may cut a run short before it has to finish. A task that
/// writes files nobody declared cancels its own cycle every time, and the
/// continued run needs that task again, so watch would never stop.
const MAX_INTERRUPTIONS: u32 = 2;

/// The requested tasks that the last cycle didn't finish.
///
/// What selected them (a rewired edge, a manifest edit) is used up when it's
/// computed, so the change that cut the cycle short wouldn't select them again.
#[derive(Debug, Default)]
pub(super) struct InterruptedRun {
    tasks: HashSet<TaskId>,
    interruptions: u32,
}

impl InterruptedRun {
    /// Takes over what a cycle left `unfinished`. A run that had to finish
    /// leaves nothing: a task that rewrites its own input is never up to date.
    pub(super) fn settle(&mut self, unfinished: HashSet<TaskId>) {
        if unfinished.is_empty() || self.must_finish() {
            *self = Self::default();
        } else {
            self.tasks = unfinished;
            self.interruptions += 1;
        }
    }

    /// Whether the next cycle has to run to its end, whatever changes.
    pub(super) fn must_finish(&self) -> bool {
        self.interruptions >= MAX_INTERRUPTIONS
    }

    /// The packages to continue with. Leaves out tasks that `can_run` turns
    /// down, as a cycle that finds no task to run ends watch.
    ///
    /// Starts over if `edited` packages cover all of them, so that somebody who
    /// keeps saving the same package always gets a fresh run.
    pub(super) fn left_over(
        &mut self,
        edited: &HashSet<PackageName>,
        can_run: impl Fn(&TaskId) -> bool,
    ) -> HashSet<PackageName> {
        self.tasks.retain(can_run);
        let packages: HashSet<_> = self.tasks.iter().map(|id| id.package.clone()).collect();
        if packages.is_subset(edited) {
            *self = Self::default();
            return HashSet::new();
        }
        packages
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left_in(package: &str) -> HashSet<TaskId> {
        HashSet::from([TaskId::new(package, "build")])
    }

    fn interrupted_twice() -> InterruptedRun {
        let mut run = InterruptedRun::default();
        run.settle(left_in("app"));
        run.settle(left_in("app"));
        assert!(run.must_finish());
        run
    }

    #[test]
    fn edits_that_select_all_of_it_start_a_fresh_run() {
        let mut run = interrupted_twice();
        let edited = HashSet::from(["lib".into(), "app".into()]);
        assert_eq!(run.left_over(&edited, |_| true), HashSet::new());
        assert!(!run.must_finish());

        let mut run = interrupted_twice();
        let edited = HashSet::from(["lib".into()]);
        assert_eq!(
            run.left_over(&edited, |_| true),
            HashSet::from(["app".into()])
        );
        assert!(run.must_finish());

        // Nothing is left of it if its tasks are gone.
        assert_eq!(run.left_over(&edited, |_| false), HashSet::new());
        assert!(!run.must_finish());
    }

    #[test]
    fn finished_run_starts_the_count_again() {
        let mut run = InterruptedRun::default();
        run.settle(left_in("app"));
        run.settle(HashSet::new());
        run.settle(left_in("app"));
        assert!(!run.must_finish());
    }

    #[test]
    fn run_that_had_to_finish_leaves_nothing() {
        let mut run = interrupted_twice();
        run.settle(left_in("app"));
        assert!(!run.must_finish());
        assert_eq!(run.left_over(&HashSet::new(), |_| true), HashSet::new());
    }
}
