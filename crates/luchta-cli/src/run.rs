//! Run command implementation.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use globset::{Glob, GlobSet, GlobSetBuilder};
use luchta_cache::shared::SharedCache;
use luchta_cache::{
    combined_outputs_hash, decide, resolve_cache_dir, resolve_inputs_with_semantics,
    resolve_outputs, Cache, Decision, DecisionResult, FileEntry, ListingCache, RunReason,
    TaskRunRecord,
};
use luchta_engine::admission::AdmissionGate;
use luchta_engine::{
    expand_input_patterns, expand_task_inputs, is_root_task, CompletionSignal, ExecutionLogSink,
    ExecutionRequest, LogStream, PackageResolveInfo, PruneOutcome, PrunedTask, ReadyTaskMessage,
    ResolveMode, TaskGraph, TaskInputs, TaskNode, TaskRunOutcome, Walker, WeightedExecutor,
    WorkerManager,
};
use luchta_types::{EnvSpec, PackageName, TaskDefinition, TaskId, TaskName, WorkerDefinition};
use luchta_workspace::{
    find_package_name_at, PackageGraph, PackageNode, WorkspaceDiscovery, YarnWorkspace,
};
use miette::{bail, Context, IntoDiagnostic, Result};
use owo_colors::{OwoColorize, Stream};
use serde::Deserialize;

use crate::build_lock;
use crate::cache_ctx::{build_current_state, resolver_for_task, PackageDirResolver};
use crate::cli::OutputMode;
use crate::lockfile_state::RevalidatedLockfile;
use crate::memory_pressure::MemoryMonitor;
use crate::progress::{ProgressOutput, ProgressReporter};
use crate::since::SinceAffected;
use crate::watch::registry::TaskWatchRegistry;
use crate::workspace_identity::WorkspaceIdentities;
use tokio_util::sync::CancellationToken;

mod admission;
mod dispatch;
mod input_stability;
mod output;
mod pause;
use dispatch::{
    build_command_map, dispatch_decision_result, dispatch_ready_task, dispatch_ready_task_async,
    CommandMap, DecisionTaskResult,
};
use input_stability::{
    check_input_stability, expand_cache_inputs, resolve_cache_inputs, resolve_cache_outputs,
    resolve_pre_execution_inputs, CacheInputResult, PreExecutionSnapshotRequest,
};
use pause::dispatch_loop;

pub(crate) mod setup;
use setup::{
    build_execution_resources, build_memory_pressure, report_run_outcome, BuildResourcesInputs,
    ExecutionResources,
};

/// User's task selection from CLI arguments.
///
/// Encapsulates the requested tasks, package filters, and top-level flag into a
/// single struct to reduce function argument counts and improve API ergonomics.
#[derive(Debug)]
pub(crate) struct TaskSelection<'a> {
    pub requested_tasks: &'a [String],
    pub packages: &'a [String],
    pub top_level: bool,
    pub since: Option<&'a str>,
}

/// Internal criteria for matching task nodes.
///
/// Pre-built from `TaskSelection` to avoid repeatedly passing the same arguments
/// to `collect_matching_task_ids` and `package_matches`.
pub(crate) struct SelectionCriteria<'a> {
    task_globs: &'a GlobSet,
    package_globs: &'a GlobSet,
    match_all_non_root_packages: bool,
    top_level: bool,
    since_affected: Option<&'a SinceAffected>,
}

#[derive(Debug)]
pub struct PreparedWorkspace {
    pub packages: Vec<PackageNode>,
    pub package_graph: PackageGraph,
    pub pipeline: HashMap<TaskName, TaskDefinition>,
    pub env: BTreeMap<String, EnvSpec>,
    pub task_graph: TaskGraph,
    pub workers: HashMap<String, WorkerDefinition>,
    pub max_weight: u32,
    /// Tasks excluded from the graph during the worker-mediated resolution
    /// phase (with their reasons), for CLI reporting.
    pub pruned: Vec<PrunedTask>,
    /// The set of pruned task ids, for validation tolerance in `check`.
    pub pruned_ids: HashSet<TaskId>,
    /// The resident worker manager used for resolution; reused for execution so
    /// resolve and run share the same worker processes.
    pub worker_manager: Arc<WorkerManager>,
    /// Global cache nonce from LuchtaConfig.cache.
    pub global_cache_nonce: Option<String>,
}

/// Read-only task planning facts shared with commands that inspect the graph
/// without executing it.
pub(crate) struct TaskAnalysis {
    pub(crate) invalid: HashMap<TaskId, String>,
    pub(crate) task_envs: HashMap<TaskId, BTreeMap<String, EnvSpec>>,
}

pub(crate) fn analyze_tasks(prepared: &PreparedWorkspace, workspace_root: &Path) -> TaskAnalysis {
    let CommandMap {
        commands: _,
        invalid,
        task_envs,
    } = build_command_map(
        &prepared.task_graph,
        &prepared.packages,
        workspace_root,
        &prepared.env,
        &prepared.workers,
        Some(&prepared.package_graph),
    );

    TaskAnalysis { invalid, task_envs }
}

enum SinceSelection {
    /// No affected packages — caller should no-op with exit 0.
    NoOp,
    /// Continue with optional since-impact filter (`None` when `--since` absent).
    Proceed(Option<SinceAffected>),
}

#[derive(Deserialize)]
struct WorkspaceRootPackageJson {
    workspaces: Option<serde_json::Value>,
}

/// Resolves the workspace root directory.
///
/// If `workspace_root` is explicitly provided (via `--workspace-root`), returns
/// its canonicalized form, or the path unchanged when it does not exist — later
/// stages report their own, more specific errors. Otherwise, walks upward from
/// the current working directory using `Path::ancestors()`, looking for the
/// first `package.json` with a non-None `workspaces` field.
///
/// If no workspace `package.json` is found during the walk, falls back to the current
/// working directory.
pub fn resolve_workspace_root(workspace_root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(workspace_root) = workspace_root {
        // Canonicalize explicit roots so every downstream consumer — config
        // script spawn, workspace discovery, gix repo discovery, `--since`
        // path matching — shares one absolute base. gix returns an absolute
        // worktree base, so a relative root would mix absolute and relative
        // bases and silently drop matches in `--since` filtering.
        //
        // `dunce` rather than `std::fs`: on Windows std returns a `\\?\`-
        // prefixed verbatim path while gix-discover simplifies paths with
        // dunce, so the two spellings would never share a prefix.
        match dunce::canonicalize(&workspace_root) {
            Ok(canonical) => return Ok(canonical),
            // A workspace root that does not exist keeps its raw spelling;
            // config loading and workspace discovery produce clearer errors.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(workspace_root)
            }
            Err(error) => {
                return Err(miette::miette!(
                    "failed to canonicalize workspace root {}: {error}",
                    workspace_root.display()
                ))
            }
        }
    }

    let cwd = std::env::current_dir().into_diagnostic()?;
    for ancestor in cwd.ancestors() {
        if has_workspaces_field(ancestor) {
            return Ok(ancestor.to_path_buf());
        }
    }

    Ok(cwd)
}

fn has_workspaces_field(path: &Path) -> bool {
    let package_json = match std::fs::read_to_string(path.join("package.json")) {
        Ok(package_json) => package_json,
        Err(_) => return false,
    };

    match serde_json::from_str::<WorkspaceRootPackageJson>(&package_json) {
        Ok(package_json) => package_json.workspaces.is_some(),
        Err(_) => false,
    }
}

/// Detects the implicit package filter based on the current working directory.
///
/// Walks upward from `cwd` toward `workspace_root`, looking for the first
/// `package.json` with a non-empty `name` field. Returns that name if found,
/// enabling CLI commands to automatically scope to the nearest package when
/// run from within a package subdirectory.
///
/// Returns `None` when:
/// - `cwd` equals `workspace_root` (at workspace root, no implicit filter)
/// - `cwd` is outside `workspace_root` (walk bounded by workspace root)
/// - No `package.json` with a valid `name` exists between `cwd` and `workspace_root`
///
/// Both paths are canonicalized before comparison to handle relative paths
/// correctly. If canonicalization fails on either path, returns `None`.
pub fn detect_implicit_package(cwd: &Path, workspace_root: &Path) -> Option<String> {
    // Canonicalize both paths to handle cases where workspace_root was passed
    // as a relative path. If either fails to canonicalize, return None gracefully.
    let cwd = cwd.canonicalize().ok()?;
    let workspace_root = workspace_root.canonicalize().ok()?;

    if cwd == workspace_root || !cwd.starts_with(&workspace_root) {
        return None;
    }

    for ancestor in cwd.ancestors() {
        if ancestor == workspace_root {
            break;
        }

        let package_name = find_package_name_at(&ancestor.join("package.json"));
        if package_name.is_some() {
            return package_name;
        }
    }

    None
}

/// Discovers the workspace, loads config, and builds the task graph after
/// running the worker-mediated resolution phase. `mode` controls how a worker
/// `Reject` is treated (run: warn+prune; check: error). The worker manager
/// created here is returned so callers reuse the same resident worker processes
/// for execution.
pub async fn prepare_workspace(
    workspace_root: &Path,
    mode: ResolveMode,
    max_weight_override: Option<u32>,
) -> Result<PreparedWorkspace> {
    let workspace = YarnWorkspace::new(workspace_root);
    let packages = workspace
        .discover()
        .map_err(|error| miette::miette!("workspace discovery failed: {}", error))?;
    let root_package = packages
        .iter()
        .find(|package| package.path == workspace_root)
        .map(|package| package.name.clone());
    let package_graph = PackageGraph::build_for_workspace(packages.clone(), workspace_root)
        .map_err(|error| miette::miette!("failed to build package graph: {}", error))?;
    let package_graph = if let Some(root_package) = root_package {
        package_graph.with_root_package(root_package)
    } else {
        package_graph
    };

    let config = crate::config::load_config(workspace_root)
        .await
        .wrap_err_with(|| format!("Failed to load config at {}", workspace_root.display()))?;
    let pipeline = config
        .tasks
        .into_iter()
        .map(|(name, definition)| (TaskName::from(name), definition))
        .collect::<HashMap<_, _>>();

    let worker_manager = Arc::new(
        WorkerManager::new(config.workers.clone())
            .with_workspace_root(workspace_root.to_path_buf())
            .with_resolve_timeout(crate::config::worker_resolve_timeout()),
    );
    let resolve_info = PackageResolveInfo::map_from_packages_with_root(&packages, workspace_root);
    let (task_graph, pruned) = TaskGraph::build_resolved(
        &package_graph,
        &pipeline,
        &resolve_info,
        &config.workers,
        worker_manager.as_ref(),
        mode,
    )
    .await
    .map_err(|error| miette::miette!("failed to build task graph: {}", error))?;
    let pruned_ids = pruned.iter().map(|entry| entry.task_id.clone()).collect();

    Ok(PreparedWorkspace {
        packages,
        package_graph,
        pipeline,
        env: config.env,
        task_graph,
        workers: config.workers,
        max_weight: max_weight_override.unwrap_or(config.concurrency.max_weight),
        pruned,
        pruned_ids,
        worker_manager,
        global_cache_nonce: config.cache.and_then(|c| c.cache_nonce),
    })
}

pub(crate) struct RunContext {
    pub(crate) package_nodes: Vec<PackageNode>,
    pub(crate) package_graph: PackageGraph,
    pub(crate) env: BTreeMap<String, EnvSpec>,
    pub(crate) task_graph: TaskGraph,
    pub(crate) workers: HashMap<String, WorkerDefinition>,
    pub(crate) max_weight: u32,
    pub(crate) pruned: Vec<PrunedTask>,
    pub(crate) worker_manager: Arc<WorkerManager>,
    /// Whether this run exclusively owns the `WorkerManager` and may shut it
    /// down on task failure (fast-stop). One-shot `luchta run` sets this `true`.
    /// Watch mode sets it `false`: the manager is shared and reused across build
    /// cycles, so a failed cycle must NOT call `shutdown_immediate()` (doing so
    /// would permanently poison the manager for the rest of the watch session).
    pub(crate) owns_worker_manager: bool,
    pub(crate) since_affected: Option<SinceAffected>,
    /// Global cache nonce from LuchtaConfig.cache.
    pub(crate) global_cache_nonce: Option<String>,
    /// Workspace root path.
    pub(crate) workspace_root: PathBuf,
    pub(crate) task_watch_registry: TaskWatchRegistry,
}

/// Outcome of a single execution cycle.
///
/// Returned by `run_cycle` so callers can determine whether the cycle
/// completed successfully, failed, or was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CycleOutcome {
    /// All tasks completed successfully.
    Success,
    /// One or more tasks failed.
    Failed,
    /// Cycle was cancelled before completion.
    Cancelled,
}

/// How a cycle ended.
#[derive(Debug)]
pub(crate) struct CycleReport {
    pub(crate) outcome: CycleOutcome,
    /// A failed task or a signal cut the cycle short.
    pub(crate) was_interrupted: bool,
    /// Requested tasks without a result for the current state of their inputs,
    /// because the cycle was cancelled or an input changed during it. Empty if a
    /// task failed.
    pub(crate) unfinished: HashSet<TaskId>,
}

/// Parameters for a single run cycle.
pub(crate) struct RunCycleParams<'a> {
    pub selection: &'a TaskSelection<'a>,
    pub since_affected: Option<&'a SinceAffected>,
    pub output: OutputMode,
    pub continue_on_failure: bool,
    pub no_cache: bool,
    pub memory_pressure_enabled: bool,
    /// Offer the subtask protocol to resident workers.
    pub worker_subtasks: bool,
}

pub struct RunTasksRequest<'a> {
    pub workspace_root: &'a Path,
    pub selection: &'a TaskSelection<'a>,
    pub output: OutputMode,
    pub continue_on_failure: bool,
    pub no_cache: bool,
    pub memory_pressure_enabled: bool,
    /// Offer the subtask protocol to resident workers.
    pub worker_subtasks: bool,
    pub max_weight_override: Option<u32>,
}

pub async fn run_tasks(request: RunTasksRequest<'_>) -> Result<()> {
    let RunTasksRequest {
        workspace_root,
        selection,
        output,
        continue_on_failure,
        no_cache,
        memory_pressure_enabled,
        worker_subtasks,
        max_weight_override,
    } = request;

    let cache_dir = resolve_cache_dir(workspace_root);
    let _build_lock = match build_lock::acquire(&cache_dir).await? {
        Some(lock) => lock,
        None => return Ok(()),
    };

    // Prepare the run context (handles empty packages / NoOp since early returns)
    let Some(run) = prepare_run_context(workspace_root, selection, max_weight_override).await?
    else {
        return Ok(());
    };

    // Execute one cycle using the shared run_cycle function
    let cancel_token = CancellationToken::new();
    let CycleReport {
        outcome,
        was_interrupted,
        ..
    } = run_cycle(
        &run,
        RunCycleParams {
            selection,
            since_affected: run.since_affected.as_ref(),
            output,
            continue_on_failure,
            no_cache,
            memory_pressure_enabled,
            worker_subtasks,
        },
        cancel_token,
    )
    .await?;

    // Shut down workers (the ONE place for one-shot `luchta run`)
    if was_interrupted {
        run.worker_manager.shutdown_immediate().await;
    } else {
        run.worker_manager.shutdown().await;
    }

    // Return error if failed
    if outcome == CycleOutcome::Failed {
        return Err(miette::Report::new(crate::outcome::TasksFailed));
    }

    Ok(())
}

