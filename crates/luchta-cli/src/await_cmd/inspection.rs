//! What `await` does when the workspace changes while it waits.

use std::path::Path;

use miette::{Report, Result};

use super::{selected_subgraph_is_ready, AwaitContext};
use crate::graph_check::graph_is_stale;

/// How many polls in a row may fail. An install or an editor rewrites its
/// files well within this; past it, somebody has to fix something.
const MAX_FAILED_POLLS: u32 = 10;

/// What one look at the selected tasks found.
pub(super) enum Inspection {
    Ready,
    NotReady,
    /// The workspace changed after it was loaded, so this context can't tell.
    OutOfDate,
    Failed(Report),
}

/// Looks at the selected tasks once.
pub(super) fn inspect(workspace_root: &Path, context: &AwaitContext) -> Inspection {
    // A task in the build being awaited may edit the lockfile, and `run` keys
    // the tasks after it on the edited one.
    let lockfile = context.lockfile.current();
    classify(
        selected_subgraph_is_ready(workspace_root, context, &lockfile),
        || graph_is_stale(&context.package_graph, &lockfile),
    )
}

/// The graph is checked for tasks that aren't ready too: the build may be
/// running a different set of tasks by now, and then they never would be.
fn classify(ready: Result<bool>, graph_is_stale: impl FnOnce() -> bool) -> Inspection {
    match ready {
        Ok(true) => Inspection::Ready,
        _ if graph_is_stale() => Inspection::OutOfDate,
        Ok(false) => Inspection::NotReady,
        Err(error) => Inspection::Failed(error),
    }
}

/// Counts polls in a row that hit a problem, and fails when there were too
/// many of them.
pub(super) fn give_up_on_lasting_problem(problem: Option<Report>, earlier: u32) -> Result<u32> {
    match problem {
        None => Ok(0),
        Some(_) if earlier + 1 < MAX_FAILED_POLLS => Ok(earlier + 1),
        Some(error) => Err(error.wrap_err(format!(
            "the awaited tasks still can't be checked after {MAX_FAILED_POLLS} attempts; \
             fix the problem below, then run `luchta await` again",
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::{give_up_on_lasting_problem, MAX_FAILED_POLLS};

    #[test]
    fn only_failures_in_a_row_end_the_wait() {
        let fail = |earlier| give_up_on_lasting_problem(Some(miette::miette!("broken")), earlier);
        let almost = (1..MAX_FAILED_POLLS).fold(0, |earlier, _| fail(earlier).expect("retry"));
        assert_eq!(almost, MAX_FAILED_POLLS - 1);
        assert!(fail(almost).is_err());
        assert_eq!(give_up_on_lasting_problem(None, almost).expect("reset"), 0);
    }
}
