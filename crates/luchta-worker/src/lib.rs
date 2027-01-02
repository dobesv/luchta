#[cfg(unix)]
mod delegate_groups;
mod middleware;
pub mod parallel;
pub mod paths;
mod progress;
pub mod proxy;
mod runtime;
pub mod sarif;
pub mod tokenize;
mod version;
mod wrapper_main;

use std::{collections::HashMap, path::Path};

use luchta_types::{DependsOn, TaskDefinition};
use serde::{Deserialize, Serialize};

#[cfg(unix)]
pub use delegate_groups::{TERMINATE_GRACE, WRAPPER_DEPTH_ENV};
pub use middleware::{run_concurrent_middleware, MiddlewareError};
pub use parallel::process_items_in_parallel;
pub use progress::{ItemProgress, ItemProgressGuard, ParallelProgress, TaskProgress};
pub use proxy::{
    split_current_process_argv, split_delegate_argv, write_worker_response, DelegateArgvSplit,
    DelegateHandle, ProxyError, RawDelegate, SharedWriter, StdinFailure,
};
pub use runtime::{
    run_worker, run_worker_main, shell_single_quote, InProcessOutcome, JobContext, JobSpec,
    SubtaskGrants, Worker, WorkerError,
};
pub use version::version_requested;
pub use wrapper_main::run_wrapper_main;

/// Built-in passthrough environment variables that are always inherited from
/// the ambient environment into task execution, even under strict env isolation.
///
/// These variables are essential for basic system functionality (paths, home dirs,
/// proxies, locale) and are NOT cache-affecting (they are not EnvSpec entries).
///
/// Whitelist rationale:
/// - PATH/PATHEXT/LD_LIBRARY_PATH/DYLD_FALLBACK_LIBRARY_PATH: Executable discovery
/// - HOME/USER/LOGNAME/SHELL/USERPROFILE/APPDATA/PROGRAMDATA: User home/data dirs
/// - XDG_CONFIG_HOME/XDG_DATA_HOME/XDG_CACHE_HOME: XDG base directories (Linux)
/// - SystemRoot/SYSTEMDRIVE/WINDIR/ProgramFiles/ProgramFiles(x86): Windows system dirs
/// - TMPDIR/TMP/TEMP: Temporary file locations
/// - TERM/COLORTERM/FORCE_COLOR/NO_COLOR: Terminal color control
/// - LANG/LC_ALL/TZ: Locale/timezone
/// - SSL_CERT_FILE/SSL_CERT_DIR: TLS certificate trust stores
/// - CI: CI environment detection
/// - HTTP_PROXY/HTTPS_PROXY/NO_PROXY/http_proxy/https_proxy/no_proxy: Network proxies
pub const BUILTIN_PASSTHROUGH_ENV: &[&str] = &[
    "PATH",
    "PATHEXT",
    "LD_LIBRARY_PATH",
    "DYLD_FALLBACK_LIBRARY_PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "USERPROFILE",
    "APPDATA",
    "PROGRAMDATA",
    "SystemRoot",
    "SYSTEMDRIVE",
    "WINDIR",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "TMPDIR",
    "TMP",
    "TEMP",
    "TERM",
    "COLORTERM",
    "FORCE_COLOR",
    "NO_COLOR",
    "LANG",
    "LC_ALL",
    "TZ",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "CI",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
];

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkerRequest {
    pub id: String,
    pub command: String,
    pub cwd: Option<String>,
    /// The task's resolved input/output glob patterns, forwarded for reference.
    /// Note: Inputs are reported during the resolve phase via `TaskModification.inputs`;
    /// the `Done` message only carries `outputs`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
    /// Yarn workspace hint for yarn worker.
    /// `None` => run `command` as raw shell command (generic behavior).
    /// `Some("")` => run `yarn <command>` at workspace root.
    /// `Some(name)` => run `yarn workspace <name> <command>`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Whether the engine can consume transient progress snapshots.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub progress: bool,
    /// The subtask offer: `Some(n)` means the engine offers dynamic subtask
    /// capacity for this job and speaks subtask protocol versions `1..=n`, so
    /// the worker may answer with `spawnSubtasks` and receives `runSubtask`
    /// grants. From version 2 it may also hold the run with `runHeld` and
    /// `runReady`, and receives `resumeRun`. `None` (omitted on the wire)
    /// means subtasks aren't offered, and legacy requests stay byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subtasks: Option<u32>,
}