async fn prepare_run_context(
    workspace_root: &Path,
    selection: &TaskSelection<'_>,
    max_weight_override: Option<u32>,
) -> Result<Option<RunContext>> {
    // Build session context (without since resolution)
    let mut run = match prepare_session_context(workspace_root, max_weight_override).await? {
        Some(r) => r,
        None => return Ok(None),
    };

    // Layer since resolution on top
    let since_affected = match resolve_since_selection(
        selection,
        workspace_root,
        &run.package_graph,
        &run.task_graph,
    )? {
        SinceSelection::NoOp => {
            // No-op: shut down workers (session-owned) to avoid leak
            run.worker_manager.shutdown().await;
            return Ok(None);
        }
        SinceSelection::Proceed(set) => set,
    };

    // Set since_affected for one-shot run
    run.since_affected = since_affected;

    Ok(Some(run))
}

/// Prepare a session context without `--since` resolution.
///
/// Builds package graph, task graph, workers; handles empty-packages early return.
/// Used by `WatchSession::new` and layered on by `prepare_run_context` for one-shot `luchta run`.
pub(crate) async fn prepare_session_context(
    workspace_root: &Path,
    max_weight_override: Option<u32>,
) -> Result<Option<RunContext>> {
    let PreparedWorkspace {
        packages,
        package_graph,
        pipeline: _,
        env,
        task_graph,
        workers,
        max_weight,
        pruned,
        pruned_ids: _,
        worker_manager,
        global_cache_nonce,
    } = prepare_workspace(workspace_root, ResolveMode::Run, max_weight_override).await?;

    if packages.is_empty() {
        println!(
            "{}",
            "No packages found in workspace"
                .if_supports_color(Stream::Stdout, |text| text.yellow())
        );
        // Resolution may have spawned resident workers; shut them down on this
        // early exit so we do not leak worker processes.
        worker_manager.shutdown().await;
        return Ok(None);
    }

    Ok(Some(RunContext {
        package_nodes: packages,
        package_graph,
        env,
        task_graph,
        workers,
        max_weight,
        pruned,
        worker_manager,
        owns_worker_manager: true,
        since_affected: None,
        global_cache_nonce,
        workspace_root: workspace_root.to_owned(),
        task_watch_registry: crate::watch::registry::empty_task_watch_registry(),
    }))
}

#[derive(Clone)]
struct DecisionContext {
    task_envs: Arc<HashMap<TaskId, BTreeMap<String, EnvSpec>>>,
    workspace_root: PathBuf,
    package_graph: Arc<PackageGraph>,
    /// Shared by all tasks of a run, and for `package_graph` only.
    workspace_identities: Arc<WorkspaceIdentities>,
    packages: Arc<Vec<PackageNode>>,
    task_graph: Arc<TaskGraph>,
    cache: Arc<Cache>,
    output_hashes: Arc<Mutex<HashMap<TaskId, [u8; 32]>>>,
    lockfile: Arc<RevalidatedLockfile>,
    /// Shared cache for cross-worktree cache hits. `None` if shared cache disabled.
    shared_cache: Option<Arc<SharedCache>>,
    /// Run-scoped directory listing cache shared across all task resolvers.
    listing_cache: Arc<ListingCache>,
    /// Workers map for nonce resolution.
    workers: Arc<HashMap<String, WorkerDefinition>>,
    /// Global cache nonce from LuchtaConfig.cache.
    global_cache_nonce: Option<String>,
    /// Environment nonce from LUCHTA_CACHE_NONCE (read once at startup).
    env_cache_nonce: Option<String>,
    /// Progress reporter, used to replay captured logs on shared-cache hits.
    reporter: Arc<ProgressReporter>,
    task_watch_registry: TaskWatchRegistry,
}

impl DecisionContext {
    fn resolve_task_nonce(&self, task_def: &TaskDefinition) -> Option<String> {
        let env_nonce = self.env_cache_nonce.as_deref();
        let global_nonce = self.global_cache_nonce.as_deref();
        let worker_nonce = task_def
            .worker
            .as_deref()
            .and_then(|w| self.workers.get(w))
            .and_then(|wd| wd.cache.as_ref())
            .and_then(|c| c.cache_nonce.as_deref());
        let task_nonce = task_def
            .cache
            .as_ref()
            .and_then(|c| c.cache_nonce.as_deref());

        crate::cache_nonce::resolve_cache_nonce(env_nonce, global_nonce, worker_nonce, task_nonce)
    }
}

/// Shared, read-only context the dispatch loop hands to each ready task.
struct DispatchContext<'a> {
    tasks_to_run: &'a HashSet<TaskId>,
    commands: &'a HashMap<TaskId, ExecutionRequest>,
    invalid: &'a HashMap<TaskId, String>,
    executor: &'a Arc<WeightedExecutor>,
    any_failed: &'a Arc<AtomicBool>,
    interrupted: &'a Arc<AtomicBool>,
    continue_on_failure: bool,
    no_cache: bool,
    /// See `RunContext::owns_worker_manager`. Gates fast-stop worker shutdown.
    owns_worker_manager: bool,
    worker_manager: &'a Arc<WorkerManager>,
    workspace_root: &'a Path,
    packages: &'a [PackageNode],
    task_graph: &'a TaskGraph,
    cache: &'a Arc<Cache>,
    output_hashes: &'a Arc<Mutex<HashMap<TaskId, [u8; 32]>>>,
    reporter: &'a Arc<ProgressReporter>,
    /// Shared cache for cross-worktree cache hits. `None` if shared cache disabled.
    shared_cache: Option<Arc<SharedCache>>,
    decision_ctx: DecisionContext,
}

struct TaskRunContext {
    executor: Arc<WeightedExecutor>,
    any_failed: Arc<AtomicBool>,
    interrupted: Arc<AtomicBool>,
    cache: Arc<Cache>,
    output_hashes: Arc<Mutex<HashMap<TaskId, [u8; 32]>>>,
    cache_write: Option<CacheWriteContext>,
    output_hash_record: Option<OutputHashRecordContext>,
    /// Shared cache for cross-worktree cache hits. `None` if shared cache disabled.
    shared_cache: Option<Arc<SharedCache>>,
    output: ProgressOutput,
}

#[derive(Clone)]
struct CacheDecisionContext {
    action: Decision,
    run_reason: RunReason,
}

struct CacheWriteContext {
    task_id: TaskId,
    task_def: TaskDefinition,
    inputs_from_worker: bool,
    package_path: PathBuf,
    /// Collects the dependency pairs again after the run, from the same
    /// package and by the same rules as the ones in `pkg_dep_hash`.
    package: PackageNode,
    lockfile: Arc<RevalidatedLockfile>,
    dep_outputs: BTreeMap<String, [u8; 32]>,
    task_spec_hash: [u8; 32],
    env_hash: [u8; 32],
    pkg_dep_hash: [u8; 32],
    start_unix_ms: u64,
    repo_root: PathBuf,
    source_pkg: PackageName,
    package_graph: Arc<PackageGraph>,
    /// The ones used for `pkg_dep_hash`, which are for `package_graph` only.
    workspace_identities: Arc<WorkspaceIdentities>,
    /// Resolved cache nonce string for this task.
    cache_nonce: Option<String>,
    decision: CacheDecisionContext,
    /// Registry of watched task inputs, updated when this task's record is built.
    task_watch_registry: TaskWatchRegistry,
    /// Pre-execution snapshot of resolved input files (content hashes).
    /// Captured lazily AFTER run decision but BEFORE task execution so skipped
    /// tasks avoid input hashing while executed tasks still get TOCTOU checks.
    pre_snapshot: Option<Vec<FileEntry>>,
    output: ProgressOutput,
    /// Told when an input changed while the task ran.
    reporter: Arc<ProgressReporter>,
}

impl CacheWriteContext {
    /// Capture pre-execution baseline for declared/resolved task inputs.
    ///
    /// `task_def.inputs` here is task's RESOLVED input set: any worker
    /// `Modify.inputs` returned during `TaskGraph::build_resolved` has already
    /// replaced declared config inputs by this point. Snapshotting them AFTER
    /// cache decision but BEFORE task runs gives every tracked input —
    /// worker-provided ones included — pre-execution baseline, so concurrent edit
    /// during execution is detected by post-run stability check.
    fn capture_pre_execution_snapshot(&mut self) {
        if self.pre_snapshot.is_some() {
            return;
        }

        self.pre_snapshot = Some(resolve_pre_execution_inputs(PreExecutionSnapshotRequest {
            inputs: (&self.task_def).into(),
            source_pkg: &self.source_pkg,
            package_graph: &self.package_graph,
            repo_root: &self.repo_root,
            task_id: &self.task_id,
            inputs_from_worker: self.inputs_from_worker,
            output: &self.output,
        }));
    }

    fn pre_snapshot(&self) -> &[FileEntry] {
        self.pre_snapshot.as_deref().unwrap_or(&[])
    }
}

/// What the task's selected dependencies resolve to, or why that couldn't be
/// worked out. The task then runs without a lookup.
type DependencyPairs = Result<Vec<(String, String)>, miette::Report>;

struct CacheStateContext {
    cache_package: CachePackageContextOwned,
    package: PackageNode,
    dep_outputs: BTreeMap<String, [u8; 32]>,
    pkg_dep_pairs: DependencyPairs,
    resolver: PackageDirResolver,
}

struct CachePackageContextOwned {
    package_path: PathBuf,
    package_name: PackageName,
}

struct CacheCurrentStateInput<'a> {
    task_def: &'a TaskDefinition,
    merged_env: &'a BTreeMap<String, EnvSpec>,
    nonce: Option<&'a str>,
    cache_context: &'a CacheStateContext,
}

#[derive(Clone)]
struct BuildRunRecordArgs<'a> {
    outcome: Option<&'a TaskRunOutcome>,
    succeeded: bool,
    end_unix_ms: u64,
    run_reason: Option<RunReason>,
}

struct OutputHashRecordContext {
    task_id: TaskId,
    package_path: PathBuf,
    /// Effective output patterns to hash. Initialized to the task's declared
    /// outputs and overridden by worker-detected outputs (when emitted) via
    /// [`Self::with_effective_patterns`] after the task runs.
    output_patterns: Vec<String>,
}

impl OutputHashRecordContext {
    /// Returns the context with its output patterns overridden by the worker's
    /// detected outputs when present, mirroring `effective_output_patterns`
    /// used by the cache-write path so uncached-dependency coupling hashes the
    /// same outputs a cached task would.
    fn with_effective_patterns(mut self, outcome: Option<&TaskRunOutcome>) -> Self {
        if let Some(detected) = outcome.and_then(|o| o.detected_outputs.clone()) {
            self.output_patterns = detected;
        }
        self
    }
}

/// Interval between progress updates.
///
/// Interactive terminals refresh the same line ten times per second. Redirected
/// output retains the existing five-second append-only cadence. Either default
/// can be overridden via `LUCHTA_PROGRESS_INTERVAL_MS`, primarily for tests.
fn progress_interval_duration(live_status: bool) -> Duration {
    let raw = std::env::var("LUCHTA_PROGRESS_INTERVAL_MS").ok();
    progress_interval_duration_from_value(live_status, raw.as_deref())
}

fn progress_interval_duration_from_value(live_status: bool, raw: Option<&str>) -> Duration {
    const LIVE_DEFAULT_MS: u64 = 100;
    const REDIRECTED_DEFAULT_MS: u64 = 5_000;
    let default_ms = if live_status {
        LIVE_DEFAULT_MS
    } else {
        REDIRECTED_DEFAULT_MS
    };
    let ms = raw
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&value| value > 0)
        .unwrap_or(default_ms);
    Duration::from_millis(ms)
}

/// Per-cycle finalization: wait on walker, NO worker shutdown.
///
/// Used by `run_cycle` to wait for the dispatch loop to complete without
/// shutting down the worker manager. The caller is responsible for shutdown.
async fn finalize_cycle(
    walker: Walker,
    receiver: Option<tokio::sync::mpsc::Receiver<ReadyTaskMessage>>,
    interrupted: bool,
) -> Result<()> {
    if interrupted || receiver.is_none() {
        // Dropping the receiver makes the walker's channel sends fail, so it
        // stops enqueueing new work and can wind down.
        drop(receiver);
    }

    walker
        .wait()
        .await
        .into_diagnostic()
        .wrap_err("walker task panicked")
}

/// Print the tasks in the order they would run, grouped into parallel "waves",
/// without executing anything. This is a diagnostic view into the task
/// dependency graph: every displayed task in a wave only depends on displayed
/// tasks in earlier waves, so all tasks within a wave could run concurrently.
pub async fn dry_run_tasks(workspace_root: &Path, selection: &TaskSelection<'_>) -> Result<()> {
    let PreparedWorkspace {
        packages: package_nodes,
        package_graph,
        pipeline: _,
        env,
        task_graph,
        workers,
        max_weight: _,
        pruned,
        pruned_ids: _,
        worker_manager,
        global_cache_nonce: _,
    } = prepare_workspace(workspace_root, ResolveMode::Run, None).await?;

    // Resolution may have spawned resident workers; shut them down once the
    // graph is built since dry-run executes nothing.
    worker_manager.shutdown().await;

    if package_nodes.is_empty() {
        println!(
            "{}",
            "No packages found in workspace"
                .if_supports_color(Stream::Stdout, |text| text.yellow())
        );
        return Ok(());
    }

    let since_affected =
        match resolve_since_selection(selection, workspace_root, &package_graph, &task_graph)? {
            SinceSelection::NoOp => return Ok(()),
            SinceSelection::Proceed(set) => set,
        };

    let tasks_to_run = collect_requested_subgraph(CollectSubgraphRequest {
        task_graph: &task_graph,
        selection,
        pruned: &pruned,
        since_affected: since_affected.as_ref(),
        expand_dependencies: true,
    })?;
    let CommandMap {
        commands,
        invalid,
        task_envs: _,
    } = build_command_map(
        &task_graph,
        &package_nodes,
        workspace_root,
        &env,
        &workers,
        Some(&package_graph),
    );

    let displayed_waves = compute_displayed_dry_run_waves(
        &task_graph,
        &tasks_to_run,
        &commands,
        &invalid,
        selection,
        Stream::Stdout,
    );
    let displayed_task_total: usize = displayed_waves.iter().map(Vec::len).sum();

    println!(
        "{} {} task(s) across {} wave(s) (tasks within a wave can run in parallel):",
        "dry-run:".if_supports_color(Stream::Stdout, |text| text.bold()),
        displayed_task_total,
        displayed_waves.len()
    );

    for (index, wave) in displayed_waves.iter().enumerate() {
        let wave_label = format!("Wave {}:", index + 1);
        println!(
            "\n{}",
            wave_label.if_supports_color(Stream::Stdout, |text| text.cyan().bold().to_string())
        );
        for (task_id, action) in wave {
            println!(
                "  {} {}",
                task_id
                    .to_string()
                    .if_supports_color(Stream::Stdout, |text| text.bold()),
                action
            );
        }
    }

    Ok(())
}

