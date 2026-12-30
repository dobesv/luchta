use std::path::PathBuf;

use clap::{Parser, Subcommand};

/// How much progress output `luchta run` prints.
///
/// JSONL and color output are explicit future work and intentionally absent
/// here.
///
/// Three places decide what a mode prints, and none matches on the whole enum,
/// so a new variant silently inherits a default from each. `live_status_enabled`
/// admits only [`OutputMode::Default`], so a new variant is append-only.
/// `should_render` in `run::pause` excludes only [`OutputMode::Summary`], so a
/// new variant does emit periodic status lines. Pause and resume notices via
/// `PressureEnv::notify_paused`/`notify_resumed` print to stderr in all modes,
/// bypassing both gates. Revisit all three when adding a new variant.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum OutputMode {
    /// Live in-place progress on a capable interactive terminal (`TERM` is not
    /// `dumb`), or append-only progress every 5s otherwise, plus a final summary.
    #[default]
    Default,
    /// Append-only progress every 5s plus a final summary, even on a terminal
    /// that could redraw in place.
    ///
    /// Use this when a process supervisor sits between Luchta and the terminal.
    /// Tools like Overmind, Foreman, and Hivemind run each process in a pty and
    /// then forward its bytes to a line-buffered reader, so an in-place status
    /// line that never emits a newline is buffered instead of shown. See GitHub
    /// issue #335.
    Plain,
    /// Only the final summary line; no periodic progress. Memory-pressure
    /// pause and resume notices still print to stderr so a gated run does not
    /// look hung.
    Summary,
}