impl WorkerRequest {
    pub fn new(id: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            command: command.into(),
            cwd: None,
            inputs: None,
            outputs: None,
            workspace: None,
            env: HashMap::new(),
            progress: false,
            subtasks: None,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<String>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_inputs(mut self, inputs: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.inputs = Some(inputs.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_outputs(mut self, outputs: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.outputs = Some(outputs.into_iter().map(Into::into).collect());
        self
    }

    pub fn with_workspace(mut self, workspace: impl Into<String>) -> Self {
        self.workspace = Some(workspace.into());
        self
    }

    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_progress(mut self, progress: bool) -> Self {
        self.progress = progress;
        self
    }

    /// Offer the worker dynamic subtasks for this run at
    /// [`SUBTASK_PROTOCOL_VERSION`] (`"subtasks": 2`), or withdraw the offer.
    /// Only offer when the caller will answer `spawnSubtasks` with grants and
    /// `runReady` with `resumeRun`.
    pub fn with_subtasks(mut self, offer: bool) -> Self {
        self.subtasks = offer.then_some(SUBTASK_PROTOCOL_VERSION);
        self
    }

    /// The subtask protocol version this crate speaks, if the request offers
    /// one it supports: the lower of the offered version and
    /// [`SUBTASK_PROTOCOL_VERSION`]. `None` when subtasks aren't offered (an
    /// offer of `0` is not a valid version and counts as no offer).
    pub fn subtask_version(&self) -> Option<u32> {
        self.subtasks
            .filter(|offered| *offered >= 1)
            .map(|offered| offered.min(SUBTASK_PROTOCOL_VERSION))
    }
}

/// Highest subtask protocol version this crate implements. The engine sends
/// it as the `run` request's `subtasks` offer; a worker echoes the version it
/// speaks (`1..=offer`) in `spawnSubtasks.version`.
///
/// Version 1 is frozen. Version 2 adds held runs: `runHeld` and `runReady`
/// from the worker and `resumeRun` from the engine, which let a worker give a
/// run's weight back while the run waits to start. Everything version 1
/// defines works the same under a version 2 offer.
pub const SUBTASK_PROTOCOL_VERSION: u32 = 2;

/// First subtask protocol version with `runHeld`, `runReady` and `resumeRun`.
pub const HELD_RUNS_VERSION: u32 = 2;

/// Largest grant token the engine issues: JavaScript's
/// `Number.MAX_SAFE_INTEGER` (2^53 - 1), so a JavaScript worker that parses
/// `runSubtask` with `JSON.parse` echoes the token exactly.
pub const MAX_SUBTASK_GRANT: u64 = (1 << 53) - 1;

/// One subtask a worker asks the engine to schedule under its parent job.
///
/// `key` is unique within one parent attempt; `weight` is the capacity the
/// subtask wants from the engine's shared budget.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SubtaskSpec {
    pub key: String,
    pub weight: u32,
}

impl SubtaskSpec {
    pub fn new(key: impl Into<String>, weight: u32) -> Self {
        Self {
            key: key.into(),
            weight,
        }
    }
}

/// Engine grant telling a worker to start subtask `key` of parent job `id`.
///
/// A continuation of the parent job, not a new request: it has no response of
/// its own. `weight` is the granted weight, which may be lower than requested
/// when the engine clamps it to its budget. `grant` is the engine's token for
/// this grant (`1..=`[`MAX_SUBTASK_GRANT`]); the worker echoes it in
/// `subtaskDone` once the subtask's work has settled.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RunSubtask {
    pub id: String,
    pub key: String,
    pub weight: u32,
    pub grant: u64,
}

impl RunSubtask {
    pub fn new(id: impl Into<String>, key: impl Into<String>, weight: u32, grant: u64) -> Self {
        Self {
            id: id.into(),
            key: key.into(),
            weight,
            grant,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkerResponse {
    #[serde(rename_all = "camelCase")]
    Log {
        id: String,
        stream: LogStream,
        line: String,
    },
    #[serde(rename_all = "camelCase")]
    Report {
        id: String,
        filename: String,
        mime_type: String,
        content: String,
    },
    #[serde(rename_all = "camelCase")]
    Progress {
        id: String,
        #[serde(flatten)]
        progress: TaskProgress,
    },
    #[serde(rename_all = "camelCase")]
    Done {
        id: String,
        exit_code: i32,
        /// Optional list of output patterns discovered during the run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outputs: Option<Vec<String>>,
    },
    /// Worker's decision for a `ResolveTask` request, correlated by `id`.
    #[serde(rename_all = "camelCase")]
    Resolved { id: String, result: ResolveResult },
    /// Non-terminal: ask the engine to schedule subtasks of parent job `id`.
    /// Only valid when the request offered subtasks, and only with a
    /// `version` in `1..=offer`. `version` is optional in this type so that
    /// forwarders pass a frame without it through unchanged and the engine
    /// can reject it as a protocol error; a missing or explicit `null`
    /// version both decode as `None`.
    #[serde(rename_all = "camelCase")]
    SpawnSubtasks {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<u32>,
        subtasks: Vec<SubtaskSpec>,
    },
    /// Non-terminal: the subtask granted as `grant` (key `key` of parent job
    /// `id`) has settled and its capacity can be returned.
    #[serde(rename_all = "camelCase")]
    SubtaskDone { id: String, key: String, grant: u64 },
    /// Non-terminal, version 2: run `id` can't start yet, so the engine may
    /// lend its weight to other work. Only valid while the run holds its own
    /// weight, before it announces subtasks.
    #[serde(rename_all = "camelCase")]
    RunHeld { id: String },
    /// Non-terminal, version 2: held run `id` can start. The engine acquires
    /// its weight again and answers with [`WorkerMessage::ResumeRun`]; the run
    /// must not start before that.
    #[serde(rename_all = "camelCase")]
    RunReady { id: String },
}

/// Returns true when `name` is safe to use as worker report basename.
pub fn is_valid_report_filename(name: &str) -> bool {
    if name.is_empty() || matches!(name, "." | "..") || name.contains("..") {
        return false;
    }

    if name.contains(['/', '\\']) {
        return false;
    }

    if Path::new(name).is_absolute() {
        return false;
    }

    if name.starts_with("\\") {
        return false;
    }

    !matches!(
        name,
        "stdout.log" | "stderr.log" | "meta.bincode" | "meta.postcard"
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerDonePayload {
    /// Process exit code reported by the worker.
    pub exit_code: i32,
    /// Output patterns discovered during the run, if any.
    pub detected_outputs: Option<Vec<String>>,
    /// Captured log lines produced during the run.
    pub logs: Vec<CapturedLogLine>,
}

impl WorkerResponse {
    pub fn log(id: impl Into<String>, stream: LogStream, line: impl Into<String>) -> Self {
        Self::Log {
            id: id.into(),
            stream,
            line: line.into(),
        }
    }

    pub fn report(
        id: impl Into<String>,
        filename: impl Into<String>,
        mime_type: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self::Report {
            id: id.into(),
            filename: filename.into(),
            mime_type: mime_type.into(),
            content: content.into(),
        }
    }

    pub fn progress(id: impl Into<String>, progress: TaskProgress) -> Self {
        Self::Progress {
            id: id.into(),
            progress,
        }
    }

    pub fn done(id: impl Into<String>, exit_code: i32) -> Self {
        Self::Done {
            id: id.into(),
            exit_code,
            outputs: None,
        }
    }

    pub fn done_with_outputs(
        id: impl Into<String>,
        exit_code: i32,
        outputs: Option<Vec<String>>,
    ) -> Self {
        Self::Done {
            id: id.into(),
            exit_code,
            outputs,
        }
    }

    pub fn resolved(id: impl Into<String>, result: ResolveResult) -> Self {
        Self::Resolved {
            id: id.into(),
            result,
        }
    }

    /// A `spawnSubtasks` frame at [`SUBTASK_PROTOCOL_VERSION`]. Use
    /// [`spawn_subtasks_at`](Self::spawn_subtasks_at) to stamp the version
    /// negotiated from the request's offer instead.
    // qual:api
    pub fn spawn_subtasks(
        id: impl Into<String>,
        subtasks: impl IntoIterator<Item = SubtaskSpec>,
    ) -> Self {
        Self::spawn_subtasks_at(id, SUBTASK_PROTOCOL_VERSION, subtasks)
    }

    /// A `spawnSubtasks` frame at `version`, normally
    /// [`WorkerRequest::subtask_version`] of the job's request.
    pub fn spawn_subtasks_at(
        id: impl Into<String>,
        version: u32,
        subtasks: impl IntoIterator<Item = SubtaskSpec>,
    ) -> Self {
        Self::SpawnSubtasks {
            id: id.into(),
            version: Some(version),
            subtasks: subtasks.into_iter().collect(),
        }
    }

    /// The `subtaskDone` frame settling `grant`.
    pub fn subtask_done(grant: &RunSubtask) -> Self {
        Self::SubtaskDone {
            id: grant.id.clone(),
            key: grant.key.clone(),
            grant: grant.grant,
        }
    }

    /// The `runHeld` frame giving back run `id`'s weight.
    pub fn run_held(id: impl Into<String>) -> Self {
        Self::RunHeld { id: id.into() }
    }

    /// The `runReady` frame asking for held run `id`'s weight back.
    pub fn run_ready(id: impl Into<String>) -> Self {
        Self::RunReady { id: id.into() }
    }

    pub fn id(&self) -> &str {
        match self {
            Self::Log { id, .. }
            | Self::Report { id, .. }
            | Self::Progress { id, .. }
            | Self::Done { id, .. }
            | Self::Resolved { id, .. }
            | Self::SpawnSubtasks { id, .. }
            | Self::SubtaskDone { id, .. }
            | Self::RunHeld { id }
            | Self::RunReady { id } => id,
        }
    }

    /// A short, stable name for the response variant, for diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Log { .. } => "log",
            Self::Report { .. } => "report",
            Self::Progress { .. } => "progress",
            Self::Done { .. } => "done",
            Self::Resolved { .. } => "resolved",
            Self::SpawnSubtasks { .. } => "spawnSubtasks",
            Self::SubtaskDone { .. } => "subtaskDone",
            Self::RunHeld { .. } => "runHeld",
            Self::RunReady { .. } => "runReady",
        }
    }

    /// The exit code if this is a `Done` response, else `None`. Used to select
    /// the terminal response of an execution job.
    pub fn into_exit_code(self) -> Option<i32> {
        match self {
            Self::Done { exit_code, .. } => Some(exit_code),
            _ => None,
        }
    }

    pub fn into_done(self) -> Option<WorkerDonePayload> {
        match self {
            Self::Done {
                exit_code, outputs, ..
            } => Some(WorkerDonePayload {
                exit_code,
                detected_outputs: outputs,
                logs: Vec::new(),
            }),
            _ => None,
        }
    }

    /// The resolve decision if this is a `Resolved` response, else `None`. Used
    /// to select the terminal response of a resolution round-trip.
    pub fn into_resolve_result(self) -> Option<ResolveResult> {
        match self {
            Self::Resolved { result, .. } => Some(result),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LogStream {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedLogLine {
    pub stream: LogStream,
    pub line: String,
}

/// A message sent from the engine to a resident worker on its stdin channel.
///
/// Tagged on the wire by `type`: `run` carries an execution [`WorkerRequest`];
/// `resolveTask` carries a [`ResolveTask`] decision request. Both are correlated
/// with their responses by the contained `id`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WorkerMessage {
    /// Execute a task: run `command` (existing behavior).
    Run(WorkerRequest),
    /// Ask the worker to resolve a task before it enters the graph.
    ResolveTask(ResolveTask),
    /// Grant for a subtask of an in-flight `run` job. A continuation of that
    /// job: no response is correlated with it, and forwarders must not track
    /// it as a new request.
    RunSubtask(RunSubtask),
    /// Version 2: the engine holds run `id`'s weight again after `runReady`,
    /// so the run may start. A continuation, like [`RunSubtask`](Self::RunSubtask).
    #[serde(rename_all = "camelCase")]
    ResumeRun { id: String },
}

impl WorkerMessage {
    /// Returns the correlation id carried by the message.
    pub fn id(&self) -> &str {
        match self {
            Self::Run(request) => &request.id,
            Self::ResolveTask(resolve) => &resolve.id,
            Self::RunSubtask(grant) => &grant.id,
            Self::ResumeRun { id } => id,
        }
    }

    /// The message's wire `type`, for diagnostics.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Run(_) => "run",
            Self::ResolveTask(_) => "resolveTask",
            Self::RunSubtask(_) => "runSubtask",
            Self::ResumeRun { .. } => "resumeRun",
        }
    }

    /// Whether the message continues an in-flight `run` instead of starting a
    /// job. Forwarders send continuations to whatever holds that run and never
    /// queue them or wait for a response.
    pub fn is_continuation(&self) -> bool {
        matches!(self, Self::RunSubtask(_) | Self::ResumeRun { .. })
    }

    /// Lower a `run` request's subtask offer to the version this crate
    /// speaks ([`WorkerRequest::subtask_version`]); an offer of `0` is
    /// dropped. Forwarders that decode and re-encode frames with these types
    /// call it before forwarding, so the worker behind them is never offered
    /// a version whose frames the forwarder can't relay.
    #[must_use]
    pub fn clamp_subtask_offer(self) -> Self {
        match self {
            Self::Run(mut request) => {
                request.subtasks = request.subtask_version();
                Self::Run(request)
            }
            other => other,
        }
    }
}

impl From<WorkerRequest> for WorkerMessage {
    fn from(request: WorkerRequest) -> Self {
        Self::Run(request)
    }
}

impl From<ResolveTask> for WorkerMessage {
    fn from(resolve: ResolveTask) -> Self {
        Self::ResolveTask(resolve)
    }
}

/// Graph-build mode, controlling how a worker `Reject` is treated downstream.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum ResolveMode {
    /// Normal execution: a `Reject` is downgraded to a warning + prune.
    #[default]
    Run,
    /// `luchta check`: a `Reject` is a hard error.
    Check,
}

/// Request asking a worker whether and how a task should enter the graph.
///
/// The engine supplies the target package's declared `scripts` so the worker
/// does not re-read `package.json` from disk.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ResolveTask {
    /// Correlation id (the scoped task id).
    pub id: String,
    /// Task name (used as the script name when `command` is blank).
    pub name: String,
    /// Explicit command override; when non-blank it is the script name to look up.
    #[serde(default)]
    pub command: String,
    /// Target package name (for diagnostics).
    pub package: String,
    /// Target package root directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Script names declared by the target package (from `PackageNode`).
    #[serde(default)]
    pub scripts: Vec<String>,
    /// Declared task inputs from config. Resolve-time worker modifications may
    /// replace these with worker-computed canonical inputs.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Graph-build mode.
    #[serde(default)]
    pub mode: ResolveMode,
}

impl ResolveTask {
    /// The script name this task resolves to: the first token of a non-blank
    /// `command` (extra tokens are arguments appended to the script),
    /// otherwise the task `name`. The first token is taken by a plain
    /// whitespace split, without dequoting, so a quoted script name is not
    /// supported at resolve time; execution instead uses the quote-aware
    /// `tokenize_command`, and the two agree for every unquoted script name.
    pub fn resolved_script_name(&self) -> &str {
        let resolved = luchta_types::resolve_script_name(Some(&self.command), &self.name);
        resolved.split_whitespace().next().unwrap_or(&self.name)
    }
}

/// A worker's decision about a task being resolved.
///
/// `Modify` is included for forward-compatibility (the engine replaces parts of
/// the task spec) but is not produced by `luchta-yarn-worker` in this change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "camelCase")]
pub enum ResolveDecision {
    /// Keep the task unchanged.
    Accept,
    /// Update part of the task spec, keeping the rest. Each field is optional;
    /// `None`/absent leaves that part of the task untouched.
    Modify(TaskModification),
    /// Drop the task from the graph (with an optional human-readable reason).
    #[serde(rename_all = "camelCase")]
    Prune {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Reject the task: warn+prune in run mode, error in check mode.
    #[serde(rename_all = "camelCase")]
    Reject { message: String },
}

/// The subset of a task's spec a worker may replace via `Modify`. Any field
/// left `None` is unchanged; provided fields overwrite the task's value.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskModification {
    /// Replacement command (the script/argument the worker runs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Replacement dependency list (config-string form, e.g. `^build`, `#lint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<Vec<DependsOn>>,
    /// Replacement scheduler weight.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weight: Option<u32>,
    /// Replacement package-dependency filter (raw pattern strings, same
    /// grammar as `TaskDefinition::dependencies`). `None` leaves the task's
    /// static filter unchanged; `Some(list)` fully replaces it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dependencies: Option<Vec<String>>,
    /// Replacement file input glob patterns, computed by the worker at resolve
    /// time. `Some(list)` fully REPLACES the task's declared inputs (the worker
    /// may narrow or expand the set; it must re-include any declared pattern it
    /// still wants tracked). `None` leaves the declared inputs unchanged.
    ///
    /// Entries beyond the declared ones may be paths or globs relative to the
    /// package that start with `../` or pass through `node_modules` or
    /// `.yarn`. The engine rewrites them to the `pkg#path` or `#path` of the
    /// workspace file they lead to, and drops those that lead to none, along
    /// with exclusions that start with `../`. These entries are patterns, so
    /// escape glob characters in a literal file name.
    ///
    /// The engine snapshots these before the run, so they — not the run-phase
    /// output — are what the build cache hashes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    /// Tool version identifier computed by the worker at resolve time.
    ///
    /// A worker may report `tool_version: Some(String)` in its resolve-time
    /// [`TaskModification`] to declare upstream tool version(s) embedded in the
    /// worker binary (e.g. `ast-grep-core=0.43.0`, `oxc_transformer=<sha>`, or
    /// `styled_components=18.0.0,swc_core=80.0.0`).
    ///
    /// # Why report tool versions?
    /// Embedded tool versions are invisible to the target project's `package.json`
    /// and `Cargo.lock`. Without this marker, updating a worker binary does not
    /// invalidate cached task outputs until an unrelated input changes. Reporting
    /// the version folds it into `task_spec_hash`, invalidating both local and
    /// shared caches whenever the tool version changes.
    ///
    /// # Sourcing tool versions
    /// - **Rust workers:** Add `luchta-lockfile-version` to `[build-dependencies]`,
    ///   add a `build.rs` calling `luchta_lockfile_version::emit_and_read` to
    ///   extract the version or git rev from `Cargo.lock` and set
    ///   `cargo::rustc-env=LUCHTA_TOOL_VERSION=...`, then use
    ///   `env!("LUCHTA_TOOL_VERSION").to_owned()` at resolve time. For multiple
    ///   tools, format as sorted, comma-separated `name=version` or `name=<sha>` pairs.
    /// - **Go workers:** Inject the tool/submodule commit at build time via `-ldflags -X`
    ///   (e.g., `-X 'github.com/microsoft/TypeScript/tsc/internal/luchta.LuchtaToolVersion=<sha>'`).
    ///
    /// # When not to use
    /// Workers whose outputs depend only on declared task inputs or `package.json`
    /// dependencies (such as `luchta-yarn-worker`) do not need this; package-dependency
    /// filtering handles invalidation.
    ///
    /// # Observability
    /// Shared cache entries record the reported version in `SnapshotEntry.tool_version`
    /// for inspection and debugging.
    ///
    /// See issue #364.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_version: Option<String>,
}

impl TaskModification {
    /// Applies this modification to a task definition in place.
    pub fn apply_to(&self, definition: &mut TaskDefinition) {
        if let Some(command) = &self.command {
            definition.command = Some(command.clone());
        }
        if let Some(depends_on) = &self.depends_on {
            definition.depends_on = depends_on.clone();
        }
        if let Some(weight) = self.weight {
            definition.weight = weight;
        }
        if let Some(dependencies) = &self.dependencies {
            definition.dependencies = dependencies.clone();
        }
        if let Some(inputs) = &self.inputs {
            definition.inputs = inputs.clone();
        }
        if let Some(tool_version) = &self.tool_version {
            definition.tool_version = Some(tool_version.clone());
        }
    }
}

/// Response wrapper for a [`ResolveDecision`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct ResolveResult {
    pub decision: ResolveDecision,
}

impl ResolveResult {
    pub fn accept() -> Self {
        Self {
            decision: ResolveDecision::Accept,
        }
    }

