use std::collections::{HashMap, HashSet, VecDeque};

use futures::stream::{FuturesUnordered, StreamExt};
use luchta_types::{DependsOn, PackageName, TaskDefinition, TaskId, TaskName, WorkerDefinition};
use luchta_workspace::{PackageGraph, PackageNode};
use petgraph::{
    algo::toposort,
    graph::{DiGraph, NodeIndex},
};
use thiserror::Error;

use crate::worker::protocol::{
    ResolveDecision, ResolveMode, ResolveResult, ResolveTask, TaskModification,
};
use crate::worker_inputs::WorkerInputNormalizer;
use crate::EngineError;

/// Per-package context the resolution phase passes to a worker so it can decide
/// a task's fate without reading the filesystem.
#[derive(Debug, Clone, Default)]
pub struct PackageResolveInfo {
    /// Package root directory (string form), for diagnostics / worker cwd.
    pub cwd: Option<String>,
    /// Script names declared by the package.
    pub scripts: Vec<String>,
}

impl PackageResolveInfo {
    fn from_node(package: &PackageNode) -> Self {
        let mut scripts: Vec<String> = package.scripts.iter().cloned().collect();
        scripts.sort();
        Self {
            cwd: Some(package.path.to_string_lossy().into_owned()),
            scripts,
        }
    }

    /// Builds the per-package resolution lookup from discovered package nodes.
    pub fn map_from_packages(packages: &[PackageNode]) -> HashMap<PackageName, PackageResolveInfo> {
        packages
            .iter()
            .map(|package| (package.name.clone(), Self::from_node(package)))
            .collect()
    }

    /// Like [`map_from_packages`], but also registers the workspace-root
    /// package under the synthetic [`ROOT_PACKAGE_NAME`] so worker resolution of
    /// root (`#task`) tasks sees the root package's scripts and cwd. The root
    /// package is the discovered node whose path is `workspace_root`.
    pub fn map_from_packages_with_root(
        packages: &[PackageNode],
        workspace_root: &std::path::Path,
    ) -> HashMap<PackageName, PackageResolveInfo> {
        let mut map = Self::map_from_packages(packages);
        if let Some(root) = packages
            .iter()
            .find(|package| package.path == workspace_root)
        {
            map.insert(PackageName::from(ROOT_PACKAGE_NAME), Self::from_node(root));
        }
        map
    }
}

