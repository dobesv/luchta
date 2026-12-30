//! Opt-in scheduling trace.
//!
//! When `LUCHTA_SCHED_TRACE=<path>` is set, the CLI opens a [`SchedTrace`] and
//! the executor appends one JSON object per line describing every weight
//! acquisition (graph tasks and worker subtasks), admission-gate waits and the
//! worker frame/byte totals for the run. `scripts/sched-trace-analyze.py`
//! turns a trace into scheduling metrics. When the variable is unset the trace
//! is disabled and every call is a no-op.
//!
//! Event schema (version 1). Every line has `t` (seconds since the trace was
//! opened, just before `run_start`, on the tokio clock) and `ev`:
//!
//! - `run_start`: `version`, `max_weight`, `unix_ms`.
//! - `acquire_requested` / `acquire_granted` / `acquire_cancelled` /
//!   `released`: `acq` (unique id), `kind` (`task` or `subtask`), `task`,
//!   `attempt`, `key` (subtasks only) and `weight` (clamped weight).
//! - `subtasks_announced`: `task`, `attempt`, `count`.
//! - `subtask_dispatched`: `task`, `attempt`, `key`, `weight`, `grant` (the
//!   token sent in `runSubtask`; also for weight-0 subtasks, which need no
//!   acquisition).
//! - `run_held` / `run_resumed`: `task`, `attempt`. The worker held the run
//!   and gave its weight back; the engine took the weight again and sent
//!   `resumeRun`. The task's own acquisition and release events show the
//!   weight itself.
//! - `gate_wait_start` / `gate_wait_end`: `task`, `attempt`; the end event
//!   carries `reason`: `clear` or `idle` when the gate let the subtask
//!   through, `cancelled` when the acquisition was dropped while waiting
//!   (its parent finished or failed first).
//! - `io_totals`: `to_worker_frames`, `to_worker_bytes`, `from_worker_frames`,
//!   `from_worker_bytes`. To-worker counts cover only lines whose write
//!   (and flush) to the worker's stdin succeeded; bytes include the newline.
//!   From-worker counts cover the lines read from its stdout.
//! - `run_end`.

use std::{
    fmt,
    io::{self, Write},
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{json, Map, Value};
use tokio::time::Instant;

/// Environment variable naming the trace output file.
pub const SCHED_TRACE_ENV: &str = "LUCHTA_SCHED_TRACE";

/// Trace schema version written in `run_start`.
pub const SCHED_TRACE_VERSION: u32 = 1;

/// Worker stdin/stdout frame and byte totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoTotals {
    pub to_worker_frames: u64,
    pub to_worker_bytes: u64,
    pub from_worker_frames: u64,
    pub from_worker_bytes: u64,
}

impl IoTotals {
    /// Difference between two cumulative snapshots.
    pub fn since(self, earlier: IoTotals) -> IoTotals {
        IoTotals {
            to_worker_frames: self
                .to_worker_frames
                .saturating_sub(earlier.to_worker_frames),
            to_worker_bytes: self.to_worker_bytes.saturating_sub(earlier.to_worker_bytes),
            from_worker_frames: self
                .from_worker_frames
                .saturating_sub(earlier.from_worker_frames),
            from_worker_bytes: self
                .from_worker_bytes
                .saturating_sub(earlier.from_worker_bytes),
        }
    }
}

/// Cumulative frame/byte counters updated by the worker reader and writer
/// tasks.
#[derive(Debug, Default)]
pub struct IoCounters {
    to_worker_frames: AtomicU64,
    to_worker_bytes: AtomicU64,
    from_worker_frames: AtomicU64,
    from_worker_bytes: AtomicU64,
}

impl IoCounters {
    pub fn count_to_worker(&self, bytes: usize) {
        self.to_worker_frames.fetch_add(1, Ordering::Relaxed);
        self.to_worker_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn count_from_worker(&self, bytes: usize) {
        self.from_worker_frames.fetch_add(1, Ordering::Relaxed);
        self.from_worker_bytes
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn totals(&self) -> IoTotals {
        IoTotals {
            to_worker_frames: self.to_worker_frames.load(Ordering::Relaxed),
            to_worker_bytes: self.to_worker_bytes.load(Ordering::Relaxed),
            from_worker_frames: self.from_worker_frames.load(Ordering::Relaxed),
            from_worker_bytes: self.from_worker_bytes.load(Ordering::Relaxed),
        }
    }
}

struct TraceInner {
    start: Instant,
    out: Mutex<Box<dyn Write + Send>>,
    next_acq: AtomicU64,
}

/// Handle to the scheduling trace. Cloning shares the same output; the
/// default value is disabled.
#[derive(Clone, Default)]
pub struct SchedTrace {
    inner: Option<Arc<TraceInner>>,
}

impl fmt::Debug for SchedTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SchedTrace")
            .field("enabled", &self.is_enabled())
            .finish()
    }
}