#[derive(Debug, Parser)]
#[command(name = "luchta")]
#[command(about = "Rust monorepo build orchestration tool")]
#[command(version)]
pub struct Cli {
    #[arg(long, value_name = "PATH", global = true)]
    pub workspace_root: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    Run {
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,

        /// Print the tasks in the order they would run (grouped into parallel
        /// waves) without executing them.
        #[arg(long)]
        dry_run: bool,

        /// Control how much progress output is printed.
        ///
        /// Overrides `LUCHTA_OUTPUT`; otherwise defaults to `default`.
        #[arg(long, value_enum)]
        output: Option<OutputMode>,

        /// Disable pausing new task dispatch while the OS reports memory
        /// pressure.
        ///
        /// By default luchta pauses dispatching NEW tasks while the OS
        /// reports memory pressure; in-flight tasks continue until
        /// completion. This flag turns that off entirely, the escape hatch
        /// for a machine whose pressure signal misbehaves, or a build that
        /// must not stall behind an unrelated hog. Also settable via
        /// `LUCHTA_NO_MEM_PRESSURE`.
        #[arg(long)]
        no_mem_pressure: bool,

        /// Disable the resident-worker subtask protocol.
        ///
        /// By default every resident-worker `run` request offers the
        /// subtask protocol, letting the worker spawn subtasks that share
        /// luchta's weight budget. With this flag no `run` request carries
        /// `subtasks`, so workers fall back to running the job under its
        /// own permit. Also settable via `LUCHTA_NO_WORKER_SUBTASKS`.
        #[arg(long)]
        no_worker_subtasks: bool,

        /// Override maximum cumulative task weight allowed to run at once.
        ///
        /// Flag overrides `LUCHTA_MAX_WEIGHT`; otherwise uses config
        /// `concurrency.maxWeight`, falling back to available parallelism.
        #[arg(long, value_name = "WEIGHT")]
        max_weight: Option<String>,

        /// Only run tasks for packages changed since this git ref (plus their dependents),
        /// or tasks whose declared inputs matched a changed file.
        #[arg(long, value_name = "GIT_REF")]
        since: Option<String>,

        /// Continue running independent tasks after a task fails (only transitive dependents are
        /// skipped); exit non-zero if any task failed.
        #[arg(long = "continue")]
        continue_on_failure: bool,

        /// Skip all caching: do not restore from cache, do not write to shared cache. Local workspace metadata is still updated.
        #[arg(long)]
        no_cache: bool,
    },
    Watch {
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,

        /// Control how much progress output is printed.
        ///
        /// Overrides `LUCHTA_OUTPUT`; otherwise defaults to `default`.
        #[arg(long, value_enum)]
        output: Option<OutputMode>,

        /// Disable pausing new task dispatch while the OS reports memory
        /// pressure.
        ///
        /// By default luchta pauses dispatching NEW tasks while the OS
        /// reports memory pressure; in-flight tasks continue until
        /// completion. This flag turns that off entirely, the escape hatch
        /// for a machine whose pressure signal misbehaves, or a build that
        /// must not stall behind an unrelated hog. Also settable via
        /// `LUCHTA_NO_MEM_PRESSURE`.
        #[arg(long)]
        no_mem_pressure: bool,

        /// Disable the resident-worker subtask protocol.
        ///
        /// By default every resident-worker `run` request offers the
        /// subtask protocol, letting the worker spawn subtasks that share
        /// luchta's weight budget. With this flag no `run` request carries
        /// `subtasks`, so workers fall back to running the job under its
        /// own permit. Also settable via `LUCHTA_NO_WORKER_SUBTASKS`.
        #[arg(long)]
        no_worker_subtasks: bool,

        /// Override maximum cumulative task weight allowed to run at once.
        ///
        /// Flag overrides `LUCHTA_MAX_WEIGHT`; otherwise uses config
        /// `concurrency.maxWeight`, falling back to available parallelism.
        #[arg(long, value_name = "WEIGHT")]
        max_weight: Option<String>,

        /// Continue running independent tasks after a task fails (only transitive dependents are
        /// skipped); exit non-zero if any task failed.
        #[arg(long = "continue")]
        continue_on_failure: bool,

        /// Skip all caching: do not restore from cache, do not write to shared cache. Local workspace metadata is still updated.
        #[arg(long)]
        no_cache: bool,

        /// Debounce filesystem changes for this many milliseconds before scheduling rebuild.
        #[arg(long, value_name = "MS", default_value_t = 150)]
        debounce: u64,

        /// On each rebuild, list the changed files that triggered it (first 10 plus a count).
        ///
        /// Useful for diagnosing unexpected or repeated rebuilds.
        #[arg(long)]
        show_changed_files: bool,
    },
    /// Wait for another process to bring tasks and their dependencies up to date.
    Await {
        /// Task names to wait for; supports glob wildcards.
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,
    },
    /// View cached logs and metadata for previously executed tasks.
    Logs {
        /// Task names to match; supports glob wildcards.
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,

        /// Filter to tasks that took at least this many milliseconds.
        #[arg(long = "time-taken", value_name = "MS")]
        time_taken: Option<u64>,

        /// Filter to tasks that failed (succeeded == false).
        #[arg(long)]
        failed: bool,

        /// Show the stored effective input patterns (globs, marked detected or
        /// declared) plus input file metadata (path, size, mtime, hash) for each task.
        #[arg(long = "show-inputs")]
        show_inputs: bool,

        /// Show the stored effective output patterns (globs, marked detected or
        /// declared) plus output file metadata (path, size, mtime, hash) for each task.
        #[arg(long = "show-outputs")]
        show_outputs: bool,

        /// Show the persisted cache nonce per task.
        #[arg(long = "show-cache-nonce")]
        show_cache_nonce: bool,

        /// Exact names of attached report files to extract verbatim. Repeat to target multiple files.
        #[arg(long = "file", value_name = "NAME")]
        files: Vec<String>,
    },
    /// Explain why a task would run or skip.
    ///
    /// For each matched pkg×task, prints three facts:
    /// (1) if PRUNED, the prune reason;
    /// (2) the persisted run_reason from the prior record ("last ran");
    /// (3) a LIVE decide() result ("what would happen now").
    Why {
        /// Task names to match; supports glob wildcards.
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,

        /// Show which input files changed.
        #[arg(long = "show-inputs")]
        show_inputs: bool,

        /// Show which output files changed.
        #[arg(long = "show-outputs")]
        show_outputs: bool,
    },
    /// List runnable tasks and their metadata.
    List {
        /// Task names to match; supports glob wildcards.
        tasks: Vec<String>,

        /// Match package NAMEs (not paths); supports glob wildcards. Repeat to target multiple packages.
        #[arg(short = 'p', long = "package")]
        packages: Vec<String>,

        /// Match the given task names as top-level (workspace-root) tasks
        /// instead of package tasks.
        #[arg(short = 'T', long = "top-level")]
        top_level: bool,

        /// Only include tasks affected by changes since the given git ref (plus their
        /// dependents), including tasks whose declared inputs matched a changed file.
        #[arg(long, value_name = "GIT_REF")]
        since: Option<String>,

        /// List unique packages owning the selected tasks (name + path) instead of tasks.
        /// Only packages owning at least one selected task appear.
        #[arg(long = "packages")]
        packages_mode: bool,

        /// Emit machine-readable JSON output.
        #[arg(long = "json")]
        json: bool,
    },
    Check,
}