/// Build the dry-run wave plan as it should be *displayed*: each wave keeps only
/// the tasks worth showing (paired with their description), and waves left empty
/// by filtering are dropped so wave numbering stays gap-free. The underlying
/// execution topology in `compute_execution_waves` is unchanged — this only
/// shapes presentation.
fn compute_displayed_dry_run_waves(
    task_graph: &TaskGraph,
    tasks_to_run: &HashSet<TaskId>,
    commands: &HashMap<TaskId, ExecutionRequest>,
    invalid: &HashMap<TaskId, String>,
    selection: &TaskSelection<'_>,
    stream: Stream,
) -> Vec<Vec<(TaskId, String)>> {
    compute_execution_waves(task_graph, tasks_to_run)
        .into_iter()
        .map(|wave| {
            wave.into_iter()
                .filter_map(|task_id| {
                    describe_planned_action(&task_id, commands, invalid, selection, stream)
                        .map(|action| (task_id, action))
                })
                .collect()
        })
        .filter(|wave: &Vec<(TaskId, String)>| !wave.is_empty())
        .collect()
}

/// Describe what a task would do when executed, for dry-run output. Returns
/// `None` for uninteresting connector-only tasks that would be skipped (no
/// command, no config error) so they are hidden from the plan — the visibility
/// rule and the rendered text are derived from a single lookup (issue #133).
fn describe_planned_action(
    task_id: &TaskId,
    commands: &HashMap<TaskId, ExecutionRequest>,
    invalid: &HashMap<TaskId, String>,
    selection: &TaskSelection<'_>,
    stream: Stream,
) -> Option<String> {
    if let Some(message) = invalid.get(task_id) {
        return Some(format!(
            "{} ({})",
            "config error".if_supports_color(stream, |text| text.red()),
            message
        ));
    }

    if let Some(request) = commands.get(task_id) {
        let worker = request
            .worker
            .as_deref()
            .map(|name| format!("worker '{name}'"))
            .unwrap_or_else(|| "no worker".to_string());
        return Some(format!(
            "{} via {}",
            request
                .command
                .if_supports_color(stream, |text| text.dimmed()),
            worker.if_supports_color(stream, |text| text.dimmed())
        ));
    }

    // A top-level (`-T`) request explicitly targets workspace-root tasks; keep
    // such a root ordering task in the plan with a clear label rather than
    // dropping it as noise or printing a bare id.
    if selection.top_level && task_id.is_root() {
        return Some(
            "(ordering task)"
                .if_supports_color(stream, |text| text.dimmed())
                .to_string(),
        );
    }

    None
}

fn resolve_since_selection(
    selection: &TaskSelection<'_>,
    workspace_root: &Path,
    package_graph: &PackageGraph,
    task_graph: &TaskGraph,
) -> Result<SinceSelection> {
    let Some(since_ref) = selection.since else {
        return Ok(SinceSelection::Proceed(None));
    };

    let repo_root = crate::since::discover_repo_root(workspace_root)?;
    let affected = crate::since::since_affected(
        workspace_root,
        &repo_root,
        since_ref,
        package_graph,
        task_graph,
    )?;
    // An empty affected-package set means no package changed since the ref.
    // That is a no-op unless top-level (`-T`) tasks are requested: root tasks
    // without declared inputs always run under `-T`, and root tasks with
    // declared inputs may match the changed files, so the run proceeds with
    // the (possibly empty) package set and `package_matches` decides per task.
    // Without `-T`, root tasks can never be goals, so nothing can run.
    if affected.packages().is_empty() && !selection.top_level {
        println!(
            "{}",
            format!("No packages changed since {since_ref}; nothing to run.")
                .if_supports_color(Stream::Stdout, |text| text.yellow())
        );
        return Ok(SinceSelection::NoOp);
    }

    Ok(SinceSelection::Proceed(Some(affected)))
}
fn compute_longest_path_waves(
    task_graph: &TaskGraph,
    included_tasks: &HashSet<TaskId>,
) -> (HashMap<TaskId, usize>, usize) {
    // Resolve each task's wave by recursing through its dependencies. Memoize so
    // repeated dependencies are only computed once. The graph is acyclic
    // (validated during TaskGraph::build), so recursion terminates.
    fn resolve_depth(
        task_id: &TaskId,
        task_graph: &TaskGraph,
        included_tasks: &HashSet<TaskId>,
        wave_of: &mut HashMap<TaskId, usize>,
    ) -> usize {
        if let Some(&depth) = wave_of.get(task_id) {
            return depth;
        }

        let mut depth = 0;
        for dependency in task_graph.dependencies_of(task_id) {
            if !included_tasks.contains(&dependency.id) {
                continue;
            }
            let dependency_depth =
                resolve_depth(&dependency.id, task_graph, included_tasks, wave_of) + 1;
            depth = depth.max(dependency_depth);
        }

        wave_of.insert(task_id.clone(), depth);
        depth
    }

    if included_tasks.is_empty() {
        return (HashMap::new(), 0);
    }

    let mut wave_of: HashMap<TaskId, usize> = HashMap::with_capacity(included_tasks.len());
    let mut max_depth = 0;
    for task_id in included_tasks {
        let depth = resolve_depth(task_id, task_graph, included_tasks, &mut wave_of);
        max_depth = max_depth.max(depth);
    }

    (wave_of, max_depth + 1)
}

/// Compute runtime progress wave indices from full selected topology, then drop
/// uncounted tasks from returned stats map.
///
/// Longest-path depth is resolved over whole selected subgraph so ordering-only
/// connectors preserve real stage boundaries. Returned `wave_of` only includes
/// tasks that count toward runtime stats/progress via
/// `TaskDefinition::counts_in_progress()`. `total_waves` keeps full-topology wave
/// count, including waves that become empty after filtering, so runtime `🌊 X / Y`
/// stays aligned with dry-run numbering and can still reach `Y / Y` at completion.
fn compute_wave_indices(
    task_graph: &TaskGraph,
    tasks_to_run: &HashSet<TaskId>,
) -> (HashMap<TaskId, usize>, usize) {
    let (full_wave_of, total_waves) = compute_longest_path_waves(task_graph, tasks_to_run);
    let counted_wave_of = full_wave_of
        .into_iter()
        .filter(|(task_id, _)| {
            task_graph
                .task_definition(task_id)
                .is_some_and(TaskDefinition::counts_in_progress)
        })
        .collect();

    (counted_wave_of, total_waves)
}

/// Group selected tasks into ordered execution "waves" using longest-path
/// layering over full subgraph induced by `tasks_to_run`.
///
/// Dry-run lists selected tasks, not counted runtime stats, so ordering-only
/// connectors stay visible. Within each returned wave, task ids are sorted for
/// stable, readable output.
fn compute_execution_waves(
    task_graph: &TaskGraph,
    tasks_to_run: &HashSet<TaskId>,
) -> Vec<Vec<TaskId>> {
    let (wave_of, total_waves) = compute_longest_path_waves(task_graph, tasks_to_run);
    if total_waves == 0 {
        return Vec::new();
    }

    let mut waves: Vec<Vec<TaskId>> = vec![Vec::new(); total_waves];
    for (task_id, wave_index) in wave_of {
        waves[wave_index].push(task_id);
    }

    for wave in &mut waves {
        wave.sort_by_key(|task_id| task_id.to_string());
    }

    waves
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShutdownSignal {
    CtrlC,
    #[cfg(unix)]
    SigTerm,
}

impl ShutdownSignal {
    fn name(self) -> &'static str {
        match self {
            Self::CtrlC => "SIGINT (Ctrl-C)",
            #[cfg(unix)]
            Self::SigTerm => "SIGTERM",
        }
    }
}

fn shutdown_signal() -> Pin<Box<dyn Future<Output = Result<ShutdownSignal>> + Send>> {
    Box::pin(async {
        #[cfg(unix)]
        {
            let mut sigterm =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .into_diagnostic()
                    .wrap_err("failed to install SIGTERM handler")?;

            let signal = tokio::select! {
                result = tokio::signal::ctrl_c() => {
                    result.into_diagnostic().wrap_err("failed to install Ctrl-C handler")?;
                    ShutdownSignal::CtrlC
                }
                _ = sigterm.recv() => ShutdownSignal::SigTerm,
            };

            Ok(signal)
        }

        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c()
                .await
                .into_diagnostic()
                .wrap_err("failed to install Ctrl-C handler")?;
            Ok(ShutdownSignal::CtrlC)
        }
    })
}

pub(crate) fn build_globset(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            Glob::new(pattern).map_err(|error| {
                miette::miette!("invalid glob pattern '{}': {}", pattern, error)
            })?,
        );
    }
    builder
        .build()
        .into_diagnostic()
        .wrap_err("failed to build glob set")
}

pub(crate) struct CollectSubgraphRequest<'a> {
    pub task_graph: &'a TaskGraph,
    pub selection: &'a TaskSelection<'a>,
    pub pruned: &'a [PrunedTask],
    pub since_affected: Option<&'a SinceAffected>,
    pub expand_dependencies: bool,
}

pub(crate) fn collect_requested_subgraph(
    request: CollectSubgraphRequest<'_>,
) -> Result<HashSet<TaskId>> {
    let CollectSubgraphRequest {
        task_graph,
        selection,
        pruned,
        since_affected,
        expand_dependencies,
    } = request;
    let package_globs = build_globset(selection.packages)?;
    let task_globs = build_globset(selection.requested_tasks)?;
    let available_nodes: Vec<&TaskNode> = task_graph.nodes().collect();
    let matched_package_names =
        collect_matched_package_names(&available_nodes, selection.packages, &package_globs);

    if !selection.packages.is_empty() && matched_package_names.is_empty() {
        bail!(
            "No packages matched: [{}]. -p matches package names, not paths.",
            selection.packages.join(", ")
        );
    }

    let criteria = SelectionCriteria {
        task_globs: &task_globs,
        package_globs: &package_globs,
        match_all_non_root_packages: selection.packages.is_empty(),
        top_level: selection.top_level,
        since_affected,
    };

    let requested_ids = collect_matching_task_ids(&available_nodes, &criteria);

    let requested_task_names: HashSet<&str> = requested_ids
        .iter()
        .map(|task_id| task_id.task.as_str())
        .collect();
    let selection_prunes: Vec<PrunedTask> = available_nodes
        .iter()
        .filter(|node| !requested_ids.contains(&node.id))
        .filter(|node| package_matches(&node.id, &criteria))
        .filter(|node| {
            selection
                .requested_tasks
                .iter()
                .any(|requested| requested == node.id.task.as_str())
                || requested_task_names.contains(node.id.task.as_str())
        })
        .map(|node| PrunedTask {
            task_id: node.id.clone(),
            outcome: PruneOutcome::Pruned {
                reason: Some("not in requested subgraph".to_string()),
            },
        })
        .collect();
    let mut pruned_with_selection = Vec::with_capacity(pruned.len() + selection_prunes.len());
    pruned_with_selection.extend_from_slice(pruned);
    pruned_with_selection.extend(selection_prunes);

    validate_literal_task_requests(
        &requested_ids,
        selection,
        &pruned_with_selection,
        &criteria,
        &available_nodes,
    )?;

    if requested_ids.is_empty() && !all_literal_task_requests(selection.requested_tasks) {
        bail!(
            "No tasks matched filter: packages=[{}] tasks=[{}]",
            selection.packages.join(", "),
            selection.requested_tasks.join(", "),
        );
    }

    if expand_dependencies {
        Ok(expand_with_dependencies(task_graph, requested_ids))
    } else {
        Ok(requested_ids)
    }
}

/// The tasks a cycle was asked for, without their dependencies. Unlike
/// [`collect_requested_subgraph`], this doesn't report requests that match nothing.
fn requested_task_ids(
    task_graph: &TaskGraph,
    selection: &TaskSelection<'_>,
    since_affected: Option<&SinceAffected>,
) -> Result<HashSet<TaskId>> {
    let available_nodes: Vec<&TaskNode> = task_graph.nodes().collect();
    let criteria = SelectionCriteria {
        task_globs: &build_globset(selection.requested_tasks)?,
        package_globs: &build_globset(selection.packages)?,
        match_all_non_root_packages: selection.packages.is_empty(),
        top_level: selection.top_level,
        since_affected,
    };
    Ok(collect_matching_task_ids(&available_nodes, &criteria))
}

/// Whether `-p` and every literal task request still match something. If not,
/// [`collect_requested_subgraph`] returns an error, whatever else is requested.
pub(crate) fn all_requests_match(
    task_graph: &TaskGraph,
    selection: &TaskSelection<'_>,
    pruned: &[PrunedTask],
) -> Result<bool> {
    let available_nodes: Vec<&TaskNode> = task_graph.nodes().collect();
    let criteria = SelectionCriteria {
        task_globs: &build_globset(selection.requested_tasks)?,
        package_globs: &build_globset(selection.packages)?,
        match_all_non_root_packages: selection.packages.is_empty(),
        top_level: selection.top_level,
        since_affected: None,
    };
    let matched_packages =
        collect_matched_package_names(&available_nodes, selection.packages, criteria.package_globs);
    let requested_ids = collect_matching_task_ids(&available_nodes, &criteria);
    let has_only_a_note = |requested| {
        report_unmatched_request(requested, pruned, &criteria, &available_nodes).is_ok()
    };
    Ok(
        (selection.packages.is_empty() || !matched_packages.is_empty())
            && unmatched_literal_requests(&requested_ids, selection).all(has_only_a_note),
    )
}

/// Whether a watch cycle limited to `affected` packages has a requested task to
/// run because of them. Root tasks run in every such cycle, so one of those only
/// counts if it's from an affected package or depends on a task that is.
pub(crate) fn selects_requested_task(
    task_graph: &TaskGraph,
    selection: &TaskSelection<'_>,
    affected: &HashSet<PackageName>,
) -> Result<bool> {
    let since_affected = SinceAffected::from_packages(affected.clone());
    let requested = requested_task_ids(task_graph, selection, Some(&since_affected))?;
    let (root_tasks, package_tasks): (HashSet<_>, HashSet<_>) =
        requested.into_iter().partition(TaskId::is_root);
    let needed_at_root = expand_with_dependencies(task_graph, root_tasks);
    Ok(!package_tasks.is_empty()
        || needed_at_root
            .iter()
            .any(|id| affected.contains(&id.package)))
}