impl SchedTrace {
    /// A trace that records nothing.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// Open `path` for appending, buffered.
    pub fn append_to_file(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        Ok(Self::from_writer(Box::new(io::BufWriter::new(file))))
    }

    /// Write events to `out`. Each event is passed to `out` as one complete
    /// line in a single `write_all` call.
    pub fn from_writer(out: Box<dyn Write + Send>) -> Self {
        Self {
            inner: Some(Arc::new(TraceInner {
                start: Instant::now(),
                out: Mutex::new(out),
                next_acq: AtomicU64::new(1),
            })),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.inner.is_some()
    }

    /// Record the start of a run.
    pub fn run_start(&self, max_weight: u32) {
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        self.emit(
            "run_start",
            json!({
                "version": SCHED_TRACE_VERSION,
                "max_weight": max_weight,
                "unix_ms": unix_ms,
            }),
        );
    }

    /// Record the run's worker I/O totals and the end of the run, then flush.
    pub fn run_end(&self, io: IoTotals) {
        self.emit(
            "io_totals",
            json!({
                "to_worker_frames": io.to_worker_frames,
                "to_worker_bytes": io.to_worker_bytes,
                "from_worker_frames": io.from_worker_frames,
                "from_worker_bytes": io.from_worker_bytes,
            }),
        );
        self.emit("run_end", json!({}));
        if let Some(inner) = &self.inner {
            if let Ok(mut out) = inner.out.lock() {
                let _ = out.flush();
            }
        }
    }

    /// Append one event. `fields` must be a JSON object.
    pub(crate) fn emit(&self, ev: &str, fields: Value) {
        let Some(inner) = &self.inner else {
            return;
        };
        let mut object = Map::new();
        object.insert("t".to_owned(), json!(inner.start.elapsed().as_secs_f64()));
        object.insert("ev".to_owned(), json!(ev));
        if let Value::Object(extra) = fields {
            object.extend(extra);
        }
        let mut line = Value::Object(object).to_string();
        line.push('\n');
        if let Ok(mut out) = inner.out.lock() {
            let _ = out.write_all(line.as_bytes());
        }
    }

    fn next_acq_id(&self) -> u64 {
        self.inner
            .as_ref()
            .map_or(0, |inner| inner.next_acq.fetch_add(1, Ordering::Relaxed))
    }

    /// Start tracing one acquisition; logs `acquire_requested`.
    pub(crate) fn request(&self, info: AcqInfo) -> TraceTicket {
        let acq = self.next_acq_id();
        let ticket = TraceTicket {
            trace: self.clone(),
            acq,
            info,
            granted: false,
        };
        ticket.log("acquire_requested");
        ticket
    }
}

/// What an acquisition is for.
#[derive(Debug, Clone)]
pub(crate) struct AcqInfo {
    pub(crate) task: String,
    pub(crate) attempt: u32,
    pub(crate) key: Option<String>,
    pub(crate) weight: u32,
}

impl AcqInfo {
    pub(crate) fn fields(&self) -> Value {
        let mut fields = json!({
            "kind": if self.key.is_some() { "subtask" } else { "task" },
            "task": self.task,
            "attempt": self.attempt,
            "weight": self.weight,
        });
        if let (Some(key), Value::Object(map)) = (&self.key, &mut fields) {
            map.insert("key".to_owned(), json!(key));
        }
        fields
    }
}

/// One traced acquisition. Dropping it logs `released` once granted, or
/// `acquire_cancelled` when the acquisition never completed.
#[derive(Debug)]
pub(crate) struct TraceTicket {
    trace: SchedTrace,
    acq: u64,
    info: AcqInfo,
    granted: bool,
}

impl TraceTicket {
    pub(crate) fn granted(&mut self) {
        self.granted = true;
        self.log("acquire_granted");
    }

    fn log(&self, ev: &str) {
        if !self.trace.is_enabled() {
            return;
        }
        let mut fields = self.info.fields();
        if let Value::Object(map) = &mut fields {
            map.insert("acq".to_owned(), json!(self.acq));
        }
        self.trace.emit(ev, fields);
    }
}

impl Drop for TraceTicket {
    fn drop(&mut self) {
        let ev = if self.granted {
            "released"
        } else {
            "acquire_cancelled"
        };
        self.log(ev);
    }
}