/// Re-exported from `luchta-types`, the single source of truth for the
/// synthetic workspace-root package id.
pub use luchta_types::ROOT_PACKAGE_NAME;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskNode {
    pub id: TaskId,
    pub weight: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PipelineKey {
    Global {
        task: TaskName,
    },
    Package {
        package: PackageName,
        task: TaskName,
    },
    Root {
        task: TaskName,
    },
}

#[derive(Debug, Clone)]
pub struct TaskGraph {
    graph: DiGraph<TaskNode, ()>,
    indices_by_id: HashMap<TaskId, NodeIndex>,
    definitions_by_id: HashMap<TaskId, TaskDefinition>,
    inputs_from_worker_by_id: HashMap<TaskId, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedPipeline {
    tasks_by_id: HashMap<TaskId, TaskDefinition>,
    task_names_by_package: HashMap<PackageName, HashSet<TaskName>>,
    root_task_names: HashSet<TaskName>,
    prune_reasons_by_id: HashMap<TaskId, String>,
    inputs_from_worker_by_id: HashMap<TaskId, bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DependencyValidationError {
    #[error("task validation failed")]
    InvalidTasks {
        diagnostics: Vec<TaskValidationDiagnostic>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskValidationDiagnostic {
    pub task_id: TaskId,
    pub reason: TaskValidationReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskValidationReason {
    DeadDependencyReference {
        dependency: DependsOn,
        reason: DeadDependencyReason,
    },
    CommandWithoutWorker,
    UnknownWorker {
        worker: String,
    },
    CacheFilesRequireCache,
    InvalidCacheFilePattern {
        pattern: String,
    },
    CacheFileOverlap {
        cache_file: String,
        role: &'static str,
        pattern: String,
    },
}

impl std::fmt::Display for TaskValidationReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DeadDependencyReference { dependency, reason } => {
                write!(f, "{}: {}", dependency, reason)
            }
            Self::CommandWithoutWorker => write!(
                f,
                "defines a command but no worker; specify a worker to execute it"
            ),
            Self::UnknownWorker { worker } => {
                write!(f, "references unknown worker '{worker}'")
            }
            Self::CacheFilesRequireCache => {
                write!(f, "declares cacheFiles but does not enable cache")
            }
            Self::InvalidCacheFilePattern { pattern } => write!(
                f,
                "cacheFiles pattern '{pattern}' must stay inside the task package"
            ),
            Self::CacheFileOverlap {
                cache_file,
                role,
                pattern,
            } => write!(
                f,
                "cacheFiles pattern '{cache_file}' overlaps declared {role} pattern '{pattern}'"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeadDependencyReference {
    pub source: TaskId,
    pub dependency: DependsOn,
    pub reason: DeadDependencyReason,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadDependencyReason {
    UnknownTaskEverywhere {
        task: TaskName,
    },
    UnknownTaskInPackage {
        package: PackageName,
        task: TaskName,
    },
    UnknownPackage {
        package: PackageName,
    },
    UnknownRootTask {
        task: TaskName,
    },
}

impl std::fmt::Display for DeadDependencyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownTaskEverywhere { task } => {
                write!(f, "task '{task}' not declared in any package")
            }
            Self::UnknownTaskInPackage { package, task } => {
                write!(f, "task '{task}' not declared in package '{package}'")
            }
            Self::UnknownPackage { package } => {
                write!(f, "package '{package}' not found in workspace")
            }
            Self::UnknownRootTask { task } => {
                write!(f, "root task '#{task}' not declared")
            }
        }
    }
}

/// Outcome of resolving a single task that did not result in `Accept`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedTask {
    /// The scoped id of the task that was removed from the graph.
    pub task_id: TaskId,
    /// Why it was removed.
    pub outcome: PruneOutcome,
}

/// The reason a task was excluded from the graph during resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PruneOutcome {
    /// Worker returned `Prune` (a clean, expected exclusion).
    Pruned { reason: Option<String> },
    /// Worker returned `Reject`. In run mode this is downgraded to a prune
    /// (with a warning); in check mode it is an error.
    Rejected { message: String },
}

impl PruneOutcome {
    /// Human-readable explanation for diagnostics / CLI output.
    pub fn describe(&self) -> String {
        match self {
            Self::Pruned { reason } => reason
                .clone()
                .unwrap_or_else(|| "pruned by worker".to_owned()),
            Self::Rejected { message } => message.clone(),
        }
    }

    /// True when this outcome originated from a worker `Reject`.
    pub fn is_rejected(&self) -> bool {
        matches!(self, Self::Rejected { .. })
    }
}

/// Error raised when the resolution phase cannot complete (e.g. a worker
/// round-trip failed), or when check mode encounters a `Reject`.
#[derive(Debug, Error)]
pub enum ResolveError {
    #[error("worker resolution failed for task '{task}': {message}")]
    Worker { task: TaskId, message: String },
    #[error("task '{task}' rejected by worker: {message}")]
    Rejected { task: TaskId, message: String },
}

/// Resolves a single task via its worker, tagging the result with the task id
/// so concurrent, out-of-order completions can be reassembled by the caller.
async fn resolve_one<R: TaskResolver>(
    resolver: &R,
    task_id: TaskId,
    worker: String,
    request: ResolveTask,
) -> (TaskId, Result<ResolveResult, String>) {
    let outcome = resolver.resolve(&worker, request).await;
    (task_id, outcome)
}

/// Resolve requests in flight at once when the CPU count is unknown.
const FALLBACK_MAX_IN_FLIGHT: usize = 4;

/// Runs the worker round-trips concurrently, bounded by the CPU count, and
/// returns each task's outcome. `requests` must be sorted by task id.
///
/// A worker/IPC error is an outcome like any other, so that the caller can
/// surface the first one in sorted order rather than the first to complete.
///
/// After an error no further requests are started, so a worker that doesn't
/// answer costs one time limit rather than one per batch. That can't change
/// which error surfaces: every request not started sorts after all those that
/// were.
async fn resolve_concurrently<R: TaskResolver>(
    resolver: &R,
    requests: Vec<(TaskId, String, ResolveTask)>,
) -> HashMap<TaskId, Result<ResolveResult, String>> {
    let max_in_flight = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(FALLBACK_MAX_IN_FLIGHT);
    let mut outcomes = HashMap::with_capacity(requests.len());
    let mut requests = requests
        .into_iter()
        .map(|(task_id, worker, request)| resolve_one(resolver, task_id, worker, request));
    let mut in_flight: FuturesUnordered<_> = requests.by_ref().take(max_in_flight).collect();
    let mut failed = false;

    while let Some((task_id, outcome)) = in_flight.next().await {
        failed |= outcome.is_err();
        outcomes.insert(task_id, outcome);
        in_flight.extend(requests.next().filter(|_| !failed));
    }
    outcomes
}

/// Abstraction over the worker round-trip used to resolve a task. The engine
/// implements this with a real `WorkerManager`; tests use a stub.
pub trait TaskResolver {
    /// Resolve a single task by sending it to its worker and awaiting the
    /// decision.
    fn resolve(
        &self,
        worker: &str,
        request: crate::worker::protocol::ResolveTask,
    ) -> impl std::future::Future<Output = Result<crate::worker::protocol::ResolveResult, String>>;
}

impl TaskGraph {
    pub fn build(
        package_graph: &PackageGraph,
        pipeline: &HashMap<TaskName, TaskDefinition>,
    ) -> Result<Self, EngineError> {
        let resolved_pipeline = ResolvedPipeline::build(package_graph, pipeline)?;
        Self::from_resolved_pipeline(package_graph, &resolved_pipeline)
    }

    /// Builds the task graph after running the worker-mediated resolution phase.
    ///
    /// Each expanded task with a worker is sent to that worker via `resolver`;
    /// the returned decision is applied before nodes/edges are materialized, so
    /// pruned tasks never become graph nodes. Returns the graph plus the list of
    /// tasks that were pruned (for CLI/diagnostic reporting). In check mode a
    /// worker `Reject` aborts with [`ResolveError::Rejected`]; in run mode it is
    /// downgraded to a prune entry.
    ///
    /// Worker definitions are used to inject native `depends_on` dependencies
    /// from each worker's configuration into tasks that use that worker. This
    /// injection happens after resolution (so worker `Modify` decisions cannot
    /// erase injected deps) but before prune application (so injected deps are
    /// subject to normal pruning rules).
    pub async fn build_resolved<R: TaskResolver>(
        package_graph: &PackageGraph,
        pipeline: &HashMap<TaskName, TaskDefinition>,
        packages: &HashMap<PackageName, PackageResolveInfo>,
        worker_definitions: &HashMap<String, WorkerDefinition>,
        resolver: &R,
        mode: ResolveMode,
    ) -> Result<(Self, Vec<PrunedTask>), EngineError> {
        let mut resolved_pipeline = ResolvedPipeline::build(package_graph, pipeline)?;
        let worker_inputs = WorkerInputNormalizer::new(package_graph);
        let pruned = resolved_pipeline
            .resolve(packages, &worker_inputs, resolver, mode)
            .await?;
        resolved_pipeline.inject_worker_dependencies(worker_definitions);
        resolved_pipeline.apply_prunes(&pruned);
        let graph = Self::from_resolved_pipeline(package_graph, &resolved_pipeline)?;
        Ok((graph, pruned))
    }

    fn from_resolved_pipeline(
        package_graph: &PackageGraph,
        resolved_pipeline: &ResolvedPipeline,
    ) -> Result<Self, EngineError> {
        let root_package = root_package_name();
        let mut graph = DiGraph::new();
        let mut indices_by_id = HashMap::new();

        for (task_id, definition) in &resolved_pipeline.tasks_by_id {
            let index = graph.add_node(TaskNode {
                id: task_id.clone(),
                weight: definition.weight,
            });
            indices_by_id.insert(task_id.clone(), index);
        }

        let mut with_edges = Self {
            graph,
            indices_by_id,
            definitions_by_id: resolved_pipeline.tasks_by_id.clone(),
            inputs_from_worker_by_id: resolved_pipeline.inputs_from_worker_by_id.clone(),
        };

        for (source_id, definition) in &resolved_pipeline.tasks_by_id {
            for dependency in &definition.depends_on {
                for dependency_id in with_edges.expand_dependency(
                    source_id,
                    package_graph,
                    resolved_pipeline,
                    &root_package,
                    dependency,
                )? {
                    with_edges.add_edge_if_present(source_id, &dependency_id);
                }
            }
        }

        with_edges.validate_acyclic()?;
        Ok(with_edges)
    }

    /// Validates the resolved pipeline for configuration problems that `luchta
    /// check` should surface: dead dependency references, commands declared
    /// without a worker, and references to workers that are not defined.
    pub fn validate_tasks(
        package_graph: &PackageGraph,
        pipeline: &HashMap<TaskName, TaskDefinition>,
        worker_definitions: &HashMap<String, WorkerDefinition>,
    ) -> Result<(), DependencyValidationError> {
        Self::validate_tasks_with_pruned(
            package_graph,
            pipeline,
            worker_definitions,
            &HashSet::new(),
        )
    }

    /// Like [`validate_tasks`], but tolerant of references to tasks that were
    /// intentionally pruned during the resolution phase.
    ///
    /// The resolved pipeline is rebuilt and the given `pruned` ids removed, so a
    /// surviving task whose `depends_on` points at a pruned task is NOT flagged
    /// as a dead dependency (the dropped edge is informational, not an error).
    /// A dependency on a task that never existed still errors.
    pub fn validate_tasks_with_pruned(
        package_graph: &PackageGraph,
        pipeline: &HashMap<TaskName, TaskDefinition>,
        worker_definitions: &HashMap<String, WorkerDefinition>,
        pruned: &HashSet<TaskId>,
    ) -> Result<(), DependencyValidationError> {
        let mut resolved_pipeline = ResolvedPipeline::build(package_graph, pipeline)
            .expect("resolved pipeline should match task graph construction");
        resolved_pipeline.inject_worker_dependencies(worker_definitions);
        // Apply prunes after worker dependency injection so validation sees the
        // same dependency shape as graph construction before pruned targets drop.
        if !pruned.is_empty() {
            let pruned_tasks: Vec<PrunedTask> = pruned
                .iter()
                .cloned()
                .map(|task_id| PrunedTask {
                    task_id,
                    outcome: PruneOutcome::Pruned { reason: None },
                })
                .collect();
            resolved_pipeline.apply_prunes(&pruned_tasks);
        }
        let worker_names: HashSet<String> = worker_definitions.keys().cloned().collect();
        let mut diagnostics = Vec::new();
        let dependency_context = DependencyContext::new(package_graph, &resolved_pipeline, pruned);

        for (task_id, definition) in &resolved_pipeline.tasks_by_id {
            match &definition.worker {
                Some(worker) if !worker_names.contains(worker) => {
                    diagnostics.push(TaskValidationDiagnostic {
                        task_id: task_id.clone(),
                        reason: TaskValidationReason::UnknownWorker {
                            worker: worker.clone(),
                        },
                    });
                }
                // A blank/whitespace-only command is treated as absent (the run
                // path trims commands too), so it is not a CommandWithoutWorker error.
                None if has_non_blank_command(definition) => {
                    diagnostics.push(TaskValidationDiagnostic {
                        task_id: task_id.clone(),
                        reason: TaskValidationReason::CommandWithoutWorker,
                    });
                }
                _ => {}
            }

            validate_cache_file_definition(task_id, definition, &mut diagnostics);

            for dependency in &definition.depends_on {
                if let Some(reason) = dependency_context.dead_dependency_reason(task_id, dependency)
                {
                    diagnostics.push(TaskValidationDiagnostic {
                        task_id: task_id.clone(),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: dependency.clone(),
                            reason,
                        },
                    });
                }
            }
        }

        if diagnostics.is_empty() {
            return Ok(());
        }

        diagnostics.sort_by(|left, right| {
            left.task_id
                .to_string()
                .cmp(&right.task_id.to_string())
                .then_with(|| left.reason.to_string().cmp(&right.reason.to_string()))
        });
        diagnostics.dedup();

        Err(DependencyValidationError::InvalidTasks { diagnostics })
    }

    pub fn nodes(&self) -> impl Iterator<Item = &TaskNode> {
        self.graph.node_weights()
    }

    pub fn dependencies_of(&self, task_id: &TaskId) -> Vec<&TaskNode> {
        let Some(index) = self.node_index(task_id) else {
            return Vec::new();
        };

        self.graph
            .neighbors_directed(index, petgraph::Direction::Outgoing)
            .map(|dependency_index| &self.graph[dependency_index])
            .collect()
    }

    fn add_edge_if_present(&mut self, source: &TaskId, dependency: &TaskId) {
        let (Some(&source_index), Some(&dependency_index)) = (
            self.indices_by_id.get(source),
            self.indices_by_id.get(dependency),
        ) else {
            return;
        };

        if self
            .graph
            .find_edge(source_index, dependency_index)
            .is_none()
        {
            self.graph.add_edge(source_index, dependency_index, ());
        }
    }

    fn expand_dependency(
        &self,
        source_task_id: &TaskId,
        package_graph: &PackageGraph,
        resolved_pipeline: &ResolvedPipeline,
        root_package: &PackageName,
        dependency: &DependsOn,
    ) -> Result<Vec<TaskId>, EngineError> {
        match dependency {
            DependsOn::SamePackage(task_name) => {
                // A same-package dependency resolves only to the task of the SAME
                // package as the source. If that package does not declare the task,
                // the edge is simply skipped (no cross-package resolution).
                let candidate = TaskId::new(source_task_id.package.clone(), task_name.clone());
                Ok(self
                    .task_definition(&candidate)
                    .map(|_| vec![candidate])
                    .unwrap_or_default())
            }
            DependsOn::Specific(task_id) => Ok(self
                .task_definition(task_id)
                .map(|_| vec![task_id.clone()])
                .unwrap_or_default()),
            DependsOn::DirectUpstream(task_name) => {
                let candidates = self.task_definition_candidates(resolved_pipeline, task_name);
                Ok(candidates
                    .into_iter()
                    .filter(|task_id| {
                        self.is_direct_upstream(
                            source_task_id,
                            task_id,
                            package_graph,
                            root_package,
                        )
                    })
                    .collect())
            }
            DependsOn::TransitiveUpstream(task_name) => {
                let candidates = self.task_definition_candidates(resolved_pipeline, task_name);
                Ok(candidates
                    .into_iter()
                    .filter(|task_id| {
                        self.is_transitive_upstream(
                            source_task_id,
                            task_id,
                            package_graph,
                            root_package,
                        )
                    })
                    .collect())
            }
            DependsOn::Root(task_name) => Ok(self
                .task_definition_candidates(resolved_pipeline, task_name)
                .into_iter()
                .filter(|task_id| &task_id.package == root_package)
                .collect()),
        }
    }

    pub fn task_definition(&self, task_id: &TaskId) -> Option<&TaskDefinition> {
        self.definitions_by_id.get(task_id)
    }

    pub fn inputs_from_worker(&self, task_id: &TaskId) -> bool {
        self.inputs_from_worker_by_id
            .get(task_id)
            .copied()
            .unwrap_or(false)
    }

    pub fn task_node(&self, task_id: &TaskId) -> Option<&TaskNode> {
        self.node_index(task_id).map(|index| &self.graph[index])
    }

    pub fn as_graph(&self) -> &DiGraph<TaskNode, ()> {
        &self.graph
    }

    /// No test pins the exact order among nodes with no dependency relation to
    /// each other, so a future `petgraph` bump that changed tie-breaking would
    /// have no automated tripwire here — see the same note on
    /// `PackageGraph::topological_order`.
    pub fn topological_order(&self) -> Result<Vec<&TaskNode>, EngineError> {
        let order = toposort(&self.graph, None).map_err(|cycle| EngineError::TaskGraphCycle {
            task: self.graph[cycle.node_id()].id.clone(),
        })?;

        let mut order = order
            .into_iter()
            .map(|index| &self.graph[index])
            .collect::<Vec<_>>();
        order.reverse();
        Ok(order)
    }

    pub fn node_count(&self) -> usize {
        self.graph.node_count()
    }

    pub fn edge_count(&self) -> usize {
        self.graph.edge_count()
    }

    fn node_index(&self, task_id: &TaskId) -> Option<NodeIndex> {
        self.indices_by_id.get(task_id).copied()
    }

    fn task_definition_candidates(
        &self,
        resolved_pipeline: &ResolvedPipeline,
        task_name: &TaskName,
    ) -> Vec<TaskId> {
        resolved_pipeline
            .tasks_by_id
            .keys()
            .filter(|task_id| &task_id.task == task_name)
            .cloned()
            .collect()
    }

    fn is_direct_upstream(
        &self,
        source_task_id: &TaskId,
        dependency_task_id: &TaskId,
        package_graph: &PackageGraph,
        root_package: &PackageName,
    ) -> bool {
        if &dependency_task_id.package == root_package {
            return false;
        }

        package_graph
            .dependencies_of(upstream_source_package(package_graph, source_task_id))
            .map(|dependencies| {
                dependencies
                    .into_iter()
                    .any(|dependency| dependency.name == dependency_task_id.package)
            })
            .unwrap_or(false)
    }

    fn is_transitive_upstream(
        &self,
        source_task_id: &TaskId,
        dependency_task_id: &TaskId,
        package_graph: &PackageGraph,
        root_package: &PackageName,
    ) -> bool {
        if &dependency_task_id.package == root_package {
            return false;
        }

        transitive_upstream_packages(
            package_graph,
            upstream_source_package(package_graph, source_task_id),
        )
        .map(|packages| {
            packages
                .into_iter()
                .any(|package_name| package_name == dependency_task_id.package)
        })
        .unwrap_or(false)
    }

    fn validate_acyclic(&self) -> Result<(), EngineError> {
        self.topological_order().map(|_| ())
    }
}

fn validate_cache_file_definition(
    task_id: &TaskId,
    definition: &TaskDefinition,
    diagnostics: &mut Vec<TaskValidationDiagnostic>,
) {
    if definition.cache_files.is_empty() {
        return;
    }
    if !definition.cache_enabled() {
        push_task_diagnostic(
            diagnostics,
            task_id,
            TaskValidationReason::CacheFilesRequireCache,
        );
    }

    for cache_file in definition
        .cache_files
        .iter()
        .filter(|pattern| !cache_file_pattern_stays_in_package(pattern))
    {
        push_task_diagnostic(
            diagnostics,
            task_id,
            TaskValidationReason::InvalidCacheFilePattern {
                pattern: cache_file.clone(),
            },
        );
    }

    for (role, patterns) in [
        ("input", definition.inputs.as_slice()),
        ("output", definition.outputs.as_slice()),
    ] {
        validate_cache_file_role_overlaps(
            CacheFileRoleValidation {
                task_id,
                definition,
                role,
                role_patterns: patterns,
            },
            diagnostics,
        );
    }
}

fn push_task_diagnostic(
    diagnostics: &mut Vec<TaskValidationDiagnostic>,
    task_id: &TaskId,
    reason: TaskValidationReason,
) {
    diagnostics.push(TaskValidationDiagnostic {
        task_id: task_id.clone(),
        reason,
    });
}

fn cache_file_pattern_stays_in_package(pattern: &str) -> bool {
    let (_, body) = luchta_glob::split_negation(pattern);
    pattern_stays_in_package(body)
}

struct CacheFileRoleValidation<'a> {
    task_id: &'a TaskId,
    definition: &'a TaskDefinition,
    role: &'static str,
    role_patterns: &'a [String],
}

fn validate_cache_file_role_overlaps(
    validation: CacheFileRoleValidation<'_>,
    diagnostics: &mut Vec<TaskValidationDiagnostic>,
) {
    let cache_files = validation
        .definition
        .cache_files
        .iter()
        .filter(|pattern| !luchta_glob::is_negated(pattern));
    let role_patterns_to_check = validation
        .role_patterns
        .iter()
        .filter(|pattern| !luchta_glob::is_negated(pattern));

    for (cache_file, pattern) in cache_files
        .flat_map(|cache_file| {
            role_patterns_to_check
                .clone()
                .map(move |pattern| (cache_file, pattern))
        })
        .filter(|(cache_file, pattern)| {
            patterns_obviously_overlap(cache_file, pattern)
                && !literal_overlap_is_excluded(
                    cache_file,
                    &validation.definition.cache_files,
                    pattern,
                    validation.role_patterns,
                )
        })
    {
        push_task_diagnostic(
            diagnostics,
            validation.task_id,
            TaskValidationReason::CacheFileOverlap {
                cache_file: cache_file.clone(),
                role: validation.role,
                pattern: pattern.clone(),
            },
        );
    }
}

fn pattern_stays_in_package(pattern: &str) -> bool {
    let path = std::path::Path::new(pattern);
    !path.is_absolute()
        && !path.components().any(|component| {
            matches!(
                component,
                std::path::Component::ParentDir
                    | std::path::Component::RootDir
                    | std::path::Component::Prefix(_)
            )
        })
}

fn patterns_obviously_overlap(left: &str, right: &str) -> bool {
    let (_, left) = luchta_glob::split_negation(left);
    let (_, right) = luchta_glob::split_negation(right);
    if left == right {
        return true;
    }

    literal_matches_pattern(left, right) || literal_matches_pattern(right, left)
}

fn literal_matches_pattern(literal: &str, pattern: &str) -> bool {
    if luchta_types::classify_pattern(literal) != luchta_types::InputSemantics::Literal {
        return false;
    }
    luchta_glob::build_path_glob(pattern).is_ok_and(|glob| {
        glob.compile_matcher()
            .is_match(luchta_glob::unescape_literal(literal))
    })
}

fn literal_overlap_is_excluded(
    cache_file: &str,
    cache_file_patterns: &[String],
    role_pattern: &str,
    role_patterns: &[String],
) -> bool {
    let cache_file_is_literal =
        luchta_types::classify_pattern(cache_file) == luchta_types::InputSemantics::Literal;
    let role_is_literal =
        luchta_types::classify_pattern(role_pattern) == luchta_types::InputSemantics::Literal;

    (cache_file_is_literal && literal_is_excluded(cache_file, role_patterns))
        || (role_is_literal && literal_is_excluded(role_pattern, cache_file_patterns))
}

fn literal_is_excluded(literal: &str, patterns: &[String]) -> bool {
    let literal = luchta_glob::unescape_literal(literal);
    patterns
        .iter()
        .filter(|pattern| luchta_glob::is_negated(pattern))
        .any(|pattern| {
            let (_, body) = luchta_glob::split_negation(pattern);
            luchta_glob::build_path_glob(body)
                .is_ok_and(|glob| glob.compile_matcher().is_match(&literal))
        })
}

impl ResolvedPipeline {
    fn build(
        package_graph: &PackageGraph,
        pipeline: &HashMap<TaskName, TaskDefinition>,
    ) -> Result<Self, EngineError> {
        let package_names = package_graph
            .topological_order()?
            .into_iter()
            .map(|package| package.name.clone())
            .collect::<HashSet<_>>();
        let parsed_pipeline = parse_pipeline_entries(pipeline, &package_names);
        let mut tasks_by_id = HashMap::new();
        let mut task_names_by_package = HashMap::new();
        let mut root_task_names = HashSet::new();
        let inputs_from_worker_by_id = HashMap::new();
        let mut global_tasks = HashMap::new();
        let mut package_tasks = HashMap::new();
        let mut root_tasks = HashMap::new();

        for (pipeline_key, definition) in parsed_pipeline {
            match pipeline_key {
                PipelineKey::Global { task } => {
                    global_tasks.insert(task, definition);
                }
                PipelineKey::Package { package, task } => {
                    package_tasks.insert((package, task), definition);
                }
                PipelineKey::Root { task } => {
                    root_tasks.insert(task, definition);
                }
            }
        }

        for package_name in package_graph
            .topological_order()?
            .into_iter()
            .map(|package| package.name.clone())
        {
            let mut task_names = HashSet::new();
            let skip_global_tasks_for_root = package_graph.root_package() == Some(&package_name);

            if !skip_global_tasks_for_root {
                for (task_name, definition) in &global_tasks {
                    let task_id = TaskId::new(package_name.clone(), task_name.clone());
                    tasks_by_id.insert(task_id, definition.clone());
                    task_names.insert(task_name.clone());
                }
            }

            for ((package, task_name), definition) in &package_tasks {
                if package == &package_name {
                    let task_id = TaskId::new(package_name.clone(), task_name.clone());
                    tasks_by_id.insert(task_id, definition.clone());
                    task_names.insert(task_name.clone());
                }
            }

            if !task_names.is_empty() {
                task_names_by_package.insert(package_name, task_names);
            }
        }

        for (task, definition) in root_tasks {
            let task_id = root_task_id(task.clone());
            tasks_by_id.insert(task_id, definition);
            root_task_names.insert(task);
        }

        Ok(Self {
            tasks_by_id,
            task_names_by_package,
            root_task_names,
            prune_reasons_by_id: HashMap::new(),
            inputs_from_worker_by_id,
        })
    }

    /// Runs the worker-mediated resolution phase over every expanded task that
    /// has a worker. Tasks without a worker are left untouched (pure ordering
    /// nodes). For each worker-task the resolver is asked for a decision:
    ///
    /// - `Accept`  → keep unchanged.
    /// - `Modify`  → replace the task's command in place.
    /// - `Prune`   → record for removal.
    /// - `Reject`  → run mode: record for removal (caller warns); check mode:
    ///   error out immediately.
    ///
    /// Returns the set of tasks to prune (applied separately via
    /// [`apply_prunes`]) so the caller can surface them.
    async fn resolve<R: TaskResolver>(
        &mut self,
        packages: &HashMap<PackageName, PackageResolveInfo>,
        worker_inputs: &WorkerInputNormalizer<'_>,
        resolver: &R,
        mode: ResolveMode,
    ) -> Result<Vec<PrunedTask>, ResolveError> {
        // Each task with a worker is resolved via an independent worker
        // round-trip (Accept / Modify / Prune / Reject). These round-trips are
        // IPC-bound and mutually independent, so they run concurrently (bounded)
        // rather than one-at-a-time. Task-graph mutations and prune collection
        // are then applied serially in a deterministic order, so diagnostics and
        // the resulting graph are identical to a sequential resolve.
        //
        // Deterministic iteration order so prune diagnostics are stable.
        let mut task_ids: Vec<TaskId> = self.tasks_by_id.keys().cloned().collect();
        task_ids.sort_by_key(TaskId::to_string);

        // Phase 1: build owned resolve requests for every task that has a worker.
        let mut requests: Vec<(TaskId, String, ResolveTask)> = Vec::new();
        for task_id in task_ids {
            let definition = &self.tasks_by_id[&task_id];
            let Some(worker) = definition.worker.clone() else {
                continue;
            };
            let info = packages.get(&task_id.package);
            let request = ResolveTask {
                id: task_id.to_string(),
                name: task_id.task.as_str().to_owned(),
                command: definition
                    .command
                    .clone()
                    .map(|command| command.trim().to_owned())
                    .unwrap_or_default(),
                package: task_id.package.as_str().to_owned(),
                cwd: info.and_then(|info| info.cwd.clone()),
                scripts: info.map(|info| info.scripts.clone()).unwrap_or_default(),
                inputs: definition.inputs.clone(),
                mode,
            };
            requests.push((task_id, worker, request));
        }

        // Phase 2: run the worker round-trips. Errors are among the outcomes.
        let mut outcomes = resolve_concurrently(resolver, requests).await;

        // Phase 3: apply outcomes serially in deterministic (sorted) order so
        // graph mutations, prune diagnostics, and any surfaced worker/reject
        // error match a sequential resolve regardless of completion order.
        let mut resolved_ids: Vec<TaskId> = outcomes.keys().cloned().collect();
        resolved_ids.sort_by_key(TaskId::to_string);

        let mut pruned = Vec::new();
        for task_id in resolved_ids {
            let Some(outcome) = outcomes.remove(&task_id) else {
                continue;
            };
            let result = outcome.map_err(|message| ResolveError::Worker {
                task: task_id.clone(),
                message,
            })?;
            match result.decision {
                ResolveDecision::Accept => {}
                ResolveDecision::Modify(modification) => {
                    self.apply_modification(&task_id, modification, worker_inputs);
                }
                ResolveDecision::Prune { reason } => {
                    pruned.push(PrunedTask {
                        task_id,
                        outcome: PruneOutcome::Pruned { reason },
                    });
                }
                ResolveDecision::Reject { message } => {
                    if mode == ResolveMode::Check {
                        return Err(ResolveError::Rejected {
                            task: task_id,
                            message,
                        });
                    }
                    pruned.push(PrunedTask {
                        task_id,
                        outcome: PruneOutcome::Rejected { message },
                    });
                }
            }
        }

        Ok(pruned)
    }

    /// Applies a worker's changes to a task's definition, with the inputs it
    /// added from outside the package mapped onto the workspace.
    fn apply_modification(
        &mut self,
        task_id: &TaskId,
        mut modification: TaskModification,
        worker_inputs: &WorkerInputNormalizer<'_>,
    ) {
        if modification.inputs.is_some() {
            self.inputs_from_worker_by_id.insert(task_id.clone(), true);
        }
        if let Some(definition) = self.tasks_by_id.get_mut(task_id) {
            modification.inputs = modification.inputs.map(|reported| {
                let normalized =
                    worker_inputs.normalize(&task_id.package, &definition.inputs, reported);
                definition.literal_inputs = normalized.literals;
                normalized.patterns
            });
            modification.apply_to(definition);
        }
    }

    /// Removes pruned tasks from the resolved pipeline so they never become
    /// graph nodes. Returns the set of removed ids for validation tolerance.
    fn apply_prunes(&mut self, pruned: &[PrunedTask]) -> HashSet<TaskId> {
        let mut removed = HashSet::new();
        for entry in pruned {
            self.prune_reasons_by_id
                .insert(entry.task_id.clone(), entry.outcome.describe());
            let task_id = &entry.task_id;
            self.tasks_by_id.remove(task_id);
            if let Some(task_names) = self.task_names_by_package.get_mut(&task_id.package) {
                // Only drop the task name for this package when no other task of
                // the same name survives in the package (each package has at most
                // one task per name, so this simply removes it).
                task_names.remove(&task_id.task);
                if task_names.is_empty() {
                    self.task_names_by_package.remove(&task_id.package);
                }
            }
            if is_root_task(task_id) {
                self.root_task_names.remove(&task_id.task);
            }
            removed.insert(task_id.clone());
        }
        removed
    }

    /// Injects worker-defined dependencies into tasks that use those workers.
    ///
    /// For each task with a configured worker, if that worker is defined and has
    /// non-empty `depends_on`, those dependencies are appended to the task's
    /// dependency list (deduped). This runs after resolution so worker `Modify`
    /// decisions cannot override injected deps, but before prune application.
    fn inject_worker_dependencies(
        &mut self,
        worker_definitions: &HashMap<String, WorkerDefinition>,
    ) {
        for definition in self.tasks_by_id.values_mut() {
            let Some(worker_name) = &definition.worker else {
                continue;
            };
            let Some(worker_def) = worker_definitions.get(worker_name) else {
                continue;
            };
            if worker_def.depends_on.is_empty() {
                continue;
            }
            // Dedupe against both the task's existing deps AND any duplicates
            // within the worker's own depends_on list (insert as we go).
            let mut existing: HashSet<DependsOn> = definition.depends_on.iter().cloned().collect();
            for dep in &worker_def.depends_on {
                if existing.insert(dep.clone()) {
                    definition.depends_on.push(dep.clone());
                }
            }
        }
    }

    #[allow(dead_code)]
    pub fn prune_reason(&self, task_id: &TaskId) -> Option<&str> {
        self.prune_reasons_by_id.get(task_id).map(String::as_str)
    }

    fn contains_package_task(&self, package_name: &PackageName, task_name: &TaskName) -> bool {
        self.task_names_by_package
            .get(package_name)
            .is_some_and(|task_names| task_names.contains(task_name))
    }

    fn contains_root_task(&self, task_name: &TaskName) -> bool {
        self.root_task_names.contains(task_name)
    }

    fn task_exists_in_any_package(&self, task_name: &TaskName) -> bool {
        self.task_names_by_package
            .values()
            .any(|task_names| task_names.contains(task_name))
    }
}

/// The lookups a dead-dependency check needs, bundled to keep the per-arm
/// helpers small and the public entry point at four arguments. Package names
/// are precomputed once so per-dependency checks avoid repeated graph walks.
struct DependencyContext<'a> {
    /// Names of every package in the workspace (precomputed from the graph).
    package_names: HashSet<PackageName>,
    resolved_pipeline: &'a ResolvedPipeline,
    /// Tasks intentionally pruned during resolution. A reference resolving to a
    /// pruned task is tolerated (dropped edge), not a dead-dependency error.
    pruned: &'a HashSet<TaskId>,
}