/// Adds every node whose task name matches `task_globs` and whose package scope
/// matches selection matrix, returning matched goal ids.
pub(crate) fn collect_matching_task_ids(
    available_nodes: &[&TaskNode],
    criteria: &SelectionCriteria<'_>,
) -> HashSet<TaskId> {
    available_nodes
        .iter()
        .filter(|node| criteria.task_globs.is_match(node.id.task.as_str()))
        .filter(|node| package_matches(&node.id, criteria))
        .map(|node| node.id.clone())
        .collect()
}

pub(crate) fn collect_matched_package_names(
    available_nodes: &[&TaskNode],
    packages: &[String],
    package_globs: &GlobSet,
) -> HashSet<PackageName> {
    if packages.is_empty() {
        return HashSet::new();
    }

    available_nodes
        .iter()
        .map(|node| &node.id)
        .filter(|task_id| !task_id.is_root())
        .map(|task_id| task_id.package.clone())
        .filter(|package_name| package_globs.is_match(package_name.as_str()))
        .collect()
}

pub(crate) fn package_matches(task_id: &TaskId, criteria: &SelectionCriteria<'_>) -> bool {
    let is_root = task_id.is_root();

    let matches_non_root_package = if criteria.match_all_non_root_packages {
        !is_root
    } else {
        !is_root && criteria.package_globs.is_match(task_id.package.as_str())
    };

    let base_match = match (criteria.top_level, criteria.match_all_non_root_packages) {
        (true, false) => matches_non_root_package || is_root,
        (true, true) => is_root,
        (false, false) => matches_non_root_package,
        (false, true) => !is_root,
    };

    // The `--since` filter is an additional intersection. A non-root task is
    // kept only if its package is in the affected set. A root/top-level task
    // is kept when it declares no inputs (historic bypass, so aggregate root
    // tasks still run); a root task that declares inputs is kept only when one
    // of those inputs matched a changed file.
    let passes_since = criteria.since_affected.is_none_or(|affected| {
        if is_root {
            affected.root_task_passes(&task_id.task)
        } else {
            affected.contains_package(&task_id.package)
        }
    });
    base_match && passes_since
}

pub(crate) fn is_literal_pattern(s: &str) -> bool {
    !s.contains(['*', '?', '[', ']', '{', '}', '!', '\\'])
}

fn validate_literal_task_requests(
    requested_ids: &HashSet<TaskId>,
    selection: &TaskSelection<'_>,
    pruned: &[PrunedTask],
    criteria: &SelectionCriteria<'_>,
    available_nodes: &[&TaskNode],
) -> Result<()> {
    for requested in unmatched_literal_requests(requested_ids, selection) {
        let note = report_unmatched_request(requested, pruned, criteria, available_nodes)?;
        println!("{note}");
    }
    Ok(())
}

fn unmatched_literal_requests<'a>(
    requested_ids: &'a HashSet<TaskId>,
    selection: &'a TaskSelection<'_>,
) -> impl Iterator<Item = &'a str> {
    let is_matched = |requested: &str| {
        requested_ids
            .iter()
            .any(|task_id| task_id.task.as_str() == requested)
    };
    selection
        .requested_tasks
        .iter()
        .map(String::as_str)
        .filter(|requested| is_literal_pattern(requested))
        .filter(move |requested| !is_matched(requested))
}

fn all_literal_task_requests(requested_tasks: &[String]) -> bool {
    !requested_tasks.is_empty()
        && requested_tasks
            .iter()
            .all(|requested| is_literal_pattern(requested))
}

/// Handles literal task request that matched no graph node. A task that survives
/// nowhere may have been pruned away during resolution (a normal, expected
/// outcome) — for which this returns a note to print — rather than never
/// existing, which is an error.
///
/// The pruned-away check honours the active package/scope filter: a pruned task
/// in a package excluded by `-p` (or at the wrong root scope) must not suppress
/// the "not found" error for the selected packages.
///
/// Package tasks and top-level (`#task`) tasks are separate namespaces. If the
/// request found nothing only because it targeted the wrong scope, the error is
/// replaced with an actionable hint (see [`wrong_scope_hint`]) instead of the
/// misleading bare "not found in task graph".
fn report_unmatched_request(
    requested: &str,
    pruned: &[PrunedTask],
    criteria: &SelectionCriteria<'_>,
    available_nodes: &[&TaskNode],
) -> Result<String> {
    let pruned_away = pruned.iter().any(|entry| {
        entry.task_id.task.as_str() == requested && package_matches(&entry.task_id, criteria)
    });
    if pruned_away {
        let note_label =
            "note:".if_supports_color(Stream::Stdout, |text| text.yellow().bold().to_string());
        return Ok(format!(
            "{note_label} task '{requested}' was pruned from every package during resolution; nothing to run"
        ));
    }

    if let Some(since_note) = filtered_by_since_note(requested, criteria, available_nodes) {
        return Ok(since_note);
    }

    if let Some(hint) = wrong_scope_hint(requested, criteria, available_nodes) {
        bail!("{}", hint);
    }

    bail!("task '{}' not found in task graph", requested);
}

/// A literal request that exists in the graph but matched nothing only because
/// `--since` excluded every occurrence: a clean "nothing to run" note, not a
/// misleading "not found" or wrong-scope error. This is the `--since` analog of
/// the resolution-prune note above and fires for package tasks (package not in
/// the affected set) and root tasks with declared inputs that matched no change.
fn filtered_by_since_note(
    requested: &str,
    criteria: &SelectionCriteria<'_>,
    available_nodes: &[&TaskNode],
) -> Option<String> {
    criteria.since_affected?;
    let without_since = SelectionCriteria {
        task_globs: criteria.task_globs,
        package_globs: criteria.package_globs,
        match_all_non_root_packages: criteria.match_all_non_root_packages,
        top_level: criteria.top_level,
        since_affected: None,
    };

    let filtered = available_nodes.iter().any(|node| {
        node.id.task.as_str() == requested
            && package_matches(&node.id, &without_since)
            && !package_matches(&node.id, criteria)
    });
    if !filtered {
        return None;
    }

    let note_label =
        "note:".if_supports_color(Stream::Stdout, |text| text.yellow().bold().to_string());
    Some(format!(
        "{note_label} task '{requested}' matched no task affected by --since; nothing to run"
    ))
}

/// A bare request (no `-T`) matched nothing, yet the name exists as a top-level
/// (`#task`) task and NOT as any package task. The user asked for a top-level
/// task without selecting the top-level scope. Requiring the name to be absent
/// as a package task keeps this from firing when a package filter (`-p`) simply
/// targets a package that lacks a task that lives in other packages.
fn requests_top_level_task_without_flag(
    criteria: &SelectionCriteria<'_>,
    exists_at_root: bool,
    exists_as_package_task: bool,
) -> bool {
    !criteria.top_level && exists_at_root && !exists_as_package_task
}

/// A `-T` request across all packages (no `-p`) matched nothing, yet the name
/// exists as a package task. The user passed `-T` for a package task name.
fn requests_package_task_with_top_level_flag(
    criteria: &SelectionCriteria<'_>,
    exists_as_package_task: bool,
) -> bool {
    criteria.top_level && criteria.match_all_non_root_packages && exists_as_package_task
}

/// Detects a literal task request that matched nothing only because it targeted
/// the wrong scope. Package tasks (`task`) and top-level tasks (`#task`) are
/// separate namespaces, so a bare request never sees top-level tasks and `-T`
/// only sees top-level tasks.
///
/// - Without `-T`, when the name exists only as a top-level task: suggest `-T`.
/// - With bare `-T`, when the name exists only as a package task: suggest
///   dropping `-T` (or adding `-p`).
///
/// Returns `None` (falling back to the plain "not found" error) for any other
/// case, including package-filter mismatches, which have their own messaging.
///
/// # `available_nodes` is the full unfiltered graph
///
/// `available_nodes` comes from `task_graph.nodes().collect()` — the complete
/// workspace graph, NOT filtered by `-p`. Scope detection therefore inspects
/// task existence across ALL packages, not just those matching the package
/// filter. This matters because a task may exist both at the root and in some
/// packages; a `-p` filter targeting a package without the task should NOT
/// trigger the `-T` hint when the task exists as a package task elsewhere.
fn wrong_scope_hint(
    requested: &str,
    criteria: &SelectionCriteria<'_>,
    available_nodes: &[&TaskNode],
) -> Option<String> {
    let exists_at_root = available_nodes
        .iter()
        .any(|node| node.id.is_root() && node.id.task.as_str() == requested);
    let exists_as_package_task = available_nodes
        .iter()
        .any(|node| !node.id.is_root() && node.id.task.as_str() == requested);

    if requests_top_level_task_without_flag(criteria, exists_at_root, exists_as_package_task) {
        return Some(format!(
            "task '{requested}' is a top-level task; pass -T/--top-level to select it"
        ));
    }

    if requests_package_task_with_top_level_flag(criteria, exists_as_package_task) {
        return Some(format!(
            "task '{requested}' is a package task, not a top-level task; drop -T (or pass -p <package>) to select it"
        ));
    }

    None
}

/// Expands the seed task ids to include all of their transitive dependencies.
fn expand_with_dependencies(task_graph: &TaskGraph, seed: HashSet<TaskId>) -> HashSet<TaskId> {
    let mut to_visit: Vec<TaskId> = seed.iter().cloned().collect();
    let mut included = seed;

    while let Some(task_id) = to_visit.pop() {
        for dependency in task_graph.dependencies_of(&task_id) {
            if included.insert(dependency.id.clone()) {
                to_visit.push(dependency.id.clone());
            }
        }
    }

    included
}

