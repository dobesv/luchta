//! A task's dependency pairs: collected for its cache key before the
//! lookup, and again after it ran to see whether the key still holds.

use luchta_cache::pkg_dep_hash;
use luchta_types::TaskId;
use luchta_workspace::PackageNode;

use crate::cache_ctx::IdentifiedGraph;
use crate::watch::registry::{register_task_watch, TaskWatchState};

use super::{
    expand_cache_inputs, gather_pkg_dep_pairs_filtered, CachePackageContext, CacheWriteContext,
    DecisionContext, DependencyPairs,
};

/// Goes where the hash of the dependencies would when they couldn't be
/// collected. Real ones are BLAKE3 hashes, so a record holding this never
/// matches a lookup. The hash of an empty list would match a task that
/// selects no dependencies.
const UNKNOWN_DEPENDENCIES: [u8; 32] = [0; 32];

pub(super) fn dependency_hash(pairs: &DependencyPairs) -> [u8; 32] {
    pairs
        .as_ref()
        .map_or(UNKNOWN_DEPENDENCIES, |pairs| pkg_dep_hash(pairs))
}

/// The package whose manifest a task's own dependencies come from. A root
/// task gets a node even when the root has no `name` and isn't in the graph.
pub(super) fn dependency_package(cache_package: &CachePackageContext<'_>) -> PackageNode {
    cache_package.package.cloned().unwrap_or_else(|| {
        PackageNode::new(
            cache_package.package_name.clone(),
            cache_package.package_path.clone(),
        )
    })
}

/// The pairs for `task_id`'s cache key.
///
/// An earlier task in this run may have edited the lockfile or a manifest, so
/// this rereads them rather than relying on what the run started with.
pub(super) fn cache_pkg_dep_pairs(
    task_id: &TaskId,
    ctx: &DecisionContext,
    package: &PackageNode,
) -> DependencyPairs {
    let selected = ctx
        .task_graph
        .task_definition(task_id)
        .map_or(&[][..], |task_def| &task_def.dependencies);
    gather_pkg_dep_pairs_filtered(
        package,
        IdentifiedGraph {
            package_graph: &ctx.package_graph,
            identities: &ctx.workspace_identities,
        },
        &ctx.workspace_root,
        &ctx.lockfile.current(),
        selected,
    )
}

/// Says why a cached task's result won't be stored. An uncached task loses
/// nothing: its record is kept either way.
pub(super) fn warn_unknown_dependencies(
    cache_ctx: &CacheWriteContext,
    pairs: &DependencyPairs,
    looks_up: bool,
) {
    if let (Err(error), true) = (pairs, cache_ctx.task_def.cache_enabled()) {
        let skipped = if looks_up {
            "lookup and write"
        } else {
            "write"
        };
        cache_ctx.output.stderr_line(&format!(
            "warning: skipping cache {skipped} for task '{}': failed to gather package dependencies: {error}",
            cache_ctx.task_id
        ));
    }
}

/// Whether a successful run can be stored under the key computed before it.
enum KeyAfterRun {
    Holds,
    /// The dependencies couldn't be collected before the run, which has been
    /// warned about. Collecting them now wouldn't say what the task used.
    NeverKnown,
    /// Holds the warning to print.
    NoLongerHolds(String),
}

/// Checks the dependencies again after a successful run and hands `cache_ctx`
/// back when a record may be written from it.
///
/// Otherwise nothing may be stored, but the task still has to rerun in watch
/// mode when its sources change, so this registers it with the inputs it
/// started from. An input pattern that leaves the repository is an error, as
/// it is when the record is written.
pub(super) async fn storable_after_run(
    cache_ctx: CacheWriteContext,
    output_patterns: Vec<String>,
) -> Result<Option<CacheWriteContext>, String> {
    // Rereads the lockfile and manifests, which can be large.
    tokio::task::spawn_blocking(move || check_after_run(cache_ctx, &output_patterns))
        .await
        .expect("the dependency check shouldn't panic")
}

fn check_after_run(
    cache_ctx: CacheWriteContext,
    output_patterns: &[String],
) -> Result<Option<CacheWriteContext>, String> {
    match key_after_run(&cache_ctx) {
        KeyAfterRun::Holds => return Ok(Some(cache_ctx)),
        KeyAfterRun::NeverKnown => {}
        KeyAfterRun::NoLongerHolds(warning) => cache_ctx.output.stderr_line(&warning),
    }
    expand_cache_inputs(&cache_ctx, &cache_ctx.task_def.inputs)?;
    let state = TaskWatchState::new(
        cache_ctx.source_pkg.clone(),
        cache_ctx.package_path.clone(),
        &cache_ctx.task_def.inputs,
        output_patterns,
        cache_ctx.pre_snapshot(),
    )
    .map_err(|error| error.to_string())?;
    register_task_watch(&cache_ctx.task_watch_registry, &cache_ctx.task_id, state);
    Ok(None)
}

/// The task may have used the dependencies of either moment, so a difference
/// means the result belongs to neither key. This compares two points in time,
/// as the input check does: an edit undone before the task ends goes
/// unnoticed.
fn key_after_run(cache_ctx: &CacheWriteContext) -> KeyAfterRun {
    let task_def = &cache_ctx.task_def;
    // The record of an uncached task serves `luchta logs`, `luchta await` and
    // watch mode. Its key can't match a cached task's, since both cover
    // whether caching is on.
    if !task_def.cache_enabled() {
        return KeyAfterRun::Holds;
    }
    if cache_ctx.pkg_dep_hash == UNKNOWN_DEPENDENCIES {
        return KeyAfterRun::NeverKnown;
    }
    // An empty selection puts nothing about the dependencies in the key.
    if task_def.dependencies.is_empty() {
        return KeyAfterRun::Holds;
    }
    let after = gather_pkg_dep_pairs_filtered(
        &cache_ctx.package,
        IdentifiedGraph {
            package_graph: &cache_ctx.package_graph,
            identities: &cache_ctx.workspace_identities,
        },
        &cache_ctx.repo_root,
        &cache_ctx.lockfile.current(),
        &task_def.dependencies,
    );
    let reason = match after {
        Err(error) => format!("failed to gather package dependencies: {error}"),
        Ok(pairs) if pkg_dep_hash(&pairs) != cache_ctx.pkg_dep_hash => {
            "its package dependencies changed while it ran".to_owned()
        }
        Ok(_) => return KeyAfterRun::Holds,
    };
    KeyAfterRun::NoLongerHolds(format!(
        "warning: skipping cache write for task '{}': {reason}",
        cache_ctx.task_id
    ))
}