impl<'a> DependencyContext<'a> {
    fn new(
        package_graph: &PackageGraph,
        resolved_pipeline: &'a ResolvedPipeline,
        pruned: &'a HashSet<TaskId>,
    ) -> Self {
        // A failed topological order (cycle) leaves the set empty; the same
        // missing-package handling as before then applies.
        let package_names = package_graph
            .topological_order()
            .map(|packages| packages.into_iter().map(|node| node.name.clone()).collect())
            .unwrap_or_default();
        Self {
            package_names,
            resolved_pipeline,
            pruned,
        }
    }

    fn pruned_has_id(&self, task_id: &TaskId) -> bool {
        self.pruned.contains(task_id)
    }

    fn pruned_has_package_task(&self, task_name: &TaskName) -> bool {
        self.pruned
            .iter()
            .any(|task_id| &task_id.task == task_name && !is_root_task(task_id))
    }

    fn pruned_has_root_task(&self, task_name: &TaskName) -> bool {
        self.pruned
            .iter()
            .any(|task_id| &task_id.task == task_name && is_root_task(task_id))
    }

    fn package_exists(&self, package: &PackageName) -> bool {
        self.package_names.contains(package)
    }

    /// `name` dependency from a source task, resolved within its own scope.
    fn same_package_reason(
        &self,
        source_task_id: &TaskId,
        task_name: &TaskName,
    ) -> Option<DeadDependencyReason> {
        let (exists, pruned_match) = if is_root_task(source_task_id) {
            (
                self.resolved_pipeline.contains_root_task(task_name),
                self.pruned_has_root_task(task_name),
            )
        } else {
            let candidate = TaskId::new(source_task_id.package.clone(), task_name.clone());
            (
                self.resolved_pipeline.task_exists_in_any_package(task_name),
                self.pruned_has_id(&candidate) || self.pruned_has_package_task(task_name),
            )
        };
        (!exists && !pruned_match).then(|| DeadDependencyReason::UnknownTaskEverywhere {
            task: task_name.clone(),
        })
    }