fn compute_prefix_width(task_graph: &TaskGraph, tasks_to_run: &HashSet<TaskId>) -> usize {
    task_graph
        .nodes()
        .filter(|node| tasks_to_run.contains(&node.id))
        .map(|node| node.id.to_string().len())
        .max()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use luchta_test_support::require_nextest;
    use luchta_types::{DependsOn, EnvSpec};
    use std::sync::Mutex;

    /// Process-wide lock to serialize env-mutating tests.
    /// Prevents races when multiple tests use set_var/remove_var concurrently.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    /// Guard that restores an environment variable to its prior value on drop.
    /// Captures the current value on construction (if any) and restores it
    /// (or removes if it was absent) when dropped, even on panic.
    struct EnvVarGuard {
        name: &'static str,
        prior: Option<String>,
    }

    impl EnvVarGuard {
        /// Set an env var and return a guard that will restore the prior value.
        fn set(name: &'static str, value: &str) -> Self {
            let prior = std::env::var(name).ok();
            std::env::set_var(name, value);
            Self { name, prior }
        }

        /// Remove an env var and return a guard that will restore the prior value.
        fn remove(name: &'static str) -> Self {
            let prior = std::env::var(name).ok();
            std::env::remove_var(name);
            Self { name, prior }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            if let Some(ref value) = self.prior {
                std::env::set_var(self.name, value);
            } else {
                std::env::remove_var(self.name);
            }
        }
    }

    #[test]
    fn late_interruption_discards_instead_of_draining_remote_work() {
        let interrupted = AtomicBool::new(false);
        assert!(!should_abort_remote(false, &interrupted));

        // A detached task can report interruption while finalization drains
        // the walker, after the cycle's first remote-abort decision.
        interrupted.store(true, Ordering::SeqCst);
        let discards = std::cell::Cell::new(0);
        let finishes = std::cell::Cell::new(0);
        finish_or_discard_remote_work(
            should_abort_remote(false, &interrupted),
            || discards.set(discards.get() + 1),
            || finishes.set(finishes.get() + 1),
        );

        assert_eq!(discards.get(), 1);
        assert_eq!(finishes.get(), 0);
    }

    #[tokio::test]
    async fn prepare_workspace_sets_root_package_from_workspace_root_package_json() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        std::fs::create_dir_all(temp_dir.path().join("packages/app")).expect("create package dir");
        std::fs::write(
            temp_dir.path().join("package.json"),
            r#"{
                "name": "root",
                "private": true,
                "workspaces": ["packages/*"]
            }"#,
        )
        .expect("write root package.json");
        std::fs::write(
            temp_dir.path().join("packages/app/package.json"),
            r#"{
                "name": "@repo/app"
            }"#,
        )
        .expect("write app package.json");
        std::fs::write(
            temp_dir.path().join("luchta-config.js"),
            "#!/usr/bin/env node\nconsole.log('{}');\n",
        )
        .expect("write config");

        let prepared = prepare_workspace(temp_dir.path(), ResolveMode::Run, None)
            .await
            .expect("prepare workspace");

        assert_eq!(
            prepared.package_graph.root_package(),
            Some(&PackageName::from("root"))
        );
    }

    fn make_task_def(env: std::collections::BTreeMap<String, EnvSpec>) -> TaskDefinition {
        TaskDefinition {
            env,
            ..TaskDefinition::default()
        }
    }

    fn build_test_task_graph(
        depends_on: impl Fn(TaskName) -> Vec<luchta_types::DependsOn>,
    ) -> TaskGraph {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        for (package, dependencies) in [
            ("@repo/a", vec!["@repo/b"]),
            ("@repo/b", vec!["@repo/c"]),
            ("@repo/c", Vec::new()),
        ] {
            let package_dir = temp_dir
                .path()
                .join("packages")
                .join(package.trim_start_matches("@repo/"));
            std::fs::create_dir_all(&package_dir).expect("create package dir");
            std::fs::write(
                package_dir.join("package.json"),
                serde_json::json!({
                    "name": package,
                    "version": "1.0.0",
                    "dependencies": dependencies
                        .into_iter()
                        .map(|name| (name.to_string(), serde_json::Value::String("1.0.0".to_string())))
                        .collect::<serde_json::Map<_, _>>(),
                })
                .to_string(),
            )
            .expect("write package manifest");
        }

        let package_graph = PackageGraph::build(vec![
            PackageNode::new(
                PackageName::from("@repo/a"),
                temp_dir.path().join("packages/a"),
            ),
            PackageNode::new(
                PackageName::from("@repo/b"),
                temp_dir.path().join("packages/b"),
            ),
            PackageNode::new(
                PackageName::from("@repo/c"),
                temp_dir.path().join("packages/c"),
            ),
        ])
        .expect("build package graph");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: depends_on(TaskName::from("build")),
                worker: Some("test-worker".to_string()),
                ..TaskDefinition::default()
            },
        )]);

        TaskGraph::build(&package_graph, &pipeline).expect("build task graph")
    }

    fn assert_wave_lookup(wave_of: &HashMap<TaskId, usize>, expected: &[(&str, &str, usize)]) {
        assert_eq!(wave_of.len(), expected.len());
        for &(package, task, wave) in expected {
            assert_eq!(wave_of[&TaskId::new(package, task)], wave);
        }
    }

    #[test]
    fn compute_wave_indices_covers_every_selected_task() {
        let task_graph = build_test_task_graph(|task_name| {
            vec![luchta_types::DependsOn::DirectUpstream(task_name)]
        });
        let tasks_to_run = HashSet::from([
            TaskId::new("@repo/a", "build"),
            TaskId::new("@repo/b", "build"),
            TaskId::new("@repo/c", "build"),
        ]);

        let (wave_of, total_waves) = compute_wave_indices(&task_graph, &tasks_to_run);

        assert_eq!(total_waves, 3);
        assert_wave_lookup(
            &wave_of,
            &[
                ("@repo/c", "build", 0),
                ("@repo/b", "build", 1),
                ("@repo/a", "build", 2),
            ],
        );
    }

    #[test]
    fn compute_wave_indices_excludes_no_worker_tasks_and_empty_waves() {
        let (task_graph, tasks_to_run) = no_worker_connector_plan();

        let (wave_of, total_waves) = compute_wave_indices(&task_graph, &tasks_to_run);

        assert_eq!(total_waves, 4);
        assert_wave_lookup(
            &wave_of,
            &[("@repo/app", "build", 1), ("@repo/app", "test", 3)],
        );
    }

    #[test]
    fn compute_execution_waves_keeps_no_worker_connectors_in_dry_run_plan() {
        let (task_graph, tasks_to_run) = no_worker_connector_plan();

        let waves = compute_execution_waves(&task_graph, &tasks_to_run);

        assert_eq!(waves.len(), 4);
        assert_eq!(waves[0], vec![TaskId::new("@repo/app", "noop-root")]);
        assert_eq!(waves[1], vec![TaskId::new("@repo/app", "build")]);
        assert_eq!(waves[2], vec![TaskId::new("@repo/app", "noop-mid")]);
        assert_eq!(waves[3], vec![TaskId::new("@repo/app", "test")]);
    }

    #[test]
    fn describe_planned_action_hides_non_root_no_command_task() {
        let task_id = TaskId::new("@repo/app", "noop");
        let commands: HashMap<TaskId, ExecutionRequest> = HashMap::new();
        let invalid: HashMap<TaskId, String> = HashMap::new();
        let selection = TaskSelection {
            requested_tasks: &[],
            packages: &[],
            top_level: false,
            since: None,
        };

        assert_eq!(
            describe_planned_action(&task_id, &commands, &invalid, &selection, Stream::Stdout),
            None,
            "a no-command, non-root task must be hidden from the dry-run plan"
        );
    }

    #[test]
    fn describe_planned_action_labels_top_level_root_ordering_task() {
        // `-T` explicitly targets workspace-root tasks; a root ordering task
        // with no command must stay visible with a clear label, not a bare id.
        let task_id = TaskId::new(luchta_types::ROOT_PACKAGE_NAME, "build");
        assert!(task_id.is_root(), "root package name denotes a root task");
        let commands: HashMap<TaskId, ExecutionRequest> = HashMap::new();
        let invalid: HashMap<TaskId, String> = HashMap::new();
        let selection = TaskSelection {
            requested_tasks: &[],
            packages: &[],
            top_level: true,
            since: None,
        };

        let action =
            describe_planned_action(&task_id, &commands, &invalid, &selection, Stream::Stdout)
                .expect("top-level root ordering task should be shown");
        assert!(
            action.contains("(ordering task)"),
            "top-level root ordering task should be labeled, got: {action}"
        );
    }

    #[test]
    fn describe_planned_action_keeps_config_error_visible() {
        let task_id = TaskId::new("@repo/app", "check");
        let commands: HashMap<TaskId, ExecutionRequest> = HashMap::new();
        let mut invalid: HashMap<TaskId, String> = HashMap::new();
        invalid.insert(
            task_id.clone(),
            "defines a command but no worker".to_string(),
        );
        let selection = TaskSelection {
            requested_tasks: &[],
            packages: &[],
            top_level: false,
            since: None,
        };

        let action =
            describe_planned_action(&task_id, &commands, &invalid, &selection, Stream::Stdout)
                .expect("config-error task should stay visible");
        assert!(
            action.contains("config error"),
            "config-error task should be labeled as such, got: {action}"
        );
    }

    #[test]
    fn compute_wave_indices_counts_command_without_worker_config_error() {
        let package = "@repo/app";
        let task_graph = package_task_graph(
            vec![(package, "packages/app", Vec::new())],
            vec![
                task_entry("build", Vec::new()),
                (
                    TaskName::from("misconfigured"),
                    TaskDefinition {
                        depends_on: vec![DependsOn::SamePackage(TaskName::from("build"))],
                        command: Some("echo nope".to_string()),
                        ..TaskDefinition::default()
                    },
                ),
            ],
        );
        let tasks_to_run = HashSet::from([
            TaskId::new(package, "build"),
            TaskId::new(package, "misconfigured"),
        ]);

        let (wave_of, total_waves) = compute_wave_indices(&task_graph, &tasks_to_run);

        assert_eq!(total_waves, 2);
        assert_wave_lookup(
            &wave_of,
            &[(package, "build", 0), (package, "misconfigured", 1)],
        );
    }

    #[test]
    fn compute_wave_indices_allows_all_uncounted_selection_with_zero_counters() {
        let package = "@repo/app";
        let task_graph = package_task_graph(
            vec![(package, "packages/app", Vec::new())],
            vec![
                no_worker_task_entry("noop-root", Vec::new()),
                no_worker_task_entry(
                    "noop-leaf",
                    vec![DependsOn::SamePackage(TaskName::from("noop-root"))],
                ),
            ],
        );
        let tasks_to_run = HashSet::from([
            TaskId::new(package, "noop-root"),
            TaskId::new(package, "noop-leaf"),
        ]);

        let (wave_of, total_waves) = compute_wave_indices(&task_graph, &tasks_to_run);

        assert!(wave_of.is_empty());
        assert_eq!(total_waves, 2);
    }

    fn matching_scope_task_graph() -> TaskGraph {
        package_task_graph(
            vec![("@repo/pkg", "packages/pkg", Vec::new())],
            vec![
                task_entry("build", Vec::new()),
                task_entry("#build", Vec::new()),
            ],
        )
    }

    fn package_task_graph(
        packages: Vec<(&str, &str, Vec<&str>)>,
        tasks: Vec<(TaskName, TaskDefinition)>,
    ) -> TaskGraph {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let mut package_nodes = Vec::new();

        for (package_name, relative_dir, dependencies) in packages {
            let package_dir = temp_dir.path().join(relative_dir);
            std::fs::create_dir_all(&package_dir).expect("create package dir");
            std::fs::write(
                package_dir.join("package.json"),
                serde_json::json!({
                    "name": package_name,
                    "version": "1.0.0",
                    "dependencies": dependencies
                        .into_iter()
                        .map(|name| {
                            (
                                name.to_string(),
                                serde_json::Value::String("1.0.0".to_string()),
                            )
                        })
                        .collect::<serde_json::Map<_, _>>(),
                })
                .to_string(),
            )
            .expect("write package manifest");
            package_nodes.push(PackageNode::new(
                PackageName::from(package_name),
                package_dir,
            ));
        }

        let package_graph = PackageGraph::build(package_nodes).expect("build package graph");
        let pipeline = HashMap::from_iter(tasks);

        TaskGraph::build(&package_graph, &pipeline).expect("build task graph")
    }

    fn task_entry(name: &str, depends_on: Vec<DependsOn>) -> (TaskName, TaskDefinition) {
        test_task_entry(name, depends_on, true)
    }

    fn no_worker_task_entry(name: &str, depends_on: Vec<DependsOn>) -> (TaskName, TaskDefinition) {
        test_task_entry(name, depends_on, false)
    }

    fn test_task_entry(
        name: &str,
        depends_on: Vec<DependsOn>,
        has_worker: bool,
    ) -> (TaskName, TaskDefinition) {
        (
            TaskName::from(name),
            TaskDefinition {
                depends_on,
                worker: has_worker.then(|| "test-worker".to_string()),
                ..TaskDefinition::default()
            },
        )
    }

    fn no_worker_connector_plan() -> (TaskGraph, HashSet<TaskId>) {
        let package = "@repo/app";
        let task_graph = package_task_graph(
            vec![(package, "packages/app", Vec::new())],
            vec![
                no_worker_task_entry("noop-root", Vec::new()),
                task_entry(
                    "build",
                    vec![DependsOn::SamePackage(TaskName::from("noop-root"))],
                ),
                no_worker_task_entry(
                    "noop-mid",
                    vec![DependsOn::SamePackage(TaskName::from("build"))],
                ),
                task_entry(
                    "test",
                    vec![DependsOn::SamePackage(TaskName::from("noop-mid"))],
                ),
            ],
        );
        let tasks_to_run = HashSet::from([
            TaskId::new(package, "noop-root"),
            TaskId::new(package, "build"),
            TaskId::new(package, "noop-mid"),
            TaskId::new(package, "test"),
        ]);

        (task_graph, tasks_to_run)
    }

    fn package_selection_task_graph() -> TaskGraph {
        package_task_graph(
            vec![
                ("@repo/app", "packages/app", vec!["@repo/api"]),
                ("@repo/api", "packages/api", Vec::new()),
                ("pkg-foo", "packages/pkg-foo", Vec::new()),
                ("pkg-bar", "packages/pkg-bar", Vec::new()),
            ],
            vec![
                task_entry(
                    "build",
                    vec![DependsOn::DirectUpstream(TaskName::from("build"))],
                ),
                task_entry("build-lib", Vec::new()),
                task_entry(
                    "test",
                    vec![DependsOn::SamePackage(TaskName::from("build"))],
                ),
                task_entry(
                    "test:e2e",
                    vec![DependsOn::SamePackage(TaskName::from("build"))],
                ),
                task_entry("#build", Vec::new()),
            ],
        )
    }

    fn goal_model_prereq_task_graph() -> TaskGraph {
        package_task_graph(
            vec![
                ("@repo/app", "packages/app", vec!["@repo/api"]),
                ("@repo/api", "packages/api", Vec::new()),
            ],
            vec![
                task_entry(
                    "build",
                    vec![DependsOn::Specific(TaskId::new("@repo/api", "codegen"))],
                ),
                task_entry("codegen", Vec::new()),
            ],
        )
    }

    #[test]
    fn collect_matching_task_ids_excludes_root_tasks_by_default() {
        let task_graph = matching_scope_task_graph();
        let available_nodes: Vec<&TaskNode> = task_graph.nodes().collect();
        let task_globs = build_globset(&["build".to_string()]).expect("build task globs");
        let package_globs = build_globset(&[]).expect("build package globs");

        let criteria = SelectionCriteria {
            task_globs: &task_globs,
            package_globs: &package_globs,
            match_all_non_root_packages: true,
            top_level: false,
            since_affected: None,
        };

        let requested_ids = collect_matching_task_ids(&available_nodes, &criteria);

        assert_eq!(
            requested_ids,
            HashSet::from([TaskId::new("@repo/pkg", "build")])
        );
    }

    #[test]
    fn collect_matching_task_ids_selects_only_root_tasks_for_top_level() {
        let task_graph = matching_scope_task_graph();
        let available_nodes: Vec<&TaskNode> = task_graph.nodes().collect();
        let task_globs = build_globset(&["build".to_string()]).expect("build task globs");
        let package_globs = build_globset(&[]).expect("build package globs");

        let criteria = SelectionCriteria {
            task_globs: &task_globs,
            package_globs: &package_globs,
            match_all_non_root_packages: true,
            top_level: true,
            since_affected: None,
        };

        let requested_ids = collect_matching_task_ids(&available_nodes, &criteria);

        assert_eq!(
            requested_ids,
            HashSet::from([TaskId::new("//root", "build")])
        );
    }

    #[path = "run_selection_matrix_tests.rs"]
    mod run_selection_matrix_tests;

    #[test]
    fn build_globset_reports_invalid_pattern() {
        let error = build_globset(&["[".to_string()]).expect_err("invalid glob must fail");
        let message = error.to_string();

        assert!(message.contains("invalid glob pattern '['"));
        assert!(message.contains("["));
    }

    fn collect_requested_for_test(
        task_graph: &TaskGraph,
        selection: TaskSelection<'_>,
        expand_dependencies: bool,
    ) -> miette::Result<HashSet<TaskId>> {
        collect_requested_subgraph(CollectSubgraphRequest {
            task_graph,
            selection: &selection,
            pruned: &[],
            since_affected: None,
            expand_dependencies,
        })
    }

    /// `app` runs `api#codegen` first without depending on `api` as a package.
    fn codegen_task_graph() -> TaskGraph {
        let codegen = || vec![DependsOn::Specific(TaskId::new("api", "codegen"))];
        package_task_graph(
            vec![
                ("app", "packages/app", Vec::new()),
                ("api", "packages/api", Vec::new()),
            ],
            vec![
                task_entry("app#build", codegen()),
                task_entry("api#codegen", Vec::new()),
                task_entry("#all", codegen()),
                task_entry("#lint", Vec::new()),
            ],
        )
    }

    #[test]
    fn selects_requested_task_matches_what_a_cycle_would_run() {
        let task_graph = codegen_task_graph();
        let selects = |task: &str, package: Option<&str>, top_level, affected: &str| {
            let requested_tasks = [task.to_string()];
            let packages: Vec<_> = package.map(str::to_string).into_iter().collect();
            let selection = TaskSelection {
                requested_tasks: &requested_tasks,
                packages: &packages,
                top_level,
                since: None,
            };
            selects_requested_task(&task_graph, &selection, &HashSet::from([affected.into()]))
                .expect("valid request")
        };
        for (task, package, top_level, affected, expected) in [
            ("build", None, false, "app", true),
            // Selection goes by package, not by task dependencies.
            ("build", None, false, "api", false),
            ("b*", Some("a*"), false, "app", true),
            ("*", Some("app"), false, "api", false),
            // A root task runs in every cycle, so there they count.
            ("all", None, true, "api", true),
            ("all", None, true, "app", false),
            ("lint", None, true, "api", false),
            ("lint", None, true, luchta_types::ROOT_PACKAGE_NAME, true),
            ("*", Some("app"), true, "api", true),
            ("lint", None, false, luchta_types::ROOT_PACKAGE_NAME, false),
        ] {
            assert_eq!(
                selects(task, package, top_level, affected),
                expected,
                "{task} -p {package:?} -T {top_level}, {affected} affected"
            );
        }
    }

    #[test]
    fn unfinished_tasks_are_the_requested_ones_without_an_up_to_date_result() {
        let task_graph = codegen_task_graph();
        let [build, codegen, lint] = [
            ("app", "build"),
            ("api", "codegen"),
            (luchta_types::ROOT_PACKAGE_NAME, "lint"),
        ]
        .map(|(package, task)| TaskId::new(package, task));
        let requested = || HashSet::from([build.clone(), lint.clone()]);
        let reporter = ProgressReporter::new(OutputMode::Default, HashMap::new(), 0);
        let unfinished =
            |was_cancelled| unfinished_tasks(&task_graph, requested(), &reporter, was_cancelled);

        reporter.task_finished_uncounted(&build);
        assert_eq!(unfinished(true), HashSet::from([lint.clone()]));
        // Without a cancellation, a task that didn't finish was pruned.
        assert_eq!(unfinished(false), HashSet::new());
        reporter.task_outdated(&codegen);
        assert_eq!(unfinished(false), HashSet::from([build.clone()]));
        assert_eq!(unfinished(true), requested());
    }

    #[test]
    fn all_requests_match_unless_a_literal_task_or_the_packages_are_gone() {
        let task_graph = codegen_task_graph();
        let pruned = [PrunedTask {
            task_id: TaskId::new("app", "test"),
            outcome: PruneOutcome::Pruned { reason: None },
        }];
        for (tasks, package, expected) in [
            (vec!["build", "codegen"], None, true),
            (vec!["build", "test"], None, true),
            (vec!["build", "gone"], None, false),
            (vec!["build"], Some("gone"), false),
        ] {
            let requested_tasks: Vec<_> = tasks.iter().map(ToString::to_string).collect();
            let packages: Vec<_> = package.map(str::to_string).into_iter().collect();
            let selection = TaskSelection {
                requested_tasks: &requested_tasks,
                packages: &packages,
                top_level: false,
                since: None,
            };
            assert_eq!(
                all_requests_match(&task_graph, &selection, &pruned).expect("valid request"),
                expected,
                "{tasks:?} -p {package:?}"
            );
        }
    }

    #[test]
    fn collect_requested_subgraph_returns_empty_for_multiple_pruned_literal_tasks() {
        let task_graph = package_selection_task_graph();
        let requested_tasks = vec!["lint".to_string(), "typecheck".to_string()];
        let selection = TaskSelection {
            requested_tasks: &requested_tasks,
            packages: &[],
            top_level: false,
            since: None,
        };
        let pruned = vec![
            PrunedTask {
                task_id: TaskId::new("@repo/app", "lint"),
                outcome: PruneOutcome::Pruned { reason: None },
            },
            PrunedTask {
                task_id: TaskId::new("@repo/app", "typecheck"),
                outcome: PruneOutcome::Pruned { reason: None },
            },
        ];

        let requested = collect_requested_subgraph(CollectSubgraphRequest {
            task_graph: &task_graph,
            selection: &selection,
            pruned: &pruned,
            since_affected: None,
            expand_dependencies: true,
        })
        .expect("multiple pruned literal tasks should be a successful no-op");

        assert!(requested.is_empty());
    }

    #[test]
    fn collect_requested_subgraph_bare_request_still_errors() {
        let task_graph = package_selection_task_graph();
        let error = collect_requested_for_test(
            &task_graph,
            TaskSelection {
                requested_tasks: &[],
                packages: &[],
                top_level: false,
                since: None,
            },
            true,
        )
        .expect_err("bare request should fail the catch-all guard");

        assert!(error.to_string().contains("No tasks matched filter"));
    }

    #[test]
    fn collect_requested_subgraph_single_unknown_literal_still_errors() {
        let task_graph = package_selection_task_graph();
        let error = collect_requested_for_test(
            &task_graph,
            TaskSelection {
                requested_tasks: &["does-not-exist".to_string()],
                packages: &[],
                top_level: false,
                since: None,
            },
            true,
        )
        .expect_err("unknown literal should fail validation");

        assert!(error
            .to_string()
            .contains("task 'does-not-exist' not found in task graph"));
    }

    #[test]
    fn collect_requested_subgraph_expands_prereqs_in_unmatched_package() {
        let task_graph = goal_model_prereq_task_graph();

        let requested = collect_requested_for_test(
            &task_graph,
            TaskSelection {
                requested_tasks: &["build".to_string()],
                packages: &["@repo/app".to_string()],
                top_level: false,
                since: None,
            },
            true,
        )
        .expect("collect requested");

        assert!(requested.contains(&TaskId::new("@repo/app", "build")));
        assert!(requested.contains(&TaskId::new("@repo/api", "codegen")));
    }

    #[test]
    fn collect_requested_subgraph_without_dependency_expansion_returns_only_direct_matches() {
        let task_graph = package_task_graph(
            vec![
                ("@repo/a", "packages/a", vec!["@repo/b"]),
                ("@repo/b", "packages/b", Vec::new()),
            ],
            vec![
                task_entry(
                    "build",
                    vec![luchta_types::DependsOn::DirectUpstream(TaskName::from(
                        "codegen",
                    ))],
                ),
                task_entry("bundle", Vec::new()),
                task_entry("codegen", Vec::new()),
            ],
        );

        let requested = collect_requested_for_test(
            &task_graph,
            TaskSelection {
                requested_tasks: &["b*".to_string()],
                packages: &[],
                top_level: false,
                since: None,
            },
            false,
        )
        .expect("collect requested without deps");

        assert_eq!(
            requested,
            HashSet::from([
                TaskId::new("@repo/a", "build"),
                TaskId::new("@repo/a", "bundle"),
                TaskId::new("@repo/b", "build"),
                TaskId::new("@repo/b", "bundle"),
            ])
        );
        assert!(
            !requested.contains(&TaskId::new("@repo/b", "codegen")),
            "no-expansion selection must not include transitive deps"
        );
    }

    #[test]
    fn collect_requested_subgraph_package_glob_does_not_select_root_without_top_level() {
        let task_graph = package_selection_task_graph();

        let error = collect_requested_for_test(
            &task_graph,
            TaskSelection {
                requested_tasks: &["build".to_string()],
                packages: &["*root*".to_string()],
                top_level: false,
                since: None,
            },
            true,
        )
        .expect_err("root sentinel must not satisfy package filter");

        assert!(error.to_string().contains("No packages matched"));
    }

    #[test]
    fn report_unmatched_request_ignores_pruned_task_at_wrong_scope() {
        // A package task `build` was pruned, but the request is top-level
        // (`-T build`). The pruned package task must NOT be treated as a match
        // for the top-level request — it should report "not found" instead.
        let pruned = vec![PrunedTask {
            task_id: TaskId::new("@repo/pkg", "build"),
            outcome: luchta_engine::PruneOutcome::Pruned { reason: None },
        }];
        let empty_globs = build_globset(&[]).expect("build empty globs");

        let top_level_criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &empty_globs,
            match_all_non_root_packages: true,
            top_level: true,
            since_affected: None,
        };
        let result = report_unmatched_request("build", &pruned, &top_level_criteria, &[]);
        assert!(
            result.is_err(),
            "top-level request must not match a pruned package task"
        );

        // The same pruned package task IS a valid explanation for a default
        // (non-top-level) request of the same name.
        let default_criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &empty_globs,
            match_all_non_root_packages: true,
            top_level: false,
            since_affected: None,
        };
        report_unmatched_request("build", &pruned, &default_criteria, &[])
            .expect("default request should treat the pruned package task as a match");
    }

    #[test]
    fn report_unmatched_request_ignores_pruned_task_outside_package_filter() {
        // `build` was pruned in `@repo/other`, but the request is filtered to
        // `@repo/app` (`-p @repo/app build`). The pruned task in the unrelated
        // package must NOT suppress the "not found" error for the selection.
        let pruned = vec![PrunedTask {
            task_id: TaskId::new("@repo/other", "build"),
            outcome: luchta_engine::PruneOutcome::Pruned { reason: None },
        }];
        let task_globs = build_globset(&["build".to_string()]).expect("build task globs");
        let package_globs = build_globset(&["@repo/app".to_string()]).expect("build pkg globs");

        let criteria = SelectionCriteria {
            task_globs: &task_globs,
            package_globs: &package_globs,
            match_all_non_root_packages: false,
            top_level: false,
            since_affected: None,
        };
        let result = report_unmatched_request("build", &pruned, &criteria, &[]);
        assert!(
            result.is_err(),
            "a pruned task outside the package filter must not suppress the not-found error"
        );

        // A pruned task INSIDE the package filter does explain the absence.
        let pruned_in_scope = vec![PrunedTask {
            task_id: TaskId::new("@repo/app", "build"),
            outcome: luchta_engine::PruneOutcome::Pruned { reason: None },
        }];
        report_unmatched_request("build", &pruned_in_scope, &criteria, &[])
            .expect("a pruned task within the package filter should be treated as a match");
    }

    #[test]
    fn report_unmatched_request_hints_top_level_for_root_only_task() {
        // `audit-licenses` exists only as a top-level (`#`) task, but the
        // request is a bare `audit-licenses` (no -T). The error must guide the
        // user to -T instead of the misleading "not found in task graph".
        let nodes = [TaskNode {
            id: TaskId::new(luchta_types::ROOT_PACKAGE_NAME, "audit-licenses"),
            weight: 1,
        }];
        let node_refs: Vec<&TaskNode> = nodes.iter().collect();
        let empty_globs = build_globset(&[]).expect("build empty globs");
        let criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &empty_globs,
            match_all_non_root_packages: true,
            top_level: false,
            since_affected: None,
        };

        let error = report_unmatched_request("audit-licenses", &[], &criteria, &node_refs)
            .expect_err("bare request for a root-only task must error");
        let message = error.to_string();
        assert!(
            message.contains("is a top-level task") && message.contains("-T"),
            "expected top-level hint, got: {message}"
        );
        assert!(
            !message.contains("not found in task graph"),
            "must not fall back to the misleading message, got: {message}"
        );
    }

    #[test]
    fn report_unmatched_request_hints_package_scope_for_top_level_request() {
        // `build` exists only as a package task, but the request is `-T build`.
        // The error must guide the user to drop -T (or pass -p).
        let nodes = [TaskNode {
            id: TaskId::new("@repo/app", "build"),
            weight: 1,
        }];
        let node_refs: Vec<&TaskNode> = nodes.iter().collect();
        let empty_globs = build_globset(&[]).expect("build empty globs");
        let criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &empty_globs,
            match_all_non_root_packages: true,
            top_level: true,
            since_affected: None,
        };

        let error = report_unmatched_request("build", &[], &criteria, &node_refs)
            .expect_err("top-level request for a package-only task must error");
        let message = error.to_string();
        assert!(
            message.contains("is a package task") && message.contains("drop -T"),
            "expected package-scope hint, got: {message}"
        );
    }

    #[test]
    fn report_unmatched_request_keeps_not_found_for_unknown_task() {
        // A genuinely unknown task keeps the plain "not found" error at both
        // scopes — the hint must not fire when the name exists nowhere.
        let nodes = [TaskNode {
            id: TaskId::new("@repo/app", "build"),
            weight: 1,
        }];
        let node_refs: Vec<&TaskNode> = nodes.iter().collect();
        let empty_globs = build_globset(&[]).expect("build empty globs");
        let criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &empty_globs,
            match_all_non_root_packages: true,
            top_level: false,
            since_affected: None,
        };

        let error = report_unmatched_request("does-not-exist", &[], &criteria, &node_refs)
            .expect_err("unknown task must error");
        assert!(
            error.to_string().contains("not found in task graph"),
            "expected plain not-found error, got: {error}"
        );
    }

    #[test]
    fn report_unmatched_request_keeps_not_found_for_package_filter_missing_task() {
        // Regression for #300: `build` exists both at the root (`#build`) and in
        // `@repo/bar`, but the request filters to `@repo/foo` (which has no
        // `build`). The request targeted a package with no build task, not the
        // wrong scope — so the top-level hint must NOT fire. It must fall back to
        // the plain "not found" error rather than misleadingly advising -T.
        let nodes = [
            TaskNode {
                id: TaskId::new(luchta_types::ROOT_PACKAGE_NAME, "build"),
                weight: 1,
            },
            TaskNode {
                id: TaskId::new("@repo/bar", "build"),
                weight: 1,
            },
        ];
        let node_refs: Vec<&TaskNode> = nodes.iter().collect();
        let empty_globs = build_globset(&[]).expect("build empty globs");
        // A `-p @repo/foo` filter is active, so packages is non-empty and
        // `match_all_non_root_packages` is false.
        let package_globs = build_globset(&["@repo/foo".to_string()]).expect("build package globs");
        let criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &package_globs,
            match_all_non_root_packages: false,
            top_level: false,
            since_affected: None,
        };

        let error = report_unmatched_request("build", &[], &criteria, &node_refs)
            .expect_err("package filter missing the task must error");
        let message = error.to_string();
        assert!(
            message.contains("not found in task graph"),
            "expected plain not-found error, got: {message}"
        );
        assert!(
            !message.contains("is a top-level task"),
            "must not advise -T when the task exists as a package task, got: {message}"
        );
    }

    #[test]
    fn report_unmatched_request_hints_top_level_even_with_package_filter() {
        // `audit-licenses` exists ONLY at the root and nowhere as a package
        // task. A `-p @repo/foo` filter is active but no `-T`. Because the name
        // is not a package task anywhere, the request really did target the
        // wrong scope, so the -T hint must still fire. This guards the fix from
        // over-correcting by suppressing the hint whenever `-p` is present.
        let nodes = [TaskNode {
            id: TaskId::new(luchta_types::ROOT_PACKAGE_NAME, "audit-licenses"),
            weight: 1,
        }];
        let node_refs: Vec<&TaskNode> = nodes.iter().collect();
        let empty_globs = build_globset(&[]).expect("build empty globs");
        let package_globs = build_globset(&["@repo/foo".to_string()]).expect("build package globs");
        let criteria = SelectionCriteria {
            task_globs: &empty_globs,
            package_globs: &package_globs,
            match_all_non_root_packages: false,
            top_level: false,
            since_affected: None,
        };

        let error = report_unmatched_request("audit-licenses", &[], &criteria, &node_refs)
            .expect_err("root-only task must error");
        let message = error.to_string();
        assert!(
            message.contains("is a top-level task") && message.contains("-T"),
            "expected top-level hint even with a package filter, got: {message}"
        );
    }

    // =========================================================================
    // package_matches / since_affected tests
    // =========================================================================

    #[test]
    fn package_matches_since_filter_cases() {
        struct Case {
            name: &'static str,
            task_id: TaskId,
            top_level: bool,
            match_all_non_root_packages: bool,
            since_affected: Option<SinceAffected>,
            expected: bool,
        }

        let task_globs = build_globset(&["build".to_string()]).expect("task globs");
        let package_globs = build_globset(&[]).expect("package globs");

        let affected_packages = |names: &[&str]| {
            Some(SinceAffected::from_packages(
                names.iter().map(|name| PackageName::from(*name)).collect(),
            ))
        };
        // Root tasks that declare inputs are filtered by `--since`; a matched
        // input puts them in the affected-root-task set.
        let affected_with_root_task = |packages: &[&str], matched_root: bool| {
            let affected_root_tasks = if matched_root {
                HashSet::from([TaskName::from("build")])
            } else {
                HashSet::new()
            };
            Some(SinceAffected::new(
                packages
                    .iter()
                    .map(|name| PackageName::from(*name))
                    .collect(),
                affected_root_tasks,
                HashSet::from([TaskName::from("build")]),
            ))
        };

        let cases = [
            Case {
                name: "non-root task in affected set should match",
                task_id: TaskId::new("@repo/app", "build"),
                top_level: false,
                match_all_non_root_packages: true,
                since_affected: affected_packages(&["@repo/app"]),
                expected: true,
            },
            Case {
                name: "non-root task not in affected set should be excluded",
                task_id: TaskId::new("@repo/other", "build"),
                top_level: false,
                match_all_non_root_packages: true,
                since_affected: affected_packages(&["@repo/app"]),
                expected: false,
            },
            Case {
                name: "root task with undeclared inputs should bypass since filter under -T",
                task_id: TaskId::new("//root", "build"),
                top_level: true,
                match_all_non_root_packages: true,
                since_affected: affected_packages(&["@repo/app"]),
                expected: true,
            },
            Case {
                name: "non-root task should match when since_affected is None",
                task_id: TaskId::new("@repo/app", "build"),
                top_level: false,
                match_all_non_root_packages: true,
                since_affected: None,
                expected: true,
            },
            Case {
                name: "root task with matched declared inputs should run under -T",
                task_id: TaskId::new("//root", "build"),
                top_level: true,
                match_all_non_root_packages: true,
                since_affected: affected_with_root_task(&["@repo/app"], true),
                expected: true,
            },
            Case {
                name: "root task with unmatched declared inputs should be excluded under -T",
                task_id: TaskId::new("//root", "build"),
                top_level: true,
                match_all_non_root_packages: true,
                since_affected: affected_with_root_task(&["@repo/app"], false),
                expected: false,
            },
        ];

        for case in cases {
            let criteria = SelectionCriteria {
                task_globs: &task_globs,
                package_globs: &package_globs,
                match_all_non_root_packages: case.match_all_non_root_packages,
                top_level: case.top_level,
                since_affected: case.since_affected.as_ref(),
            };

            assert_eq!(
                package_matches(&case.task_id, &criteria),
                case.expected,
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn resolve_task_env_explicit_value_is_used() {
        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "FOO".to_string(),
            EnvSpec {
                value: Some("bar".to_string()),
                default: None,
                input: true,
            },
        );
        let task_def = make_task_def(env);

        let resolved = dispatch::resolve_task_env(&task_def.env);
        assert_eq!(resolved.get("FOO"), Some(&"bar".to_string()));
    }

    #[test]
    fn resolve_task_env_inherits_from_process_env_when_value_is_none() {
        require_nextest();
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::set("LUCHTA_TEST_INHERIT_VAR", "inherited_value");

        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "LUCHTA_TEST_INHERIT_VAR".to_string(),
            EnvSpec {
                value: None,
                default: None,
                input: true,
            },
        );
        let task_def = make_task_def(env);

        let resolved = dispatch::resolve_task_env(&task_def.env);
        assert_eq!(
            resolved.get("LUCHTA_TEST_INHERIT_VAR"),
            Some(&"inherited_value".to_string())
        );
    }

    #[test]
    fn resolve_task_env_omits_missing_process_env() {
        require_nextest();
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::remove("LUCHTA_TEST_UNDEF_VAR");

        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "LUCHTA_TEST_UNDEF_VAR".to_string(),
            EnvSpec {
                value: None,
                default: None,
                input: true,
            },
        );
        let task_def = make_task_def(env);

        let resolved = dispatch::resolve_task_env(&task_def.env);
        assert!(!resolved.contains_key("LUCHTA_TEST_UNDEF_VAR"));
    }

    #[test]
    fn resolve_task_env_input_false_vars_are_still_present() {
        require_nextest();
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::set("LUCHTA_TEST_INPUT_FALSE_VAR", "still_present");

        let mut env = std::collections::BTreeMap::new();
        // input: false should still be included in resolved env
        env.insert(
            "LUCHTA_TEST_INPUT_FALSE_VAR".to_string(),
            EnvSpec {
                value: None,
                default: None,
                input: false,
            },
        );
        let task_def = make_task_def(env);

        let resolved = dispatch::resolve_task_env(&task_def.env);
        assert_eq!(
            resolved.get("LUCHTA_TEST_INPUT_FALSE_VAR"),
            Some(&"still_present".to_string())
        );
    }

    #[test]
    fn resolve_task_env_explicit_value_overrides_process_env() {
        require_nextest();
        let _lock = ENV_LOCK.lock().unwrap();
        let _guard = EnvVarGuard::set("LUCHTA_TEST_OVERRIDE_VAR", "process_value");

        let mut env = std::collections::BTreeMap::new();
        env.insert(
            "LUCHTA_TEST_OVERRIDE_VAR".to_string(),
            EnvSpec {
                value: Some("explicit_value".to_string()),
                default: None,
                input: true,
            },
        );
        let task_def = make_task_def(env);

        let resolved = dispatch::resolve_task_env(&task_def.env);
        assert_eq!(
            resolved.get("LUCHTA_TEST_OVERRIDE_VAR"),
            Some(&"explicit_value".to_string())
        );
    }

    #[test]
    fn resolve_workspace_root_returns_explicit_path_without_walk() {
        // A workspace root that does not exist is returned unchanged so the
        // later stages report their own, more specific errors.
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let explicit = temp_dir.path().join("absent-workspace-root");
        let resolved =
            resolve_workspace_root(Some(explicit.clone())).expect("resolve explicit root");

        assert_eq!(resolved, explicit);
    }

    #[test]
    fn resolve_workspace_root_keeps_relative_nonexistent_path() {
        require_nextest();
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let relative = PathBuf::from("absent-workspace-root");
        let original_cwd = std::env::current_dir().expect("read current dir");
        std::env::set_current_dir(temp_dir.path()).expect("set cwd to tempdir");

        let resolved =
            resolve_workspace_root(Some(relative.clone())).expect("resolve relative root");

        std::env::set_current_dir(&original_cwd).expect("restore current dir");
        assert_eq!(resolved, relative);
        assert!(
            resolved.is_relative(),
            "expected the raw relative path back, got {}",
            resolved.display()
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_workspace_root_errors_on_canonicalization_failure() {
        use std::os::unix::fs::symlink;

        // A symlink cycle fails canonicalization with an error other than
        // NotFound, which must propagate instead of falling back to the raw
        // path.
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let cycle = temp_dir.path().join("loop");
        symlink(&cycle, &cycle).expect("create symlink cycle");

        let error = resolve_workspace_root(Some(cycle.clone()))
            .expect_err("symlink cycle must fail canonicalization");
        let message = error.to_string();
        assert!(
            message.contains("failed to canonicalize workspace root"),
            "expected a canonicalization error, got: {message}"
        );
        assert!(
            message.contains(cycle.as_os_str().to_string_lossy().as_ref()),
            "expected the path in the error, got: {message}"
        );
    }

    #[test]
    fn resolve_workspace_root_canonicalizes_existing_explicit_path() {
        require_nextest();
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        // Build a `../<name>`-style relative path to the tempdir from the
        // system temp root, then resolve from a sibling tempdir outside the
        // workspace.
        let mut relative = PathBuf::from("..");
        relative.push(temp_dir.path().file_name().expect("tempdir name"));
        let original_cwd = std::env::current_dir().expect("read current dir");
        let cwd = tempfile::TempDir::new().expect("create sibling cwd");
        std::env::set_current_dir(cwd.path()).expect("set cwd to sibling dir");
        let resolved = resolve_workspace_root(Some(relative)).expect("resolve relative root");
        std::env::set_current_dir(&original_cwd).expect("restore current dir");

        assert!(
            resolved.is_absolute(),
            "expected an absolute workspace root, got {}",
            resolved.display()
        );
        assert_eq!(
            resolved,
            dunce::canonicalize(temp_dir.path()).expect("canonicalize")
        );
    }

    #[test]
    fn resolve_workspace_root_falls_back_to_cwd_without_workspace_package_json() {
        require_nextest();
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let original_cwd = std::env::current_dir().expect("read current dir");
        std::env::set_current_dir(temp_dir.path()).expect("set cwd to tempdir");

        let resolved = resolve_workspace_root(None).expect("resolve fallback cwd");

        std::env::set_current_dir(&original_cwd).expect("restore current dir");
        assert_eq!(
            resolved,
            temp_dir.path().canonicalize().expect("canonical tempdir")
        );
    }

    #[test]
    fn resolve_workspace_root_walks_to_nearest_workspace_ancestor() {
        require_nextest();
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let workspace_root = temp_dir.path();
        std::fs::write(
            workspace_root.join("package.json"),
            r#"{"workspaces":["packages/*"]}"#,
        )
        .expect("write root package.json");

        let package_dir = workspace_root.join("packages").join("app").join("src");
        std::fs::create_dir_all(&package_dir).expect("create package subdir");

        let original_cwd = std::env::current_dir().expect("read current dir");
        std::env::set_current_dir(&package_dir).expect("set cwd to package subdir");

        let resolved = resolve_workspace_root(None).expect("resolve workspace root");

        std::env::set_current_dir(&original_cwd).expect("restore current dir");
        assert_eq!(
            resolved,
            workspace_root
                .canonicalize()
                .expect("canonical workspace root")
        );
    }

    #[test]
    fn resolve_workspace_root_skips_invalid_package_json_and_continues_walk() {
        require_nextest();
        let temp_dir = tempfile::tempdir().expect("create tempdir");
        let workspace_root = temp_dir.path();
        std::fs::write(
            workspace_root.join("package.json"),
            r#"{"workspaces":{"packages":["packages/*"]}}"#,
        )
        .expect("write root package.json");

        let invalid_ancestor = workspace_root.join("packages").join("app");
        let nested_dir = invalid_ancestor.join("src");
        std::fs::create_dir_all(&nested_dir).expect("create nested dir");
        std::fs::write(invalid_ancestor.join("package.json"), "{ invalid json")
            .expect("write invalid package.json");

        let original_cwd = std::env::current_dir().expect("read current dir");
        std::env::set_current_dir(&nested_dir).expect("set cwd to nested dir");

        let resolved = resolve_workspace_root(None).expect("resolve workspace root");

        std::env::set_current_dir(&original_cwd).expect("restore current dir");
        assert_eq!(
            resolved,
            workspace_root
                .canonicalize()
                .expect("canonical workspace root")
        );
    }
}

fn compute_cycle_outcome(
    was_cancelled: bool,
    was_interrupted: bool,
    any_failed: &AtomicBool,
) -> CycleOutcome {
    if was_cancelled {
        CycleOutcome::Cancelled
    } else if was_interrupted || any_failed.load(Ordering::SeqCst) {
        CycleOutcome::Failed
    } else {
        CycleOutcome::Success
    }
}

fn should_abort_remote(was_cancelled: bool, interrupted: &AtomicBool) -> bool {
    was_cancelled || interrupted.load(Ordering::SeqCst)
}

fn finish_or_discard_remote_work(
    abort_remote: bool,
    discard: impl FnOnce(),
    finish: impl FnOnce(),
) {
    if abort_remote {
        discard();
    } else {
        finish();
    }
}

fn begin_shared_cache_cycle_finish(cache: Option<&Arc<SharedCache>>, abort_remote: bool) {
    let Some(cache) = cache else { return };
    if abort_remote {
        cache.discard_remote_work();
    }
    cache.flush_pending_entries();
}

fn complete_shared_cache_cycle(cache: Option<&Arc<SharedCache>>, abort_remote: bool) {
    let Some(cache) = cache else { return };
    cache.flush_pending_entries();
    finish_or_discard_remote_work(
        abort_remote,
        || cache.discard_remote_work(),
        || cache.finish_remote_cycle(),
    );
    cache.report_cycle_stats();
}

#[allow(clippy::manual_async_fn)]
/// Executes one cycle of task dispatch.
///
/// This function builds fresh per-cycle resources (Walker, executor, output_hashes)
/// and runs the dispatch loop to completion. It does NOT shut down the worker
/// manager — the caller is responsible for that.
///
/// The `since_affected` parameter filters tasks to affected packages:
/// - `None` = run all matching tasks (full build)
/// - `Some(&set)` = run only tasks for packages in the set
///
/// The `cancel_token` is active: dispatch races against cancellation so watch-mode
/// rebuilds can stop in-flight work without shutting down resident workers.
pub(crate) fn run_cycle<'a>(
    run: &'a RunContext,
    params: RunCycleParams<'a>,
    cancel_token: CancellationToken,
) -> impl std::future::Future<Output = Result<CycleReport>> + Send + 'a {
    async move {
        let RunCycleParams {
            selection,
            since_affected,
            output,
            continue_on_failure,
            no_cache,
            memory_pressure_enabled,
            worker_subtasks,
        } = params;
        let (mut memory_monitor, pressure_state) = build_memory_pressure(memory_pressure_enabled);
        let (admission_gate, _pressure_refresher) = admission::start_admission_gate(
            memory_pressure_enabled,
            MemoryMonitor::new(memory_pressure_enabled).without_cache(),
        );
        let io_at_start = run.worker_manager.io_totals();

        let Some((tasks_to_run, reporter, resources)) = prepare_cycle_resources(
            run,
            CycleRequest {
                selection,
                since_affected,
                output,
                admission_gate,
                worker_subtasks,
            },
        )?
        else {
            // Nothing to run: success.
            return Ok(CycleReport {
                outcome: CycleOutcome::Success,
                was_interrupted: false,
                unfinished: HashSet::new(),
            });
        };
        let (walker, receiver) = Walker::new(&run.task_graph);
        let any_failed = Arc::new(AtomicBool::new(false));
        let interrupted = Arc::new(AtomicBool::new(false));

        let ctx = build_dispatch_context(BuildDispatchContext {
            run,
            tasks_to_run: &tasks_to_run,
            resources: &resources,
            reporter: &reporter,
            any_failed: &any_failed,
            interrupted: &interrupted,
            continue_on_failure,
            no_cache,
        });

        let (run_result, was_cancelled, receiver_option) = run_dispatch_with_cancel(
            DispatchWithCancel {
                ctx: &ctx,
                receiver,
                interrupted: &interrupted,
                memory_monitor: &mut memory_monitor,
                pressure_state: &pressure_state,
            },
            cancel_token,
        )
        .await;

        let abort_remote = should_abort_remote(was_cancelled, &interrupted);

        // Flush this cycle's pending shared-cache entries in one batched
        // merge and push, rather than one merge and push per store or per
        // cache-hit refresh as tasks completed. See
        // `SharedCache::flush_pending_entries`'s doc comment for why
        // per-store/per-hit pushing self-defeats the feature. Not hooked via
        // `Drop`: ordering relative to unwinding/cancellation would be
        // fragile, and this needs to run exactly once per cycle regardless
        // of outcome, which an explicit call site guarantees.
        //
        // This covers every task that completed before this point, which on
        // the normal path is all of them. On the SIGINT/SIGTERM path and on
        // watch-mode cancellation it is not: `run_dispatch_with_cancel`
        // returns while detached task futures are still in flight, and the
        // walker drain and worker kill happen below in
        // `finalize_and_report`, after this flush. The second flush after
        // that call is what picks those stragglers up.
        //
        // Kept here as well as there because `finalize_and_report` can
        // return early on a walker panic, and a run's index entries
        // shouldn't depend on the reporting path succeeding.
        begin_shared_cache_cycle_finish(resources.shared_cache.as_ref(), abort_remote);

        let cycle_result = finalize_and_report(FinalizeCycle {
            run,
            walker,
            receiver_option,
            interrupted: &interrupted,
            was_cancelled,
            run_result,
            any_failed: &any_failed,
            reporter: &reporter,
            requested: requested_task_ids(&run.task_graph, selection, since_affected)?,
        })
        .await;

        // Second flush, for tasks that were still in flight when the first
        // one ran (#287). `finalize_and_report` has now drained the walker
        // and, on interrupt, killed the workers, so those tasks have had
        // their chance to finish and record. On the normal path the pending
        // map is already empty and this returns without touching the disk.
        //
        // Best-effort, not a guarantee: nothing here joins the detached task
        // futures, so a task completing after this line still loses its
        // index entry and re-runs next time. Making that airtight means
        // tracking every spawned task and waiting on it, which costs watch
        // mode its responsiveness for a case that only drops one entry.
        let final_abort_remote = should_abort_remote(was_cancelled, &interrupted);
        complete_shared_cache_cycle(resources.shared_cache.as_ref(), final_abort_remote);
        resources
            .executor
            .finish_sched_trace(run.worker_manager.io_totals().since(io_at_start));

        cycle_result
    }
}