    /// Builds a `Modify` result from a full modification spec.
    pub fn modify(modification: TaskModification) -> Self {
        Self {
            decision: ResolveDecision::Modify(modification),
        }
    }

    /// Convenience: a `Modify` that only replaces the command.
    pub fn modify_command(command: impl Into<String>) -> Self {
        Self::modify(TaskModification {
            command: Some(command.into()),
            ..TaskModification::default()
        })
    }

    pub fn prune(reason: Option<String>) -> Self {
        Self {
            decision: ResolveDecision::Prune { reason },
        }
    }

    pub fn reject(message: impl Into<String>) -> Self {
        Self {
            decision: ResolveDecision::Reject {
                message: message.into(),
            },
        }
    }
}

impl From<ResolveDecision> for ResolveResult {
    fn from(decision: ResolveDecision) -> Self {
        Self { decision }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::{json, Value};

    use luchta_types::{DependsOn, TaskName};

    use crate::is_valid_report_filename;

    use super::{
        LogStream, ResolveMode, ResolveResult, ResolveTask, TaskModification, TaskProgress,
        WorkerMessage, WorkerRequest, WorkerResponse,
    };

    #[test]
    fn worker_request_roundtrip_preserves_fields() {
        let mut env = HashMap::new();
        env.insert("NODE_ENV".to_owned(), "test".to_owned());

        let request = WorkerRequest::new("pkg#task", "yarn test")
            .with_cwd("packages/pkg")
            .with_inputs(["src/**/*.ts"])
            .with_outputs(["dist/**"])
            .with_env(env.clone());

        let json = serde_json::to_string(&request).expect("request serializes");
        assert!(!json.contains('\n'));

        let decoded: WorkerRequest = serde_json::from_str(&json).expect("request deserializes");
        assert_eq!(decoded, request);
        assert_eq!(decoded.env, env);
        assert_eq!(decoded.inputs, Some(vec!["src/**/*.ts".to_owned()]));
        assert_eq!(decoded.outputs, Some(vec!["dist/**".to_owned()]));
    }

    #[test]
    fn worker_request_roundtrip_preserves_workspace_some_and_none() {
        let with_workspace = WorkerRequest::new("pkg#task", "build --flag")
            .with_cwd("packages/pkg")
            .with_workspace("pkg");
        let with_workspace_json =
            serde_json::to_string(&with_workspace).expect("request serializes");
        let with_workspace_decoded: WorkerRequest =
            serde_json::from_str(&with_workspace_json).expect("request deserializes");
        assert_eq!(with_workspace_decoded, with_workspace);

        let without_workspace = WorkerRequest::new("pkg#task", "build --flag");
        let without_workspace_json =
            serde_json::to_string(&without_workspace).expect("request serializes");
        let without_workspace_decoded: WorkerRequest =
            serde_json::from_str(&without_workspace_json).expect("request deserializes");
        assert_eq!(without_workspace_decoded, without_workspace);
        assert_eq!(without_workspace_decoded.workspace, None);
    }

    #[test]
    fn worker_request_workspace_serializes_empty_and_named_values() {
        let root_value =
            serde_json::to_value(WorkerRequest::new("root#build", "install").with_workspace(""))
                .expect("request serializes");
        assert_eq!(root_value["workspace"], Value::String(String::new()));
        let root_decoded: WorkerRequest = serde_json::from_value(root_value).expect("deserialize");
        assert_eq!(root_decoded.workspace.as_deref(), Some(""));

        let package_value = serde_json::to_value(
            WorkerRequest::new("pkg#build", "build --flag").with_workspace("pkg"),
        )
        .expect("request serializes");
        assert_eq!(package_value["workspace"], Value::String("pkg".to_owned()));
        let package_decoded: WorkerRequest =
            serde_json::from_value(package_value).expect("deserialize");
        assert_eq!(package_decoded.workspace.as_deref(), Some("pkg"));
    }

    #[test]
    fn worker_request_none_workspace_omits_key() {
        let value = serde_json::to_value(WorkerRequest::new("pkg#task", "yarn test"))
            .expect("request serializes");
        let object = value.as_object().expect("request is object");
        assert!(!object.contains_key("workspace"));
    }

    #[test]
    fn worker_request_none_inputs_and_outputs_omit_keys() {
        let value = serde_json::to_value(WorkerRequest::new("pkg#task", "yarn test"))
            .expect("request serializes");
        let object = value.as_object().expect("request is object");
        assert!(!object.contains_key("inputs"));
        assert!(!object.contains_key("outputs"));
    }

    #[test]
    fn worker_request_json_uses_camel_case_fields() {
        let request = WorkerRequest::new("pkg#task", "yarn test").with_cwd("packages/pkg");
        let value = serde_json::to_value(request).expect("request serializes");
        assert_eq!(
            value,
            json!({
                "id": "pkg#task",
                "command": "yarn test",
                "cwd": "packages/pkg",
                "env": {}
            })
        );
    }

    #[test]
    fn worker_request_progress_capability_defaults_false_and_serializes_only_when_enabled() {
        let default_request: WorkerRequest = serde_json::from_value(json!({
            "id": "pkg#task",
            "command": "build",
            "cwd": null
        }))
        .expect("request deserializes");
        assert!(!default_request.progress);
        assert!(!serde_json::to_value(&default_request)
            .expect("request serializes")
            .as_object()
            .expect("request object")
            .contains_key("progress"));

        let enabled = WorkerRequest::new("pkg#task", "build").with_progress(true);
        assert_eq!(
            serde_json::to_value(enabled).expect("request serializes")["progress"],
            Value::Bool(true)
        );
    }

    #[test]
    fn worker_response_variants_roundtrip_and_match_json_shape() {
        let cases = [
            (
                WorkerResponse::log("pkg#task", LogStream::Stdout, "hello"),
                json!({
                    "type": "log",
                    "id": "pkg#task",
                    "stream": "stdout",
                    "line": "hello"
                }),
            ),
            (
                WorkerResponse::done("pkg#task", 0),
                json!({
                    "type": "done",
                    "id": "pkg#task",
                    "exitCode": 0
                }),
            ),
            (
                WorkerResponse::done_with_outputs("pkg#task", 0, Some(vec!["dist/**".to_owned()])),
                json!({
                    "type": "done",
                    "id": "pkg#task",
                    "exitCode": 0,
                    "outputs": ["dist/**"]
                }),
            ),
        ];

        for (response, expected) in cases {
            let json = serde_json::to_string(&response).expect("response serializes");
            let decoded: WorkerResponse =
                serde_json::from_str(&json).expect("response deserializes");

            assert_eq!(decoded, response);
            assert_eq!(response.id(), "pkg#task");
            assert_eq!(
                serde_json::to_value(response).expect("response serializes"),
                expected
            );
        }
    }

    #[test]
    fn worker_response_done_deserializes_without_optional_io_fields() {
        let decoded: WorkerResponse = serde_json::from_value(json!({
            "type": "done",
            "id": "pkg#task",
            "exitCode": 9
        }))
        .expect("response deserializes");

        assert_eq!(decoded, WorkerResponse::done("pkg#task", 9));
    }

    #[test]
    fn worker_progress_response_round_trips_and_defaults_omitted_counters() {
        let response = WorkerResponse::progress(
            "pkg#task",
            TaskProgress {
                completed: 5,
                skipped: 1,
                running: 2,
                pending: 8,
            },
        );
        assert_eq!(
            serde_json::to_value(&response).expect("response serializes"),
            json!({
                "type": "progress",
                "id": "pkg#task",
                "completed": 5,
                "skipped": 1,
                "running": 2,
                "pending": 8
            })
        );

        let decoded: WorkerResponse = serde_json::from_value(json!({
            "type": "progress",
            "id": "pkg#task",
            "completed": 3
        }))
        .expect("progress deserializes");
        assert_eq!(
            decoded,
            WorkerResponse::progress(
                "pkg#task",
                TaskProgress {
                    completed: 3,
                    ..TaskProgress::default()
                }
            )
        );

        let cleared: WorkerResponse = serde_json::from_value(json!({
            "type": "progress",
            "id": "pkg#task"
        }))
        .expect("zero progress deserializes");
        assert_eq!(
            cleared,
            WorkerResponse::progress("pkg#task", TaskProgress::default())
        );
    }

    #[test]
    fn worker_response_report_round_trips_and_uses_camel_case_mime_type() {
        let response =
            WorkerResponse::report("pkg#build", "sarif.json", "application/sarif+json", "{}");
        let value = serde_json::to_value(&response).expect("response serializes");
        assert_eq!(value["type"], Value::String("report".to_owned()));
        assert_eq!(
            value["mimeType"],
            Value::String("application/sarif+json".to_owned())
        );

        let decoded: WorkerResponse = serde_json::from_value(value).expect("response deserializes");
        assert_eq!(decoded, response);
    }

    #[test]
    fn report_filename_validator_rejects_invalid_names() {
        for name in [
            "",
            ".",
            "..",
            "../x",
            "a/b",
            "a\\b",
            "/abs",
            "stdout.log",
            "stderr.log",
            "meta.bincode",
            "meta.postcard",
        ] {
            assert!(!is_valid_report_filename(name), "expected invalid: {name}");
        }
    }

    #[test]
    fn report_filename_validator_accepts_safe_basenames() {
        for name in ["sarif.json", "report.ctrf.json"] {
            assert!(is_valid_report_filename(name), "expected valid: {name}");
        }
    }
    #[test]
    fn malformed_worker_protocol_line_returns_error() {
        let err = serde_json::from_str::<WorkerResponse>("not json");
        assert!(err.is_err());
    }

    #[test]
    fn worker_request_deserialization_defaults_env_and_workspace() {
        let decoded: WorkerRequest = serde_json::from_value(json!({
            "id": "pkg#task",
            "command": "yarn test",
            "cwd": null
        }))
        .expect("request deserializes");

        assert_eq!(decoded.env, HashMap::new());
        assert_eq!(decoded.workspace, None);
        assert_eq!(decoded.inputs, None);
        assert_eq!(decoded.outputs, None);
    }

    #[test]
    fn worker_response_log_stream_serializes_lowercase() {
        let value = serde_json::to_value(LogStream::Stderr).expect("stream serializes");
        assert_eq!(value, Value::String("stderr".to_owned()));
    }

    #[test]
    fn worker_message_run_round_trips_with_type_tag() {
        let message =
            WorkerMessage::Run(WorkerRequest::new("pkg#build", "build").with_workspace("pkg"));
        let value = serde_json::to_value(&message).expect("message serializes");
        assert_eq!(value["type"], Value::String("run".to_owned()));
        assert_eq!(value["id"], Value::String("pkg#build".to_owned()));
        assert_eq!(value["command"], Value::String("build".to_owned()));

        let decoded: WorkerMessage = serde_json::from_value(value).expect("message deserializes");
        assert_eq!(decoded, message);
        assert_eq!(decoded.id(), "pkg#build");
    }

    #[test]
    fn worker_message_resolve_task_round_trips_and_uses_camel_case() {
        let resolve = ResolveTask {
            id: "pkg#build".to_owned(),
            name: "build".to_owned(),
            command: String::new(),
            package: "@repo/app".to_owned(),
            cwd: Some("packages/app".to_owned()),
            scripts: vec!["build".to_owned(), "test".to_owned()],
            inputs: vec!["src/**/*.ts".to_owned()],
            mode: ResolveMode::Check,
        };
        let message = WorkerMessage::from(resolve.clone());
        let value = serde_json::to_value(&message).expect("message serializes");
        assert_eq!(value["type"], Value::String("resolveTask".to_owned()));
        assert_eq!(value["mode"], Value::String("check".to_owned()));

        let decoded: WorkerMessage = serde_json::from_value(value).expect("message deserializes");
        assert_eq!(decoded, WorkerMessage::ResolveTask(resolve));
    }

    #[test]
    fn resolve_mode_defaults_to_run_when_absent() {
        let decoded: ResolveTask = serde_json::from_value(json!({
            "type": "resolveTask",
            "id": "pkg#build",
            "name": "build",
            "package": "@repo/app"
        }))
        .expect("resolve task deserializes");
        assert_eq!(decoded.mode, ResolveMode::Run);
        assert!(decoded.scripts.is_empty());
        assert_eq!(decoded.command, "");
    }

    #[test]
    fn resolved_script_name_prefers_non_blank_command() {
        let with_command = ResolveTask {
            id: "id".to_owned(),
            name: "build".to_owned(),
            command: "  compile  ".to_owned(),
            package: "p".to_owned(),
            cwd: None,
            scripts: Vec::new(),
            inputs: Vec::new(),
            mode: ResolveMode::Run,
        };
        assert_eq!(with_command.resolved_script_name(), "compile");

        let blank_command = ResolveTask {
            command: "   ".to_owned(),
            ..with_command.clone()
        };
        assert_eq!(blank_command.resolved_script_name(), "build");
    }

    #[test]
    fn resolved_script_name_takes_first_token_of_command_with_extra_args() {
        let with_args = ResolveTask {
            id: "id".to_owned(),
            name: "build".to_owned(),
            command: "args --flag 'two words'".to_owned(),
            package: "p".to_owned(),
            cwd: None,
            scripts: Vec::new(),
            inputs: Vec::new(),
            mode: ResolveMode::Run,
        };
        assert_eq!(with_args.resolved_script_name(), "args");

        let padded = ResolveTask {
            command: "  serve ".to_owned(),
            ..with_args.clone()
        };
        assert_eq!(padded.resolved_script_name(), "serve");

        let blank = ResolveTask {
            command: String::new(),
            ..with_args
        };
        assert_eq!(blank.resolved_script_name(), "build");
    }

    #[test]
    fn resolve_result_decisions_round_trip() {
        let cases = [
            (ResolveResult::accept(), json!({ "decision": "accept" })),
            (
                ResolveResult::modify_command("compile"),
                json!({ "decision": "modify", "command": "compile" }),
            ),
            (
                ResolveResult::modify(TaskModification {
                    command: Some("compile".to_owned()),
                    depends_on: Some(vec![DependsOn::DirectUpstream(TaskName::from("build"))]),
                    weight: Some(4),
                    dependencies: None,
                    inputs: None,
                    tool_version: None,
                }),
                json!({
                    "decision": "modify",
                    "command": "compile",
                    "dependsOn": ["^build"],
                    "weight": 4
                }),
            ),
            (
                ResolveResult::modify(TaskModification::default()),
                json!({ "decision": "modify" }),
            ),
            (
                ResolveResult::prune(Some("script `build` missing in `b`".to_owned())),
                json!({ "decision": "prune", "reason": "script `build` missing in `b`" }),
            ),
            (ResolveResult::prune(None), json!({ "decision": "prune" })),
            (
                ResolveResult::reject("nope"),
                json!({ "decision": "reject", "message": "nope" }),
            ),
        ];

        for (result, expected) in cases {
            let value = serde_json::to_value(&result).expect("result serializes");
            assert_eq!(value, expected);
            let decoded: ResolveResult =
                serde_json::from_value(value).expect("result deserializes");
            assert_eq!(decoded, result);
        }
    }

    #[test]
    fn worker_response_resolved_round_trips() {
        let response = WorkerResponse::resolved("pkg#build", ResolveResult::accept());
        let value = serde_json::to_value(&response).expect("response serializes");
        assert_eq!(value["type"], Value::String("resolved".to_owned()));
        assert_eq!(value["id"], Value::String("pkg#build".to_owned()));

        let decoded: WorkerResponse = serde_json::from_value(value).expect("response deserializes");
        assert_eq!(decoded, response);
        assert_eq!(decoded.id(), "pkg#build");
    }

    #[test]
    fn task_modification_dependencies_replaces_when_some() {
        use luchta_types::TaskDefinition;

        // Start with a definition that has default dependencies
        let mut definition = TaskDefinition::default();
        assert_eq!(
            definition.dependencies,
            vec!["**/*"],
            "default should be **/*"
        );

        // Apply modification with Some(vec!["babel"])
        let modification = TaskModification {
            command: None,
            depends_on: None,
            weight: None,
            dependencies: Some(vec!["babel".to_owned()]),
            inputs: None,
            tool_version: None,
        };
        modification.apply_to(&mut definition);

        assert_eq!(definition.dependencies, vec!["babel"], "should be replaced");
    }

    #[test]
    fn task_modification_dependencies_unchanged_when_none() {
        use luchta_types::TaskDefinition;

        // Start with a definition that has non-default dependencies
        let mut definition = TaskDefinition {
            dependencies: vec!["webpack".to_owned(), "rollup".to_owned()],
            ..TaskDefinition::default()
        };

        // Apply modification with None for dependencies
        let modification = TaskModification {
            command: None,
            depends_on: None,
            weight: None,
            dependencies: None,
            inputs: None,
            tool_version: None,
        };
        modification.apply_to(&mut definition);

        assert_eq!(
            definition.dependencies,
            vec!["webpack".to_owned(), "rollup".to_owned()],
            "should remain unchanged"
        );
    }

    #[test]
    fn task_modification_tool_version_replaces_when_some() {
        assert!(luchta_types::TaskDefinition::default()
            .tool_version
            .is_none());
        assert_eq!(
            modified_tool_version(None, Some("v2.0.0")).as_deref(),
            Some("v2.0.0")
        );
    }

    #[test]
    fn task_modification_tool_version_unchanged_when_none() {
        assert_eq!(
            modified_tool_version(Some("v1.5.0"), None).as_deref(),
            Some("v1.5.0")
        );
    }

    #[test]
    fn task_modification_tool_version_replaces_existing_value() {
        assert_eq!(
            modified_tool_version(Some("v1.0.0"), Some("v2.0.0")).as_deref(),
            Some("v2.0.0")
        );
    }

    fn modified_tool_version(existing: Option<&str>, replacement: Option<&str>) -> Option<String> {
        let mut definition = luchta_types::TaskDefinition {
            tool_version: existing.map(str::to_owned),
            ..luchta_types::TaskDefinition::default()
        };
        let modification = TaskModification {
            tool_version: replacement.map(str::to_owned),
            ..TaskModification::default()
        };
        modification.apply_to(&mut definition);
        definition.tool_version
    }

    #[test]
    fn clamp_subtask_offer_lowers_run_offers_only() {
        let clamped = |subtasks: Option<u32>| {
            let mut request = WorkerRequest::new("pkg#task", "true");
            request.subtasks = subtasks;
            match WorkerMessage::Run(request).clamp_subtask_offer() {
                WorkerMessage::Run(request) => request.subtasks,
                other => panic!("clamp changed the message kind: {other:?}"),
            }
        };
        assert_eq!(clamped(None), None);
        assert_eq!(clamped(Some(0)), None);
        assert_eq!(clamped(Some(1)), Some(1));
        assert_eq!(clamped(Some(9)), Some(super::SUBTASK_PROTOCOL_VERSION));

        let grant = WorkerMessage::RunSubtask(super::RunSubtask::new("pkg#task", "a", 1, 1));
        assert_eq!(grant.clone().clamp_subtask_offer(), grant);
    }

    #[test]
    fn only_grants_and_resumes_are_continuations() {
        let resolve = json!({"id": "pkg#task", "name": "task", "package": "pkg"});
        let resolve: ResolveTask = serde_json::from_value(resolve).expect("valid resolveTask");
        let messages = [
            WorkerMessage::Run(WorkerRequest::new("pkg#task", "true")),
            WorkerMessage::ResolveTask(resolve),
            WorkerMessage::RunSubtask(super::RunSubtask::new("pkg#task", "a", 1, 1)),
            WorkerMessage::ResumeRun {
                id: "pkg#task".to_owned(),
            },
        ];
        let summary: Vec<_> = messages
            .iter()
            .map(|message| (message.kind(), message.id(), message.is_continuation()))
            .collect();
        assert_eq!(
            summary,
            [
                ("run", "pkg#task", false),
                ("resolveTask", "pkg#task", false),
                ("runSubtask", "pkg#task", true),
                ("resumeRun", "pkg#task", true),
            ]
        );
    }

    #[test]
    fn subtask_version_rejects_zero_and_clamps_to_this_crate() {
        let offered = |subtasks: Option<u32>| {
            let mut request = WorkerRequest::new("pkg#task", "true");
            request.subtasks = subtasks;
            request.subtask_version()
        };
        assert_eq!(offered(None), None);
        assert_eq!(offered(Some(0)), None);
        assert_eq!(offered(Some(1)), Some(1));
        assert_eq!(offered(Some(2)), Some(2));
        assert_eq!(offered(Some(3)), Some(2));
        assert_eq!(
            offered(Some(u32::MAX)),
            Some(super::SUBTASK_PROTOCOL_VERSION)
        );
    }

    #[test]
    fn spawn_subtasks_at_stamps_the_given_version() {
        let frame =
            WorkerResponse::spawn_subtasks_at("pkg#task", 7, [super::SubtaskSpec::new("a", 1)]);
        assert_eq!(
            serde_json::to_value(&frame).expect("encode"),
            json!({"type": "spawnSubtasks", "id": "pkg#task", "version": 7, "subtasks": [{"key": "a", "weight": 1}]})
        );
    }
}
