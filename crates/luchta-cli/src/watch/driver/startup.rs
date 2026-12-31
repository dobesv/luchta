//! Brings the session's package graph up to date before the first cycle.

use std::future::Future;
use std::sync::Arc;

use miette::Result;

use super::{
    lock_lockfile_state, print_status, recover_structural_watch_state, wait_for_watch_operation,
    warn_recovery_retry, RecoveryOutcome, RecoveryRetry, WatchControl, WatchIterationContext,
    WatchSignals, WatcherError,
};
use crate::{graph_check::graph_is_stale, lockfile_state::load_lockfile_state};

/// Rebuilds the graph if the workspace changed after the session loaded it,
/// retrying until that works.
///
/// A rebuild stores the new graph before it updates the watched directories,
/// so the graph being current doesn't mean that the second part worked. Only
/// a complete recovery ends the retries.
///
/// The graph is built before the watcher starts, so nothing reports an edit
/// that lands in between, and the first cycle would run every task uncached
/// against the old graph.
pub(super) async fn refresh_stale_graph<F, G>(
    context: WatchIterationContext<'_>,
    signals: &mut WatchSignals<F, G>,
) -> Result<WatchControl>
where
    F: Future<Output = std::result::Result<(), std::io::Error>> + Send,
    G: Future<Output = std::result::Result<(), std::io::Error>> + Send,
{
    if !session_graph_is_stale(&context) {
        return Ok(WatchControl::Continue);
    }
    let mut retry = RecoveryRetry::default();
    loop {
        print_status("[watch] workspace changed while starting; reloading it");
        let recovery = recover_structural_watch_state(context);
        match wait_for_watch_operation(context, signals, recovery).await? {
            None => return Ok(WatchControl::Stop),
            Some(RecoveryOutcome::Complete) => return Ok(WatchControl::Continue),
            Some(RecoveryOutcome::Fatal(message)) => {
                return Err(miette::miette!(
                    "filesystem watcher recovery stopped: {message}"
                ))
            }
            Some(RecoveryOutcome::Retry { .. }) => {
                let delay = retry.record_failure();
                warn_recovery_retry(delay);
                let pause = tokio::time::sleep(delay);
                if wait_for_watch_operation(context, signals, pause)
                    .await?
                    .is_none()
                {
                    return Ok(WatchControl::Stop);
                }
            }
        }
    }
}

fn session_graph_is_stale(context: &WatchIterationContext<'_>) -> bool {
    graph_is_stale(
        &context.session.current_package_graph(),
        &load_lockfile_state(context.session.repo_root().as_ref()),
    )
}

/// Records every package's dependency pairs, for later `yarn.lock` and manifest
/// edits to be compared with. Taken from a stale graph it would miss packages,
/// and the next lockfile edit would rerun all of them.
pub(super) async fn build_dependency_baseline(
    context: &WatchIterationContext<'_>,
) -> std::result::Result<(), WatcherError> {
    let state = Arc::clone(context.lockfile_state);
    let packages = context.session.current_package_nodes();
    let package_graph = context.session.current_package_graph();
    let workspace_root = context.session.repo_root();
    context
        .watcher_handle
        .run_tracked_blocking(move || {
            lock_lockfile_state(&state).rebuild_baseline(&packages, &package_graph, &workspace_root)
        })
        .await
}