/// Borrowed inputs for constructing a per-cycle [`DispatchContext`].
struct BuildDispatchContext<'a> {
    run: &'a RunContext,
    tasks_to_run: &'a HashSet<TaskId>,
    resources: &'a ExecutionResources,
    reporter: &'a Arc<ProgressReporter>,
    any_failed: &'a Arc<AtomicBool>,
    interrupted: &'a Arc<AtomicBool>,
    continue_on_failure: bool,
    no_cache: bool,
}

/// Assembles the read-only [`DispatchContext`] handed to each ready task from the
/// run context and the per-cycle execution resources.
fn build_dispatch_context<'a>(inputs: BuildDispatchContext<'a>) -> DispatchContext<'a> {
    let BuildDispatchContext {
        run,
        tasks_to_run,
        resources,
        reporter,
        any_failed,
        interrupted,
        continue_on_failure,
        no_cache,
    } = inputs;
    DispatchContext {
        tasks_to_run,
        commands: &resources.commands,
        invalid: &resources.invalid,
        executor: &resources.executor,
        any_failed,
        interrupted,
        continue_on_failure,
        no_cache,
        owns_worker_manager: run.owns_worker_manager,
        worker_manager: &run.worker_manager,
        workspace_root: &run.workspace_root,
        packages: &run.package_nodes,
        task_graph: &run.task_graph,
        cache: &resources.cache,
        output_hashes: &resources.output_hashes,
        reporter,
        shared_cache: resources.shared_cache.clone(),
        decision_ctx: DecisionContext {
            task_envs: Arc::new(resources.task_envs.clone()),
            workspace_root: run.workspace_root.clone(),
            package_graph: Arc::new(run.package_graph.clone()),
            workspace_identities: Arc::new(WorkspaceIdentities::new(Vec::new())),
            packages: Arc::new(run.package_nodes.clone()),
            task_graph: Arc::new(run.task_graph.clone()),
            cache: Arc::clone(&resources.cache),
            output_hashes: Arc::clone(&resources.output_hashes),
            lockfile: Arc::new(RevalidatedLockfile::new(&run.workspace_root)),
            shared_cache: resources.shared_cache.clone(),
            listing_cache: Arc::clone(&resources.listing_cache),
            workers: Arc::new(run.workers.clone()),
            global_cache_nonce: run.global_cache_nonce.clone(),
            env_cache_nonce: std::env::var("LUCHTA_CACHE_NONCE").ok(),
            reporter: Arc::clone(reporter),
            task_watch_registry: Arc::clone(&run.task_watch_registry),
        },
    }
}

