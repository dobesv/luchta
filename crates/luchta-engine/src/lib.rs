pub mod admission;
pub mod executor;
pub mod input_expansion;
pub mod sched_trace;
pub mod task_graph;
pub mod walker;
pub mod worker;
mod worker_inputs;

use luchta_types::TaskId;
use luchta_workspace::WorkspaceError;
use thiserror::Error;

pub use executor::{
    CollectedReport, ExecutionLogSink, ExecutionRequest, ExecutorError, TaskExecutor,
    TaskRunOutcome, WeightedExecutor,
};
pub use input_expansion::{
    expand_input_patterns, expand_task_inputs, InputExpansionError, TaskInputs,
};
pub use luchta_worker::{
    CapturedLogLine, LogStream, ResolveDecision, ResolveMode, ResolveResult, ResolveTask,
    TaskModification, TaskProgress, WorkerMessage, WorkerRequest, WorkerResponse,
};
pub use task_graph::{
    is_root_task, root_package_name, root_task_id, DeadDependencyReason, DependencyValidationError,
    PackageResolveInfo, PruneOutcome, PrunedTask, ResolveError, TaskGraph, TaskNode, TaskResolver,
    TaskValidationDiagnostic, TaskValidationReason, ROOT_PACKAGE_NAME,
};
pub use walker::{CompletionSignal, ReadyTaskMessage, Walker};
pub use worker::manager::{
    WorkerError, WorkerManager, DEFAULT_RESOLVE_TIMEOUT, RESOLVE_TIMEOUT_ENV,
};

#[derive(Debug, Error)]
pub enum EngineError {
    #[error("executor error: {0}")]
    Executor(#[from] ExecutorError),
    #[error("workspace error: {0}")]
    Workspace(#[from] WorkspaceError),
    #[error("task graph cycle detected at {task}")]
    TaskGraphCycle { task: TaskId },
    #[error("task resolution error: {0}")]
    Resolve(#[from] task_graph::ResolveError),
}