    fn specific_reason(&self, task_id: &TaskId) -> Option<DeadDependencyReason> {
        if !self.package_exists(&task_id.package) {
            return Some(DeadDependencyReason::UnknownPackage {
                package: task_id.package.clone(),
            });
        }
        let exists = self
            .resolved_pipeline
            .contains_package_task(&task_id.package, &task_id.task);
        (!exists && !self.pruned_has_id(task_id)).then(|| {
            DeadDependencyReason::UnknownTaskInPackage {
                package: task_id.package.clone(),
                task: task_id.task.clone(),
            }
        })
    }

    fn upstream_reason(&self, task_name: &TaskName) -> Option<DeadDependencyReason> {
        let exists = self.resolved_pipeline.task_exists_in_any_package(task_name);
        (!exists && !self.pruned_has_package_task(task_name)).then(|| {
            DeadDependencyReason::UnknownTaskEverywhere {
                task: task_name.clone(),
            }
        })
    }

    fn root_reason(&self, task_name: &TaskName) -> Option<DeadDependencyReason> {
        let exists = self.resolved_pipeline.contains_root_task(task_name);
        (!exists && !self.pruned_has_root_task(task_name)).then(|| {
            DeadDependencyReason::UnknownRootTask {
                task: task_name.clone(),
            }
        })
    }

    /// Returns why `source_task_id`'s `dependency` is dead, or `None` when it
    /// resolves (or was intentionally pruned and is therefore tolerated).
    fn dead_dependency_reason(
        &self,
        source_task_id: &TaskId,
        dependency: &DependsOn,
    ) -> Option<DeadDependencyReason> {
        match dependency {
            DependsOn::SamePackage(task_name) => {
                self.same_package_reason(source_task_id, task_name)
            }
            DependsOn::Specific(task_id) => self.specific_reason(task_id),
            DependsOn::DirectUpstream(task_name) | DependsOn::TransitiveUpstream(task_name) => {
                self.upstream_reason(task_name)
            }
            DependsOn::Root(task_name) => self.root_reason(task_name),
        }
    }
}

pub(crate) fn transitive_upstream_packages(
    package_graph: &PackageGraph,
    package_name: &PackageName,
) -> Result<Vec<PackageName>, EngineError> {
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();

    enqueue_unvisited_dependencies(package_graph, package_name, &mut visited, &mut queue)?;

    while let Some(current) = queue.pop_front() {
        enqueue_unvisited_dependencies(package_graph, &current, &mut visited, &mut queue)?;
    }

    Ok(visited.into_iter().collect())
}

fn enqueue_unvisited_dependencies(
    package_graph: &PackageGraph,
    package_name: &PackageName,
    visited: &mut HashSet<PackageName>,
    queue: &mut VecDeque<PackageName>,
) -> Result<(), EngineError> {
    for dependency in package_graph.dependencies_of(package_name)? {
        if visited.insert(dependency.name.clone()) {
            queue.push_back(dependency.name.clone());
        }
    }
    Ok(())
}

fn upstream_source_package<'a>(
    package_graph: &'a PackageGraph,
    source_task_id: &'a TaskId,
) -> &'a PackageName {
    if source_task_id.package.is_root() {
        package_graph
            .root_package()
            .unwrap_or(&source_task_id.package)
    } else {
        &source_task_id.package
    }
}

fn parse_pipeline_entries(
    pipeline: &HashMap<TaskName, TaskDefinition>,
    package_names: &HashSet<PackageName>,
) -> Vec<(PipelineKey, TaskDefinition)> {
    let mut parsed = Vec::with_capacity(pipeline.len());

    for (raw_key, definition) in pipeline {
        let key_str = raw_key.as_str();

        let key = if let Some(task) = key_str.strip_prefix('#') {
            // `#task` root key. An empty task name (`#`) is malformed; skip it.
            if task.is_empty() {
                continue;
            }
            PipelineKey::Root {
                task: TaskName::from(task),
            }
        } else if let Some((package, task)) = key_str.split_once('#') {
            // `pkg#task` package-scoped key. Reject empty package or task names,
            // and drop keys for packages that are not in the workspace.
            let package_name = PackageName::from(package);
            if package.is_empty() || task.is_empty() || !package_names.contains(&package_name) {
                continue;
            }
            PipelineKey::Package {
                package: package_name,
                task: TaskName::from(task),
            }
        } else {
            PipelineKey::Global {
                task: raw_key.clone(),
            }
        };

        parsed.push((key, definition.clone()));
    }

    parsed
}

/// Returns true when a task declares a non-empty, non-whitespace command.
///
/// The run path trims commands before executing, so a blank command is
/// equivalent to no command and must not be treated as a misconfiguration.
fn has_non_blank_command(definition: &TaskDefinition) -> bool {
    definition
        .command
        .as_deref()
        .map(str::trim)
        .is_some_and(|command| !command.is_empty())
}

pub fn root_package_name() -> PackageName {
    PackageName::from(ROOT_PACKAGE_NAME)
}

pub fn root_task_id(task_name: TaskName) -> TaskId {
    TaskId::new(root_package_name(), task_name)
}