/// Per-cycle inputs for [`prepare_cycle_resources`].
struct CycleRequest<'a> {
    selection: &'a TaskSelection<'a>,
    since_affected: Option<&'a SinceAffected>,
    output: OutputMode,
    admission_gate: AdmissionGate,
    worker_subtasks: bool,
}

/// Collects the requested subgraph and builds the per-cycle execution resources
/// (executor, cache, commands, etc.) plus the progress reporter. Returns `None`
/// when there is nothing to run (the cycle should report success immediately).
#[allow(clippy::type_complexity)]
fn prepare_cycle_resources(
    run: &RunContext,
    request: CycleRequest<'_>,
) -> Result<Option<(HashSet<TaskId>, Arc<ProgressReporter>, ExecutionResources)>> {
    let CycleRequest {
        selection,
        since_affected,
        output,
        admission_gate,
        worker_subtasks,
    } = request;
    let tasks_to_run = collect_requested_subgraph(CollectSubgraphRequest {
        task_graph: &run.task_graph,
        selection,
        pruned: &run.pruned,
        since_affected,
        expand_dependencies: true,
    })?;

    if tasks_to_run.is_empty() {
        return Ok(None);
    }

    let (wave_of, total_waves) = compute_wave_indices(&run.task_graph, &tasks_to_run);
    let reporter = Arc::new(ProgressReporter::new(output, wave_of, total_waves));

    let resources = build_execution_resources(BuildResourcesInputs {
        task_graph: &run.task_graph,
        packages: &run.package_nodes,
        workspace_root: &run.workspace_root,
        workers: &run.workers,
        env: &run.env,
        worker_manager: &run.worker_manager,
        max_weight: run.max_weight,
        prefix_width: compute_prefix_width(&run.task_graph, &tasks_to_run),
        package_graph: Some(&run.package_graph),
        admission_gate,
        sched_trace: admission::sched_trace_from_env(),
        worker_subtasks,
    })?;

    Ok(Some((tasks_to_run, reporter, resources)))
}

/// Borrowed inputs for the cancellable dispatch phase of a cycle.
struct DispatchWithCancel<'a> {
    ctx: &'a DispatchContext<'a>,
    receiver: tokio::sync::mpsc::Receiver<ReadyTaskMessage>,
    interrupted: &'a Arc<AtomicBool>,
    memory_monitor: &'a mut crate::memory_pressure::MemoryMonitor,
    pressure_state: &'a Arc<crate::memory_pressure::PressureState>,
}

/// Runs the dispatch loop, racing it against the cancellation token. On cancel,
/// drops the receiver so the walker stops enqueueing work and can drain. Returns
/// the dispatch result, whether it was cancelled, and the (possibly dropped)
/// receiver so the caller can finalize the walker.
async fn run_dispatch_with_cancel(
    inputs: DispatchWithCancel<'_>,
    cancel_token: CancellationToken,
) -> (
    Result<()>,
    bool,
    Option<tokio::sync::mpsc::Receiver<ReadyTaskMessage>>,
) {
    let DispatchWithCancel {
        ctx,
        receiver,
        interrupted,
        memory_monitor,
        pressure_state,
    } = inputs;

    let mut was_cancelled = false;
    let mut receiver_option = if interrupted.load(Ordering::SeqCst) {
        // Already interrupted, no need to run dispatch loop.
        None
    } else {
        Some(receiver)
    };

    let run_result = if let Some(ref mut rx) = receiver_option {
        tokio::select! {
            result = dispatch_loop(rx, ctx, memory_monitor, pressure_state) => result,
            _ = cancel_token.cancelled() => {
                was_cancelled = true;
                // Drop the receiver to stop walker from sending more work.
                drop(receiver_option.take());
                Ok(())
            }
        }
    } else {
        Ok(())
    };

    (run_result, was_cancelled, receiver_option)
}

/// Borrowed inputs for finalizing a cycle: draining the walker, shutting workers
/// down on interrupt, and reporting the outcome.
struct FinalizeCycle<'a> {
    run: &'a RunContext,
    walker: Walker,
    receiver_option: Option<tokio::sync::mpsc::Receiver<ReadyTaskMessage>>,
    interrupted: &'a Arc<AtomicBool>,
    was_cancelled: bool,
    run_result: Result<()>,
    any_failed: &'a Arc<AtomicBool>,
    reporter: &'a Arc<ProgressReporter>,
    requested: HashSet<TaskId>,
}

/// The tasks in `requested` that a cycle without a failure hasn't dealt with.
fn unfinished_tasks(
    task_graph: &TaskGraph,
    mut requested: HashSet<TaskId>,
    reporter: &ProgressReporter,
    was_cancelled: bool,
) -> HashSet<TaskId> {
    let outdated = reporter.outdated_tasks();
    // A task that ran on an outdated result is as stale as the one it's from.
    let is_outdated = |id: &TaskId| {
        !outdated.is_empty()
            && !expand_with_dependencies(task_graph, HashSet::from([id.clone()]))
                .is_disjoint(&outdated)
    };
    requested.retain(|id| (was_cancelled && !reporter.is_finished(id)) || is_outdated(id));
    requested
}

/// Finalizes a cycle: kills workers immediately on interrupt (so the walker can
/// drain), waits on the walker, computes the outcome, and reports it.
async fn finalize_and_report(inputs: FinalizeCycle<'_>) -> Result<CycleReport> {
    let FinalizeCycle {
        run,
        walker,
        receiver_option,
        interrupted,
        was_cancelled,
        run_result,
        any_failed,
        reporter,
        requested,
    } = inputs;

    let was_interrupted = interrupted.load(Ordering::SeqCst);

    // On interrupt, must kill workers immediately so the walker can drain. The
    // caller also calls shutdown for cleanup, but the immediate kill is needed
    // here to unblock walker.wait().
    if was_interrupted && run.owns_worker_manager {
        run.worker_manager.shutdown_immediate().await;
    }

    // For cancellation (watch mode) the receiver was already dropped, so the
    // walker can drain.
    finalize_cycle(walker, receiver_option, was_interrupted || was_cancelled).await?;

    let outcome = compute_cycle_outcome(was_cancelled, was_interrupted, any_failed);

    // `outcome` already encodes task failure for the caller. `report_run_outcome`
    // returns `Err(TasksFailed)` when `any_failed` is set; we must NOT let that
    // short-circuit here, or callers never get to shut down workers (one-shot
    // `luchta run`) or keep watching after a failed build (`luchta watch`).
    // A non-`any_failed` error is a genuine failure (e.g. walker panic) and is
    // still propagated.
    if let Err(err) = report_run_outcome(
        run_result,
        any_failed,
        reporter,
        outcome == CycleOutcome::Cancelled,
    ) {
        if !any_failed.load(Ordering::SeqCst) {
            return Err(err);
        }
    }

    let unfinished = if any_failed.load(Ordering::SeqCst) {
        HashSet::new()
    } else {
        unfinished_tasks(&run.task_graph, requested, reporter, was_cancelled)
    };
    Ok(CycleReport {
        outcome,
        was_interrupted,
        unfinished,
    })
}

#[cfg(test)]
mod detect_implicit_package_tests {
    use super::detect_implicit_package;
    use std::{
        fs,
        path::{Path, PathBuf},
    };
    use tempfile::TempDir;

    fn canonical(path: &Path) -> PathBuf {
        path.canonicalize().expect("canonical path")
    }

    fn write_package_json(dir: &Path, contents: &str) {
        fs::write(dir.join("package.json"), contents).expect("write package.json");
    }

    fn create_workspace_root(temp_dir: &TempDir) -> PathBuf {
        let workspace_root = temp_dir.path().join("workspace");
        fs::create_dir_all(&workspace_root).expect("create workspace root");
        write_package_json(
            &workspace_root,
            r#"{
  "name": "@scope/root",
  "workspaces": ["packages/*"]
}"#,
        );
        canonical(&workspace_root)
    }

    #[test]
    fn detect_implicit_package_returns_none_at_workspace_root() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);

        assert_eq!(
            detect_implicit_package(&workspace_root, &workspace_root),
            None,
        );
    }

    #[test]
    fn detect_implicit_package_returns_package_name_for_direct_child_package_dir() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);
        let package_dir = workspace_root.join("packages/pkg");
        fs::create_dir_all(&package_dir).expect("create package dir");
        write_package_json(&package_dir, r#"{ "name": "@scope/pkg" }"#);
        let package_dir = canonical(&package_dir);

        assert_eq!(
            detect_implicit_package(&package_dir, &workspace_root),
            Some("@scope/pkg".to_string()),
        );
    }

    #[test]
    fn detect_implicit_package_walks_up_from_nested_subdir_to_package_dir() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);
        let package_dir = workspace_root.join("packages/pkg");
        let nested_dir = package_dir.join("src/components/button");
        fs::create_dir_all(&nested_dir).expect("create nested dir");
        write_package_json(&package_dir, r#"{ "name": "@scope/pkg" }"#);
        let nested_dir = canonical(&nested_dir);

        assert_eq!(
            detect_implicit_package(&nested_dir, &workspace_root),
            Some("@scope/pkg".to_string()),
        );
    }

    #[test]
    fn detect_implicit_package_returns_none_when_no_package_json_exists_below_root() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);
        let nested_dir = workspace_root.join("tools/scripts/bin");
        fs::create_dir_all(&nested_dir).expect("create nested dir");
        let nested_dir = canonical(&nested_dir);

        assert_eq!(detect_implicit_package(&nested_dir, &workspace_root), None);
    }

    #[test]
    fn detect_implicit_package_returns_none_when_cwd_is_outside_workspace_root() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);
        let outside_dir = temp_dir.path().join("outside");
        fs::create_dir_all(&outside_dir).expect("create outside dir");
        let outside_dir = canonical(&outside_dir);

        assert_eq!(detect_implicit_package(&outside_dir, &workspace_root), None);
    }

    #[test]
    fn detect_implicit_package_returns_none_when_nearest_package_json_has_no_name() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);
        let package_dir = workspace_root.join("packages/unnamed");
        let nested_dir = package_dir.join("src");
        fs::create_dir_all(&nested_dir).expect("create nested dir");
        write_package_json(&package_dir, r#"{ "private": true }"#);
        let nested_dir = canonical(&nested_dir);

        assert_eq!(detect_implicit_package(&nested_dir, &workspace_root), None);
    }

    #[test]
    fn detect_implicit_package_excludes_named_workspace_root() {
        let temp_dir = TempDir::new().expect("temp dir");
        let workspace_root = create_workspace_root(&temp_dir);

        assert_eq!(
            detect_implicit_package(&workspace_root, &workspace_root),
            None,
        );
    }
}

#[cfg(test)]
#[path = "run_watch_tests.rs"]
mod watch_tests;