pub fn is_root_task(task_id: &TaskId) -> bool {
    task_id.is_root()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, HashMap, HashSet},
        fs,
        path::Path,
    };

    use tempfile::tempdir;

    use luchta_types::{
        CacheConfig, DependsOn, PackageName, TaskDefinition, TaskId, TaskName, WorkerDefinition,
    };
    use luchta_workspace::{PackageGraph, PackageNode};

    use super::{
        root_task_id, DeadDependencyReason, DependencyValidationError, ResolvedPipeline, TaskGraph,
        TaskValidationDiagnostic, TaskValidationReason,
    };
    use crate::EngineError;

    #[test]
    fn builds_direct_upstream_edges() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::DirectUpstream(TaskName::from("build"))],
                ..TaskDefinition::default()
            },
        )]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(task_graph.node_count(), 3);
        assert_eq!(task_graph.edge_count(), 2);
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/a", "build"),
            TaskId::new("@repo/b", "build")
        ));
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/b", "build"),
            TaskId::new("@repo/c", "build")
        ));

        let order = task_graph
            .topological_order()
            .expect("topological order")
            .into_iter()
            .map(|node| node.id.to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            order,
            vec![
                "@repo/c#build".to_string(),
                "@repo/b#build".to_string(),
                "@repo/a#build".to_string(),
            ]
        );
    }

    #[test]
    fn builds_transitive_upstream_edges() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::TransitiveUpstream(TaskName::from("build"))],
                ..TaskDefinition::default()
            },
        )]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(task_graph.node_count(), 3);
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/a", "build"),
            TaskId::new("@repo/b", "build")
        ));
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/a", "build"),
            TaskId::new("@repo/c", "build")
        ));
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/b", "build"),
            TaskId::new("@repo/c", "build")
        ));
    }

    #[test]
    fn same_package_dependencies_support_colons_in_task_names() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from(
                        "build:graphql-codegen",
                    ))],
                    ..TaskDefinition::default()
                },
            ),
            (
                TaskName::from("build:graphql-codegen"),
                TaskDefinition::default(),
            ),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/app", "build"),
            TaskId::new("@repo/app", "build:graphql-codegen")
        ));
    }

    #[test]
    fn package_scoped_override_shadows_global_for_own_package_only() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    weight: 1,
                    ..TaskDefinition::default()
                },
            ),
            (
                TaskName::from("@repo/b#build"),
                TaskDefinition {
                    weight: 5,
                    ..TaskDefinition::default()
                },
            ),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(
            task_graph
                .task_node(&TaskId::new("@repo/a", "build"))
                .map(|node| node.weight),
            Some(1)
        );
        assert_eq!(
            task_graph
                .task_node(&TaskId::new("@repo/b", "build"))
                .map(|node| node.weight),
            Some(5)
        );
        assert_eq!(
            task_graph
                .task_node(&TaskId::new("@repo/c", "build"))
                .map(|node| node.weight),
            Some(1)
        );
    }

    #[test]
    fn task_definition_prefers_package_override_over_global_definition() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("prepare"))],
                    weight: 1,
                    ..TaskDefinition::default()
                },
            ),
            (
                TaskName::from("@repo/b#build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("bundle"))],
                    weight: 5,
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("prepare"), TaskDefinition::default()),
            (TaskName::from("@repo/b#bundle"), TaskDefinition::default()),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(
            task_graph
                .task_definition(&TaskId::new("@repo/a", "build"))
                .expect("global definition for @repo/a")
                .depends_on,
            vec![DependsOn::SamePackage(TaskName::from("prepare"))]
        );
        assert_eq!(
            task_graph
                .task_definition(&TaskId::new("@repo/b", "build"))
                .expect("package override for @repo/b")
                .depends_on,
            vec![DependsOn::SamePackage(TaskName::from("bundle"))]
        );
        assert_eq!(
            task_graph
                .task_node(&TaskId::new("@repo/b", "build"))
                .map(|node| node.weight),
            Some(5)
        );
    }

    #[test]
    fn package_scoped_key_does_not_leak_onto_other_packages() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("@repo/b#build"),
            TaskDefinition {
                ..TaskDefinition::default()
            },
        )]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(task_graph
            .task_node(&TaskId::new("@repo/b", "build"))
            .is_some());
        assert!(task_graph
            .task_node(&TaskId::new("@repo/a", "build"))
            .is_none());
        assert!(task_graph
            .task_node(&TaskId::new("@repo/c", "build"))
            .is_none());
    }

    #[test]
    fn unknown_package_pipeline_key_is_skipped() {
        let package_graph = package_graph_chain();
        let pipeline =
            HashMap::from([(TaskName::from("nosuchpkg#build"), TaskDefinition::default())]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(task_graph.node_count(), 0);
    }

    #[test]
    fn pipeline_keys_with_empty_task_names_are_skipped() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            // `#` (empty root task) and `@repo/a#` (empty package task) are malformed.
            (TaskName::from("#"), TaskDefinition::default()),
            (TaskName::from("@repo/a#"), TaskDefinition::default()),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(task_graph.node_count(), 0);
    }

    #[test]
    fn blank_command_without_worker_is_not_flagged() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                // Whitespace-only command is equivalent to no command.
                command: Some("   ".to_string()),
                ..TaskDefinition::default()
            },
        )]);

        TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect("blank command without worker should not be a validation error");
    }

    #[test]
    fn root_task_same_package_dependency_on_another_root_task_is_not_flagged() {
        // A root task depending (via a bare task name) on another root task must
        // resolve against the root task set, not be reported as a dead dependency.
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([
            (
                TaskName::from("#release"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("audit"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("#audit"), TaskDefinition::default()),
        ]);

        // The graph links the two root tasks...
        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");
        assert!(has_edge(
            &task_graph,
            root_task_id(TaskName::from("release")),
            root_task_id(TaskName::from("audit")),
        ));
        // ...and validation must not flag it as dead.
        TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect("root-to-root same-package dependency should be valid");
    }

    #[test]
    fn root_task_same_package_dependency_on_undeclared_root_task_is_flagged() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("#release"),
            TaskDefinition {
                depends_on: vec![DependsOn::SamePackage(TaskName::from("ghost"))],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("undeclared root dependency should fail validation");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![TaskValidationDiagnostic {
                    task_id: root_task_id(TaskName::from("release")),
                    reason: TaskValidationReason::DeadDependencyReference {
                        dependency: DependsOn::SamePackage(TaskName::from("ghost")),
                        reason: DeadDependencyReason::UnknownTaskEverywhere {
                            task: TaskName::from("ghost"),
                        },
                    },
                }],
            }
        );
    }

    #[test]
    fn root_scoped_task_creates_singleton_root_node() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("#lint"),
            TaskDefinition {
                ..TaskDefinition::default()
            },
        )]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert_eq!(task_graph.node_count(), 1);
        assert!(task_graph
            .task_node(&root_task_id(TaskName::from("lint")))
            .is_some());
    }

    #[test]
    fn root_dependency_links_package_task_to_root_node() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::Root(TaskName::from("prepare"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("#prepare"), TaskDefinition::default()),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/app", "build"),
            root_task_id(TaskName::from("prepare"))
        ));
    }

    #[test]
    fn root_task_direct_upstream_dependency_uses_real_root_package_dependencies() {
        let package_graph = package_graph_with_root(
            "repo",
            &["@repo/app"],
            &[("@repo/app", &["@repo/lib"]), ("@repo/lib", &[])],
        );
        let pipeline = HashMap::from([
            (
                TaskName::from("#build-root"),
                TaskDefinition {
                    depends_on: vec![DependsOn::DirectUpstream(TaskName::from("build"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("build"), TaskDefinition::default()),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(has_edge(
            &task_graph,
            root_task_id(TaskName::from("build-root")),
            TaskId::new("@repo/app", "build")
        ));
    }

    #[test]
    fn root_task_transitive_upstream_dependency_uses_real_root_package_dependencies() {
        let package_graph = package_graph_with_root(
            "repo",
            &["@repo/app"],
            &[("@repo/app", &["@repo/lib"]), ("@repo/lib", &[])],
        );
        let pipeline = HashMap::from([
            (
                TaskName::from("#build-root"),
                TaskDefinition {
                    depends_on: vec![DependsOn::TransitiveUpstream(TaskName::from("build"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("build"), TaskDefinition::default()),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(has_edge(
            &task_graph,
            root_task_id(TaskName::from("build-root")),
            TaskId::new("@repo/app", "build")
        ));
        assert!(has_edge(
            &task_graph,
            root_task_id(TaskName::from("build-root")),
            TaskId::new("@repo/lib", "build")
        ));
    }

    #[test]
    fn missing_specific_dependency_is_ignored() {
        let task_graph =
            build_single_dep_graph(DependsOn::Specific(TaskId::new("@repo/other", "build")));

        assert_eq!(task_graph.edge_count(), 0);
    }

    #[test]
    fn missing_root_dependency_is_ignored() {
        let task_graph = build_single_dep_graph(DependsOn::Root(TaskName::from("prepare")));

        assert_eq!(task_graph.edge_count(), 0);
    }

    #[test]
    fn unresolvable_same_package_dependency_is_ignored() {
        let task_graph = build_single_dep_graph(DependsOn::SamePackage(TaskName::from("prepare")));

        assert_eq!(task_graph.edge_count(), 0);
    }

    #[test]
    fn same_package_dependency_does_not_resolve_across_packages() {
        // Regression: a SamePackage dependency must resolve ONLY within the
        // source package, even when another package declares the same task name
        // via a package-scoped key. Resolving it cross-package previously caused
        // a massive spurious cycle.
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            (
                // Global `build` (materialized per package) depends on same-package `gen`.
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("gen"))],
                    ..TaskDefinition::default()
                },
            ),
            (
                // `gen` is declared ONLY for package @repo/b.
                TaskName::from("@repo/b#gen"),
                TaskDefinition::default(),
            ),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("task graph builds");

        // @repo/b#build resolves its same-package gen.
        assert!(has_edge(
            &task_graph,
            TaskId::new("@repo/b", "build"),
            TaskId::new("@repo/b", "gen"),
        ));
        // @repo/a#build must NOT pick up @repo/b's gen (cross-package leak).
        assert!(!has_edge(
            &task_graph,
            TaskId::new("@repo/a", "build"),
            TaskId::new("@repo/b", "gen"),
        ));
        // @repo/c#build must NOT pick it up either.
        assert!(!has_edge(
            &task_graph,
            TaskId::new("@repo/c", "build"),
            TaskId::new("@repo/b", "gen"),
        ));
    }

    #[test]
    fn detects_cycle_between_same_package_tasks() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("lint"))],
                    ..TaskDefinition::default()
                },
            ),
            (
                TaskName::from("lint"),
                TaskDefinition {
                    depends_on: vec![DependsOn::SamePackage(TaskName::from("build"))],
                    ..TaskDefinition::default()
                },
            ),
        ]);

        let error = TaskGraph::build(&package_graph, &pipeline).expect_err("cycle expected");

        assert!(matches!(
            error,
            EngineError::TaskGraphCycle { task } if task == TaskId::new("@repo/app", "build")
                || task == TaskId::new("@repo/app", "lint")
        ));
    }

    #[test]
    fn validates_dead_same_package_dependency() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::SamePackage(TaskName::from("ghost"))],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("dead dependency expected");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![TaskValidationDiagnostic {
                    task_id: TaskId::new("@repo/app", "build"),
                    reason: TaskValidationReason::DeadDependencyReference {
                        dependency: DependsOn::SamePackage(TaskName::from("ghost")),
                        reason: DeadDependencyReason::UnknownTaskEverywhere {
                            task: TaskName::from("ghost"),
                        },
                    },
                }],
            }
        );
    }

    #[test]
    fn validates_dead_specific_dependency_for_unknown_task_and_package() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![
                    DependsOn::Specific(TaskId::new("@repo/missing", "build")),
                    DependsOn::Specific(TaskId::new("@repo/b", "ghost")),
                ],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("dead dependencies expected");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/a", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/b", "ghost")),
                            reason: DeadDependencyReason::UnknownTaskInPackage {
                                package: PackageName::from("@repo/b"),
                                task: TaskName::from("ghost"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/a", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/missing", "build")),
                            reason: DeadDependencyReason::UnknownPackage {
                                package: PackageName::from("@repo/missing"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/b", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/b", "ghost")),
                            reason: DeadDependencyReason::UnknownTaskInPackage {
                                package: PackageName::from("@repo/b"),
                                task: TaskName::from("ghost"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/b", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/missing", "build")),
                            reason: DeadDependencyReason::UnknownPackage {
                                package: PackageName::from("@repo/missing"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/c", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/b", "ghost")),
                            reason: DeadDependencyReason::UnknownTaskInPackage {
                                package: PackageName::from("@repo/b"),
                                task: TaskName::from("ghost"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/c", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::Specific(TaskId::new("@repo/missing", "build")),
                            reason: DeadDependencyReason::UnknownPackage {
                                package: PackageName::from("@repo/missing"),
                            },
                        },
                    },
                ],
            }
        );
    }

    #[test]
    fn validates_dead_root_dependency() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::Root(TaskName::from("audit-licenses"))],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("dead root dependency expected");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![TaskValidationDiagnostic {
                    task_id: TaskId::new("@repo/app", "build"),
                    reason: TaskValidationReason::DeadDependencyReference {
                        dependency: DependsOn::Root(TaskName::from("audit-licenses")),
                        reason: DeadDependencyReason::UnknownRootTask {
                            task: TaskName::from("audit-licenses"),
                        },
                    },
                }],
            }
        );
    }

    #[test]
    fn validates_dead_direct_upstream_dependency_when_no_direct_upstream_defines_task() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::DirectUpstream(TaskName::from("prepare"))],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("dead upstream dependency expected");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/a", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::DirectUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/b", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::DirectUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/c", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::DirectUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                ],
            }
        );
    }

    #[test]
    fn validates_dead_transitive_upstream_dependency_when_no_upstream_defines_task() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![DependsOn::TransitiveUpstream(TaskName::from("prepare"))],
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("dead transitive upstream dependency expected");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/a", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::TransitiveUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/b", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::TransitiveUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                    TaskValidationDiagnostic {
                        task_id: TaskId::new("@repo/c", "build"),
                        reason: TaskValidationReason::DeadDependencyReference {
                            dependency: DependsOn::TransitiveUpstream(TaskName::from("prepare")),
                            reason: DeadDependencyReason::UnknownTaskEverywhere {
                                task: TaskName::from("prepare"),
                            },
                        },
                    },
                ],
            }
        );
    }

    #[test]
    fn does_not_flag_transitive_upstream_dependency_when_upstream_defines_task() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::TransitiveUpstream(TaskName::from("prepare"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("@repo/c#prepare"), TaskDefinition::default()),
        ]);

        TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect("transitive upstream resolution should be tolerated");
    }

    #[test]
    fn does_not_flag_upstream_dependency_that_only_resolves_for_some_packages() {
        let package_graph = package_graph_chain();
        let pipeline = HashMap::from([
            (TaskName::from("build"), TaskDefinition::default()),
            (
                TaskName::from("@repo/b#build"),
                TaskDefinition {
                    depends_on: vec![DependsOn::DirectUpstream(TaskName::from("prepare"))],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("@repo/c#prepare"), TaskDefinition::default()),
        ]);

        TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect("partial upstream resolution should be tolerated");
    }

    #[test]
    fn considers_only_declared_tasks_during_validation() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([
            (
                TaskName::from("build"),
                TaskDefinition {
                    depends_on: vec![
                        DependsOn::SamePackage(TaskName::from("lint")),
                        DependsOn::Root(TaskName::from("audit-licenses")),
                    ],
                    ..TaskDefinition::default()
                },
            ),
            (TaskName::from("lint"), TaskDefinition::default()),
            (TaskName::from("#audit-licenses"), TaskDefinition::default()),
        ]);

        TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect("declared tasks should satisfy dependency validation");
    }

    #[test]
    fn reports_command_without_worker_validation_error() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                command: Some("echo build".to_string()),
                ..TaskDefinition::default()
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("command without worker should fail validation");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![TaskValidationDiagnostic {
                    task_id: TaskId::new("@repo/app", "build"),
                    reason: TaskValidationReason::CommandWithoutWorker,
                }],
            }
        );
    }

    #[test]
    fn reports_unknown_worker_validation_error() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                worker: Some("missing".to_string()),
                ..TaskDefinition::default()
            },
        )]);

        // No workers are defined, so referencing one is invalid.
        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
            .expect_err("unknown worker should fail validation");

        assert_eq!(
            error,
            DependencyValidationError::InvalidTasks {
                diagnostics: vec![TaskValidationDiagnostic {
                    task_id: TaskId::new("@repo/app", "build"),
                    reason: TaskValidationReason::UnknownWorker {
                        worker: "missing".to_string(),
                    },
                }],
            }
        );

        // A defined worker passes validation.
        let workers = HashMap::from([(
            "missing".to_string(),
            WorkerDefinition {
                command: "echo".to_string(),
                depends_on: vec![],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);
        TaskGraph::validate_tasks(&package_graph, &pipeline, &workers)
            .expect("defined worker should pass validation");
    }

    fn has_edge(task_graph: &TaskGraph, source_id: TaskId, target_id: TaskId) -> bool {
        let source_index = task_graph
            .as_graph()
            .node_indices()
            .find(|index| task_graph.as_graph()[*index].id == source_id);
        let target_index = task_graph
            .as_graph()
            .node_indices()
            .find(|index| task_graph.as_graph()[*index].id == target_id);

        match (source_index, target_index) {
            (Some(source), Some(target)) => task_graph.as_graph().contains_edge(source, target),
            _ => false,
        }
    }

    #[test]
    fn cache_files_require_cache_and_package_local_paths() {
        let diagnostics = cache_file_validation_diagnostics(TaskDefinition {
            cache_files: vec!["../outside.cache".to_owned()],
            ..TaskDefinition::default()
        });

        assert!(diagnostics
            .iter()
            .any(|diagnostic| diagnostic.reason == TaskValidationReason::CacheFilesRequireCache));
        assert!(diagnostics.iter().any(|diagnostic| matches!(
            &diagnostic.reason,
            TaskValidationReason::InvalidCacheFilePattern { pattern }
                if pattern == "../outside.cache"
        )));
    }

    #[test]
    fn cache_files_reject_obvious_input_and_output_overlap() {
        let diagnostics = cache_file_validation_diagnostics(TaskDefinition {
            cache: Some(CacheConfig::default()),
            inputs: vec!["src/**".to_owned()],
            outputs: vec!["reports/lint.json".to_owned()],
            cache_files: vec![
                "src/.eslintcache".to_owned(),
                "reports/lint.json".to_owned(),
            ],
            ..TaskDefinition::default()
        });
        let mut roles = diagnostics
            .iter()
            .filter_map(|diagnostic| match &diagnostic.reason {
                TaskValidationReason::CacheFileOverlap { role, .. } => Some(*role),
                _ => None,
            })
            .collect::<Vec<_>>();
        roles.sort_unstable();

        assert_eq!(roles, ["input", "output"]);
    }

    #[test]
    fn cache_files_accept_disjoint_paths_and_excluded_literal_overlap() {
        let package_graph = package_graph_single("@repo/app");
        let valid = HashMap::from([(
            TaskName::from("lint"),
            TaskDefinition {
                cache: Some(CacheConfig::default()),
                inputs: vec!["src/**".to_owned()],
                outputs: vec!["reports/**".to_owned()],
                cache_files: vec![".eslintcache".to_owned()],
                ..TaskDefinition::default()
            },
        )]);
        TaskGraph::validate_tasks(&package_graph, &valid, &HashMap::new())
            .expect("disjoint package-local cache files should validate");

        let excluded_overlap = HashMap::from([(
            TaskName::from("lint"),
            TaskDefinition {
                cache: Some(CacheConfig::default()),
                inputs: vec!["cache/input.bin".to_owned()],
                cache_files: vec!["cache/**".to_owned(), "!cache/input.bin".to_owned()],
                ..TaskDefinition::default()
            },
        )]);
        TaskGraph::validate_tasks(&package_graph, &excluded_overlap, &HashMap::new())
            .expect("cacheFiles exclusions should remove obvious literal overlaps");
    }

    fn cache_file_validation_diagnostics(
        definition: TaskDefinition,
    ) -> Vec<TaskValidationDiagnostic> {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(TaskName::from("lint"), definition)]);
        let DependencyValidationError::InvalidTasks { diagnostics } =
            TaskGraph::validate_tasks(&package_graph, &pipeline, &HashMap::new())
                .expect_err("cache file definition should be invalid");
        diagnostics
    }

    fn build_single_dep_graph(depends_on: DependsOn) -> TaskGraph {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                depends_on: vec![depends_on],
                ..TaskDefinition::default()
            },
        )]);

        TaskGraph::build(&package_graph, &pipeline).expect("task graph should build")
    }

    fn package_graph_chain() -> PackageGraph {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            PackageManifest {
                name: "@repo/a",
                dependencies: &["@repo/b"],
            },
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            PackageManifest {
                name: "@repo/b",
                dependencies: &["@repo/c"],
            },
        );
        write_package(
            temp_dir.path().join("packages/c/package.json"),
            PackageManifest {
                name: "@repo/c",
                dependencies: &[],
            },
        );

        PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), "@repo/a"),
            package_node(temp_dir.path().join("packages/b"), "@repo/b"),
            package_node(temp_dir.path().join("packages/c"), "@repo/c"),
        ])
        .expect("build package graph")
    }

    #[test]
    fn repro_global_task_specific_cross_package_dep() {
        // Mirrors the user's config: a GLOBAL `build:node` task that depends on a
        // package-scoped `@formative/babel-cli#build`, plus an explicit
        // package-scoped key for that babel build.
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/babel-cli/package.json"),
            PackageManifest {
                name: "@formative/babel-cli",
                dependencies: &[],
            },
        );
        write_package(
            temp_dir.path().join("packages/other/package.json"),
            PackageManifest {
                name: "@formative/other",
                dependencies: &[],
            },
        );
        let package_graph = PackageGraph::build(vec![
            package_node(
                temp_dir.path().join("packages/babel-cli"),
                "@formative/babel-cli",
            ),
            package_node(temp_dir.path().join("packages/other"), "@formative/other"),
        ])
        .expect("build package graph");

        let pipeline = HashMap::from([
            (
                TaskName::from("build:node"),
                TaskDefinition {
                    depends_on: vec![DependsOn::Specific(TaskId::new(
                        "@formative/babel-cli",
                        "build",
                    ))],
                    worker: Some("yarn".to_string()),
                    ..TaskDefinition::default()
                },
            ),
            (
                TaskName::from("@formative/babel-cli#build"),
                TaskDefinition {
                    worker: Some("yarn".to_string()),
                    ..TaskDefinition::default()
                },
            ),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        let other_build_node = TaskId::new("@formative/other", "build:node");
        let babel_build = TaskId::new("@formative/babel-cli", "build");

        // The babel build node must exist.
        assert!(
            task_graph.task_node(&babel_build).is_some(),
            "expected @formative/babel-cli#build node to exist"
        );
        // @formative/other#build:node must depend on @formative/babel-cli#build.
        let deps: Vec<_> = task_graph
            .dependencies_of(&other_build_node)
            .into_iter()
            .map(|node| node.id.clone())
            .collect();
        assert!(
            deps.contains(&babel_build),
            "expected {other_build_node} to depend on {babel_build}, got {deps:?}"
        );
    }

    #[test]
    fn global_tasks_skip_named_root_package_expansion() {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("package.json"),
            PackageManifest {
                name: "repo",
                dependencies: &[],
            },
        );
        write_package(
            temp_dir.path().join("packages/app/package.json"),
            PackageManifest {
                name: "app",
                dependencies: &[],
            },
        );

        let package_graph = PackageGraph::build(vec![
            package_node(temp_dir.path(), "repo"),
            package_node(temp_dir.path().join("packages/app"), "app"),
        ])
        .expect("build package graph")
        .with_root_package(PackageName::from("repo"));

        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                worker: Some("yarn".to_string()),
                ..TaskDefinition::default()
            },
        )]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        assert!(
            task_graph
                .task_node(&TaskId::new("repo", "build"))
                .is_none(),
            "expected bare global task to skip named root package"
        );
        assert!(
            task_graph.task_node(&TaskId::new("app", "build")).is_some(),
            "expected bare global task to expand to child package"
        );
    }

    fn package_graph_single(name: &str) -> PackageGraph {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/app/package.json"),
            PackageManifest {
                name,
                dependencies: &[],
            },
        );

        PackageGraph::build(vec![package_node(
            temp_dir.path().join("packages/app"),
            name,
        )])
        .expect("build package graph")
    }

    fn package_graph_with_root(
        root_name: &str,
        root_dependencies: &[&str],
        packages: &[(&str, &[&str])],
    ) -> PackageGraph {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("package.json"),
            PackageManifest {
                name: root_name,
                dependencies: root_dependencies,
            },
        );

        let mut nodes = vec![package_node(temp_dir.path(), root_name)];

        for (name, dependencies) in packages {
            let package_dir = temp_dir
                .path()
                .join("packages")
                .join(name.rsplit('/').next().expect("package segment"));
            write_package(
                package_dir.join("package.json"),
                PackageManifest { name, dependencies },
            );
            nodes.push(package_node(package_dir, name));
        }

        PackageGraph::build(nodes)
            .expect("build package graph")
            .with_root_package(PackageName::from(root_name))
    }

    fn package_node(path: impl AsRef<Path>, name: &str) -> PackageNode {
        PackageNode::new(PackageName::from(name), path.as_ref())
    }

    struct PackageManifest<'a> {
        name: &'a str,
        dependencies: &'a [&'a str],
    }

    fn write_package(path: impl AsRef<Path>, manifest: PackageManifest<'_>) {
        let dependencies_json = manifest.dependency_entries_json();
        let name = manifest.name;
        write_json(
            path,
            &format!(
                r#"{{
                    "name": "{name}",
                    "scripts": {{ "build": "echo build" }},
                    "dependencies": {dependencies_json},
                    "devDependencies": {{}}
                }}"#
            ),
        );
    }

    impl PackageManifest<'_> {
        fn dependency_entries_json(&self) -> String {
            if self.dependencies.is_empty() {
                return "{}".to_string();
            }

            let joined = self
                .dependencies
                .iter()
                .map(|name| format!(r#""{name}": "workspace:*""#))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{ {joined} }}")
        }
    }

    fn write_json(path: impl AsRef<Path>, contents: &str) {
        let path = path.as_ref();
        fs::create_dir_all(path.parent().expect("parent dir")).expect("create parent dir");
        fs::write(path, contents).expect("write json");
    }

    // ---- Resolution-phase tests (Task 3 + Task 4) -------------------------

    use super::{
        PackageResolveInfo, PruneOutcome, PrunedTask, ResolveError, TaskResolver,
        WorkerInputNormalizer,
    };
    use crate::worker::protocol::{ResolveMode, ResolveResult, ResolveTask, TaskModification};

    /// Stub resolver driven by a closure mapping a `ResolveTask` to a result.
    struct StubResolver<F>(F);

    impl<F> TaskResolver for StubResolver<F>
    where
        F: Fn(&ResolveTask) -> ResolveResult + Sync,
    {
        async fn resolve(
            &self,
            _worker: &str,
            request: ResolveTask,
        ) -> Result<ResolveResult, String> {
            Ok((self.0)(&request))
        }
    }

    /// Two independent packages `@repo/a` and `@repo/b`, no deps.
    fn package_graph_pair() -> PackageGraph {
        let temp_dir = tempdir().expect("create temp dir");
        write_package(
            temp_dir.path().join("packages/a/package.json"),
            PackageManifest {
                name: "@repo/a",
                dependencies: &[],
            },
        );
        write_package(
            temp_dir.path().join("packages/b/package.json"),
            PackageManifest {
                name: "@repo/b",
                dependencies: &[],
            },
        );
        PackageGraph::build(vec![
            package_node(temp_dir.path().join("packages/a"), "@repo/a"),
            package_node(temp_dir.path().join("packages/b"), "@repo/b"),
        ])
        .expect("build package graph")
    }

    fn worker_task(depends_on: Vec<DependsOn>) -> TaskDefinition {
        TaskDefinition {
            depends_on,
            worker: Some("yarn".to_string()),
            ..TaskDefinition::default()
        }
    }

    fn empty_resolve_info() -> HashMap<PackageName, PackageResolveInfo> {
        HashMap::new()
    }

    /// Asserts that the graph contains a node for the given package/task.
    fn assert_in_graph(graph: &TaskGraph, package: &str, task: &str) {
        assert!(
            graph.task_node(&TaskId::new(package, task)).is_some(),
            "expected {package}#{task} to be a graph node"
        );
    }

    /// Asserts that the graph does NOT contain a node for the given package/task.
    fn assert_not_in_graph(graph: &TaskGraph, package: &str, task: &str) {
        assert!(
            graph.task_node(&TaskId::new(package, task)).is_none(),
            "expected {package}#{task} to be absent (pruned)"
        );
    }

    /// Asserts that `pruned` contains exactly the given task id with a
    /// `Pruned` outcome.
    fn assert_single_prune(pruned: &[PrunedTask], package: &str, task: &str) {
        assert_eq!(pruned.len(), 1, "expected exactly one pruned task");
        assert_eq!(pruned[0].task_id, TaskId::new(package, task));
        assert!(matches!(pruned[0].outcome, PruneOutcome::Pruned { .. }));
    }

    /// Asserts the resolved task `@repo/a#build` in `graph` has the expected
    /// command, dependencies, and weight (mirrored on its graph node).
    fn assert_app_build_spec(
        graph: &TaskGraph,
        command: &str,
        depends_on: Vec<DependsOn>,
        weight: u32,
    ) {
        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task kept");
        assert_eq!(definition.command.as_deref(), Some(command));
        assert_eq!(definition.depends_on, depends_on);
        assert_eq!(definition.weight, weight);
        assert_eq!(graph.task_node(&task_id).expect("node").weight, weight);
    }

    #[tokio::test]
    async fn resolution_prunes_tasks_the_worker_drops() {
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        // Worker accepts @repo/a#build, prunes @repo/b#build.
        let resolver = StubResolver(|request: &ResolveTask| {
            if request.package == "@repo/b" {
                ResolveResult::prune(Some("script `build` not found in package `@repo/b`".into()))
            } else {
                ResolveResult::accept()
            }
        });

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert_in_graph(&graph, "@repo/a", "build");
        assert_not_in_graph(&graph, "@repo/b", "build");
        assert_single_prune(&pruned, "@repo/b", "build");
    }

    /// Resolver that awaits an async delay for a chosen package before
    /// returning `decision`, so worker round-trips complete out of order
    /// without blocking the executor thread.
    struct DelayingResolver {
        slow_package: &'static str,
        delay: std::time::Duration,
        decision: fn(&ResolveTask) -> ResolveResult,
    }

    impl TaskResolver for DelayingResolver {
        async fn resolve(
            &self,
            _worker: &str,
            request: ResolveTask,
        ) -> Result<ResolveResult, String> {
            if request.package == self.slow_package {
                tokio::time::sleep(self.delay).await;
            }
            Ok((self.decision)(&request))
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_resolution_prunes_are_deterministically_ordered() {
        // Resolution runs worker round-trips concurrently. A resolver that
        // completes out of order (the lexicographically-first task finishes
        // last) must still yield a `pruned` list in stable sorted-by-task-id
        // order, and a graph identical to a sequential resolve.
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        let resolver = DelayingResolver {
            slow_package: "@repo/a",
            delay: std::time::Duration::from_millis(50),
            decision: |request| ResolveResult::prune(Some(format!("drop {}", request.package))),
        };

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert_not_in_graph(&graph, "@repo/a", "build");
        assert_not_in_graph(&graph, "@repo/b", "build");
        // Both pruned, ordered deterministically by task id (a before b) even
        // though b's round-trip completes first.
        let ordered: Vec<String> = pruned
            .iter()
            .map(|entry| entry.task_id.to_string())
            .collect();
        let mut expected = ordered.clone();
        expected.sort();
        assert_eq!(ordered, expected, "pruned list must be sorted by task id");
        assert_eq!(pruned.len(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_check_mode_reject_surfaces_first_task_in_sorted_order() {
        // In check mode a `Reject` is fatal. When multiple tasks reject and
        // complete out of order, the surfaced error must be the
        // lexicographically-first task's, matching the old sequential resolve.
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        // `@repo/a` (sorts first) is slow, so `@repo/b` rejects first in wall
        // time; the surfaced error must still be `@repo/a`.
        let resolver = DelayingResolver {
            slow_package: "@repo/a",
            delay: std::time::Duration::from_millis(50),
            decision: |request| ResolveResult::reject(format!("rejected {}", request.package)),
        };

        let error = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Check,
        )
        .await
        .expect_err("check-mode reject must fail");

        match error {
            EngineError::Resolve(ResolveError::Rejected { task, .. }) => {
                assert_eq!(task.to_string(), "@repo/a#build");
            }
            other => panic!("expected Rejected error, got {other:?}"),
        }
    }

    /// Fails `t000` slowly and `t001` at once; accepts anything else. Counts
    /// the requests it was sent.
    #[derive(Default)]
    struct FailingResolver {
        started: std::sync::atomic::AtomicUsize,
    }

    impl TaskResolver for FailingResolver {
        async fn resolve(
            &self,
            _worker: &str,
            request: ResolveTask,
        ) -> Result<ResolveResult, String> {
            self.started
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if request.name != "t001" {
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            match request.name.as_str() {
                "t000" | "t001" => Err(format!("{} got no answer", request.name)),
                _ => Ok(ResolveResult::accept()),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn resolution_starts_no_requests_after_an_error() {
        let max_in_flight =
            std::thread::available_parallelism().map_or(4, std::num::NonZeroUsize::get);
        let pipeline = (0..max_in_flight * 3)
            .map(|index| {
                let name = TaskName::from(format!("@repo/a#t{index:03}").as_str());
                (name, worker_task(vec![]))
            })
            .collect();
        let resolver = FailingResolver::default();

        let error = TaskGraph::build_resolved(
            &package_graph_pair(),
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect_err("a failed request fails the build");

        let started = resolver.started.load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(started, max_in_flight, "requests started after the error");
        // `t001` failed first, but `t000` sorts before it.
        match error {
            EngineError::Resolve(ResolveError::Worker { task, .. }) => {
                assert_eq!(task.to_string(), "@repo/a#t000");
            }
            other => panic!("expected Worker error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn resolution_modify_updates_command_depends_on_and_weight() {
        let package_graph = package_graph_single("@repo/a");
        // Start with weight 1 and a same-package dependency.
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                weight: 1,
                ..worker_task(vec![DependsOn::SamePackage(TaskName::from("prepare"))])
            },
        )]);

        // Worker replaces command, dependency list, and weight.
        let resolver = StubResolver(|_: &ResolveTask| {
            ResolveResult::modify(TaskModification {
                command: Some("compile".to_owned()),
                depends_on: Some(vec![DependsOn::DirectUpstream(TaskName::from("build"))]),
                weight: Some(7),
                dependencies: None,
                inputs: None,
                tool_version: None,
            })
        });
        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());
        assert_app_build_spec(
            &graph,
            "compile",
            vec![DependsOn::DirectUpstream(TaskName::from("build"))],
            7,
        );
        let task_id = TaskId::new("@repo/a", "build");
        assert!(
            !graph.inputs_from_worker(&task_id),
            "non-input worker modifications must not mark inputs as worker-provided"
        );
    }

    #[tokio::test]
    async fn resolution_modify_command_only_leaves_other_fields_intact() {
        let package_graph = package_graph_single("@repo/a");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                weight: 3,
                ..worker_task(vec![DependsOn::SamePackage(TaskName::from("prepare"))])
            },
        )]);

        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::modify_command("compile"));
        let (graph, _pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        // Only the command changed; depends_on and weight are untouched.
        assert_app_build_spec(
            &graph,
            "compile",
            vec![DependsOn::SamePackage(TaskName::from("prepare"))],
            3,
        );
    }

    #[tokio::test]
    async fn reject_warns_and_prunes_in_run_mode_but_errors_in_check_mode() {
        let package_graph = package_graph_single("@repo/a");
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);
        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::reject("nope"));

        // Run mode: downgraded to a prune.
        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("run-mode resolve succeeds");
        assert_eq!(graph.node_count(), 0);
        assert_eq!(pruned.len(), 1);
        assert!(pruned[0].outcome.is_rejected());

        // Check mode: a Reject is a hard error.
        let error = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &HashMap::new(),
            &resolver,
            ResolveMode::Check,
        )
        .await
        .expect_err("check-mode reject errors");
        assert!(matches!(
            error,
            EngineError::Resolve(ResolveError::Rejected { .. })
        ));
    }

    #[tokio::test]
    async fn dependent_still_runs_when_its_dependency_is_pruned() {
        // @repo/b#build depends on a specific @repo/a#build; @repo/a#build is pruned.
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            worker_task(vec![DependsOn::Specific(TaskId::new("@repo/a", "build"))]),
        )]);
        let resolver = StubResolver(|request: &ResolveTask| {
            if request.package == "@repo/a" {
                ResolveResult::prune(None)
            } else {
                ResolveResult::accept()
            }
        });
        let workers = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        // Dependent survives; the dropped edge does not abort the run.
        assert_in_graph(&graph, "@repo/b", "build");
        assert_not_in_graph(&graph, "@repo/a", "build");

        // Validation tolerates the reference to the pruned dependency.
        let pruned_ids: HashSet<TaskId> = pruned.iter().map(|e| e.task_id.clone()).collect();
        TaskGraph::validate_tasks_with_pruned(&package_graph, &pipeline, &workers, &pruned_ids)
            .expect("dependency on a pruned task is tolerated");
    }

    #[test]
    fn dependency_on_a_genuinely_unknown_task_still_errors() {
        // No resolution / no prunes: a dependency on a never-declared specific
        // task must still surface as a dead dependency.
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            worker_task(vec![DependsOn::Specific(TaskId::new("@repo/a", "ghost"))]),
        )]);
        let workers = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let error =
            TaskGraph::validate_tasks(&package_graph, &pipeline, &workers).expect_err("dead");
        let DependencyValidationError::InvalidTasks { diagnostics } = error;
        assert!(diagnostics.iter().any(|diagnostic| matches!(
            &diagnostic.reason,
            TaskValidationReason::DeadDependencyReference {
                reason: DeadDependencyReason::UnknownTaskInPackage { task, .. },
                ..
            } if task.as_str() == "ghost"
        )));
    }

    #[test]
    fn worker_depends_on_unknown_task_fails_validation() {
        let package_graph = package_graph_single("@repo/app");
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);
        let workers = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![DependsOn::Root(TaskName::from("missing"))],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let error = TaskGraph::validate_tasks(&package_graph, &pipeline, &workers)
            .expect_err("worker-injected dead dependency should fail validation");
        let DependencyValidationError::InvalidTasks { diagnostics } = error;
        assert!(diagnostics.iter().any(|diagnostic| matches!(
            &diagnostic.reason,
            TaskValidationReason::DeadDependencyReference {
                dependency,
                reason: DeadDependencyReason::UnknownRootTask { task },
            } if dependency == &DependsOn::Root(TaskName::from("missing")) && task.as_str() == "missing"
        )));
    }

    #[test]
    fn worker_depends_on_pruned_task_is_tolerated_during_validation() {
        let package_graph = package_graph_pair();
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);
        let workers = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![DependsOn::Specific(TaskId::new("@repo/a", "build"))],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);
        let pruned_ids = HashSet::from([TaskId::new("@repo/a", "build")]);

        TaskGraph::validate_tasks_with_pruned(&package_graph, &pipeline, &workers, &pruned_ids)
            .expect("worker-injected dependency on pruned task should be tolerated");
    }

    // ==========================================================================
    // Worker dependency injection tests
    // ==========================================================================

    #[tokio::test]
    async fn worker_dep_injection_no_worker_or_empty_deps_no_change() {
        // (a) bare-string worker config (no deps) / worker with empty deps / task with no worker
        // => task unchanged (no injected edges).
        let package_graph = package_graph_single("@repo/a");

        // Task with worker that has no depends_on
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::accept());

        // Worker definition with empty depends_on
        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());
        // Task has no dependencies
        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task exists");
        assert!(definition.depends_on.is_empty());
    }

    #[tokio::test]
    async fn worker_dep_injection_injects_to_all_tasks_using_worker() {
        // (b) object worker config with dependsOn => deps injected into EVERY task using that worker
        let package_graph = package_graph_pair();

        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::accept());

        // Worker with depends_on = [DirectUpstream("prepare")]
        let injected_dep = DependsOn::DirectUpstream(TaskName::from("prepare"));
        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![injected_dep.clone()],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());

        // Both @repo/a#build and @repo/b#build should have the injected dep
        for pkg in ["@repo/a", "@repo/b"] {
            let task_id = TaskId::new(pkg, "build");
            let definition = graph.task_definition(&task_id).expect("task exists");
            assert!(
                definition.depends_on.contains(&injected_dep),
                "task {pkg}#build should have injected dep"
            );
        }
    }

    #[tokio::test]
    async fn worker_dep_injection_survives_worker_modify() {
        // (c) injected worker deps SURVIVE a worker `Modify(depends_on=[...])`
        // (because inject runs after resolve)
        let package_graph = package_graph_single("@repo/a");

        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        // Worker Modify changes depends_on to something else
        let resolver = StubResolver(|_: &ResolveTask| {
            ResolveResult::modify(TaskModification {
                command: None,
                depends_on: Some(vec![DependsOn::SamePackage(TaskName::from("other"))]),
                weight: None,
                dependencies: None,
                inputs: None,
                tool_version: None,
            })
        });

        // Worker definition has its own depends_on
        let injected_dep = DependsOn::DirectUpstream(TaskName::from("prepare"));
        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![injected_dep.clone()],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());

        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task exists");

        // The worker's Modify(depends_on) was applied first
        assert!(
            definition
                .depends_on
                .contains(&DependsOn::SamePackage(TaskName::from("other"))),
            "worker Modify depends_on should be present"
        );
        // And the injected dep is ALSO present (appended after)
        assert!(
            definition.depends_on.contains(&injected_dep),
            "injected worker dep should survive Modify"
        );
    }

    #[tokio::test]
    async fn worker_modify_inputs_replace_declared_inputs() {
        let package_graph = package_graph_single("@repo/a");
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                inputs: vec!["src/**".to_owned(), "package.json".to_owned()],
                ..worker_task(vec![])
            },
        )]);

        let resolver = StubResolver(|request: &ResolveTask| {
            assert_eq!(
                request.inputs,
                vec!["src/**".to_owned(), "package.json".to_owned()]
            );
            ResolveResult::modify(TaskModification {
                inputs: Some(vec!["generated/**".to_owned()]),
                ..TaskModification::default()
            })
        });

        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());

        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task exists");
        assert_eq!(definition.inputs, vec!["generated/**".to_owned()]);
        assert!(graph.inputs_from_worker(&task_id));
    }

    #[tokio::test]
    async fn worker_dep_injection_dedupes_with_existing_dep() {
        // (d) injected dep + task's OWN identical dep => deduped (single edge, no panic)
        let package_graph = package_graph_single("@repo/a");

        let injected_dep = DependsOn::DirectUpstream(TaskName::from("prepare"));
        // Task already has this dep
        let pipeline = HashMap::from([(
            TaskName::from("build"),
            worker_task(vec![injected_dep.clone()]),
        )]);

        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::accept());

        // Worker tries to inject the same dep
        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![injected_dep.clone()],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());

        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task exists");

        // Count occurrences: should be exactly 1 (deduped)
        let count = definition
            .depends_on
            .iter()
            .filter(|d| *d == &injected_dep)
            .count();
        assert_eq!(count, 1, "dep should be deduped, not duplicated");
    }

    #[tokio::test]
    async fn worker_dep_injection_tolerates_pruned_or_missing_target() {
        // (e) injected dep pointing at a pruned or nonexistent task => build does NOT fail
        let package_graph = package_graph_single("@repo/a");

        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);

        // Prune the build task
        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::prune(None));

        // Worker definition has depends_on pointing somewhere
        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![DependsOn::Specific(TaskId::new("@repo/a", "nonexistent"))],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        // Build should succeed without error
        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        // Task was pruned, so graph is empty
        assert_eq!(graph.node_count(), 0);
        assert_eq!(pruned.len(), 1);
    }

    #[tokio::test]
    async fn resolve_retains_prune_reason_after_apply_prunes() {
        let package_graph = package_graph_single("@repo/a");
        let pipeline = HashMap::from([(TaskName::from("build"), worker_task(vec![]))]);
        let resolver = StubResolver(|_: &ResolveTask| {
            ResolveResult::prune(Some("missing script".to_string()))
        });

        let mut resolved_pipeline =
            ResolvedPipeline::build(&package_graph, &pipeline).expect("build resolved pipeline");
        let pruned = resolved_pipeline
            .resolve(
                &empty_resolve_info(),
                &WorkerInputNormalizer::new(&package_graph),
                &resolver,
                ResolveMode::Run,
            )
            .await
            .expect("resolve pruned tasks");
        let task_id = TaskId::new("@repo/a", "build");

        assert_eq!(pruned.len(), 1);
        assert_eq!(resolved_pipeline.prune_reason(&task_id), None);

        resolved_pipeline.apply_prunes(&pruned);

        assert_eq!(
            resolved_pipeline.prune_reason(&task_id),
            Some("missing script")
        );
    }

    #[tokio::test]
    async fn worker_dep_injection_for_task_without_worker_unchanged() {
        // Task without a worker should not get deps injected
        let package_graph = package_graph_single("@repo/a");

        let pipeline = HashMap::from([(
            TaskName::from("build"),
            TaskDefinition {
                worker: None,
                ..TaskDefinition::default()
            },
        )]);

        let resolver = StubResolver(|_: &ResolveTask| ResolveResult::accept());

        let workers: HashMap<String, WorkerDefinition> = HashMap::from([(
            "yarn".to_string(),
            WorkerDefinition {
                command: "yarn".to_string(),
                depends_on: vec![DependsOn::DirectUpstream(TaskName::from("prepare"))],
                env: BTreeMap::new(),
                cache: None,
            },
        )]);

        let (graph, pruned) = TaskGraph::build_resolved(
            &package_graph,
            &pipeline,
            &empty_resolve_info(),
            &workers,
            &resolver,
            ResolveMode::Run,
        )
        .await
        .expect("build resolved graph");

        assert!(pruned.is_empty());

        let task_id = TaskId::new("@repo/a", "build");
        let definition = graph.task_definition(&task_id).expect("task exists");
        // No worker, so no injection
        assert!(definition.depends_on.is_empty());
    }

    /// Regression guard for lage issue #881
    /// (<https://github.com/microsoft/lage/issues/881>): "Dependencies not
    /// calculated properly for subtrees of noop tasks".
    ///
    /// In lage, a chain of noop (no-worker) tasks between two real tasks could
    /// lose the transitive dependency, allowing a downstream script to run
    /// before its upstream script. Luchta keeps noop tasks as first-class graph
    /// nodes and never collapses noop chains, so the edge `d -> a` is preserved
    /// transitively through `d -> c(noop) -> b(noop) -> a`.
    ///
    /// Topology (script <- noop <- noop <- script):
    ///   a = script (has worker), depended on by
    ///   b = noop, depended on by
    ///   c = noop, depended on by
    ///   d = script (has worker)
    #[test]
    fn noop_chain_preserves_transitive_dependency_ordering() {
        let package_graph = package_graph_single("@repo/app");

        let script = |dep: Option<&str>| TaskDefinition {
            worker: Some("yarn".to_string()),
            command: Some("echo run".to_string()),
            depends_on: dep
                .map(|name| vec![DependsOn::Specific(TaskId::new("@repo/app", name))])
                .unwrap_or_default(),
            ..TaskDefinition::default()
        };
        let noop = |dep: &str| TaskDefinition {
            depends_on: vec![DependsOn::Specific(TaskId::new("@repo/app", dep))],
            ..TaskDefinition::default()
        };

        let pipeline = HashMap::from([
            (TaskName::from("a"), script(None)),
            (TaskName::from("b"), noop("a")),
            (TaskName::from("c"), noop("b")),
            (TaskName::from("d"), script(Some("c"))),
        ]);

        let task_graph = TaskGraph::build(&package_graph, &pipeline).expect("build task graph");

        let a = TaskId::new("@repo/app", "a");
        let b = TaskId::new("@repo/app", "b");
        let c = TaskId::new("@repo/app", "c");
        let d = TaskId::new("@repo/app", "d");

        // All four nodes (including the two noops) survive graph construction.
        for id in [&a, &b, &c, &d] {
            assert!(
                task_graph.task_node(id).is_some(),
                "expected node {id} to exist in the task graph"
            );
        }

        // The chain edges are preserved through the noop tasks.
        assert!(
            has_edge(&task_graph, d.clone(), c.clone()),
            "d should depend on c"
        );
        assert!(
            has_edge(&task_graph, c.clone(), b.clone()),
            "c should depend on b"
        );
        assert!(
            has_edge(&task_graph, b.clone(), a.clone()),
            "b should depend on a"
        );

        // Transitive dependency closure of `d` must reach the upstream script `a`
        // through the noop chain — this is the exact behaviour lage #881 lost.
        let mut closure = HashSet::new();
        let mut stack = vec![d.clone()];
        while let Some(current) = stack.pop() {
            for dep in task_graph.dependencies_of(&current) {
                if closure.insert(dep.id.clone()) {
                    stack.push(dep.id.clone());
                }
            }
        }
        assert!(
            closure.contains(&a),
            "transitive dependencies of {d} must include upstream script {a}, got {closure:?}"
        );

        // Topological order must place the upstream script `a` before the
        // downstream script `d`.
        let order = task_graph
            .topological_order()
            .expect("topological order")
            .into_iter()
            .map(|node| node.id.clone())
            .collect::<Vec<_>>();
        let pos = |id: &TaskId| {
            order
                .iter()
                .position(|node| node == id)
                .unwrap_or_else(|| panic!("{id} missing from topological order"))
        };
        assert!(
            pos(&a) < pos(&d),
            "upstream script {a} must be ordered before downstream script {d}; order was {order:?}"
        );
    }
}
