//! Per-cycle admission wiring for the engine: the memory-pressure gate that
//! holds new weight acquisitions, and the optional scheduling trace.
//!
//! The gate reads a shared signal that a background task refreshes on its own
//! timer. The dispatch loop's pause check only runs when a graph task becomes
//! ready, so while every slot is busy with worker subtasks nothing would
//! re-sample memory and a held subtask could wait on a stale verdict forever.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use luchta_engine::admission::AdmissionGate;
use luchta_engine::sched_trace::{SchedTrace, SCHED_TRACE_ENV};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::memory_pressure::MemoryMonitor;

/// How often the gate's pressure signal is re-sampled. Matches the dispatch
/// loop's pause re-check cadence.
const REFRESH_INTERVAL: Duration = Duration::from_millis(250);

/// Stops the pressure refresher when the cycle ends.
pub(crate) struct PressureRefresher {
    task: Option<JoinHandle<()>>,
}

impl Drop for PressureRefresher {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Builds the admission gate for one cycle.
///
/// With memory pressure disabled (`--no-mem-pressure` or
/// `LUCHTA_NO_MEM_PRESSURE`) the gate is permanently open and nothing samples
/// memory. Otherwise a background task re-samples `monitor` every
/// [`REFRESH_INTERVAL`] for as long as the returned guard lives.
pub(crate) fn start_admission_gate(
    enabled: bool,
    monitor: MemoryMonitor,
) -> (AdmissionGate, PressureRefresher) {
    let (held, refresher) = spawn_pressure_signal(enabled, monitor);
    let gate = held.map_or_else(AdmissionGate::open, AdmissionGate::from_watch);
    (gate, refresher)
}

/// The refreshed "hold new acquisitions" signal, or `None` when disabled.
fn spawn_pressure_signal(
    enabled: bool,
    mut monitor: MemoryMonitor,
) -> (Option<watch::Receiver<bool>>, PressureRefresher) {
    if !enabled {
        return (None, PressureRefresher { task: None });
    }
    let (tx, rx) = watch::channel(monitor.check().paused);
    let task = tokio::spawn(refresh_pressure(monitor, tx));
    (Some(rx), PressureRefresher { task: Some(task) })
}

async fn refresh_pressure(mut monitor: MemoryMonitor, tx: watch::Sender<bool>) {
    let mut tick = tokio::time::interval(REFRESH_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    tick.tick().await;
    while !tx.is_closed() {
        tick.tick().await;
        let paused = monitor.check().paused;
        tx.send_if_modified(|held| std::mem::replace(held, paused) != paused);
    }
}

/// Opens the scheduling trace named by `LUCHTA_SCHED_TRACE`, if set.
pub(crate) fn sched_trace_from_env() -> SchedTrace {
    open_sched_trace(std::env::var_os(SCHED_TRACE_ENV))
}

/// Opens the trace at `path` for appending, so a watch session's cycles land
/// in one file as consecutive runs. An unset or empty path disables tracing; a
/// file that can't be opened prints a warning and disables it, since a trace
/// is a diagnostic and shouldn't fail the build.
fn open_sched_trace(path: Option<OsString>) -> SchedTrace {
    let Some(path) = path.filter(|path| !path.is_empty()) else {
        return SchedTrace::disabled();
    };
    SchedTrace::append_to_file(Path::new(&path)).unwrap_or_else(|err| {
        eprintln!(
            "warning: cannot open {SCHED_TRACE_ENV}={}: {err}; scheduling trace disabled",
            Path::new(&path).display()
        );
        SchedTrace::disabled()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use luchta_engine::sched_trace::IoTotals;

    use super::*;
    use crate::memory_pressure::{MemoryPressure, PressureDetail};

    fn pressure(paused: bool) -> MemoryPressure {
        MemoryPressure {
            paused,
            detail: paused.then_some(PressureDetail::Critical),
        }
    }

    static REFRESH_PAUSED: AtomicBool = AtomicBool::new(true);

    fn refresh_sample() -> Option<MemoryPressure> {
        Some(pressure(REFRESH_PAUSED.load(Ordering::SeqCst)))
    }

    #[tokio::test(start_paused = true)]
    async fn refresher_updates_signal_without_any_dispatch() {
        REFRESH_PAUSED.store(true, Ordering::SeqCst);
        let monitor = MemoryMonitor::with_sample_fn(true, refresh_sample).without_cache();
        let (held, _refresher) = spawn_pressure_signal(true, monitor);
        let mut held = held.expect("enabled gate has a signal");
        assert!(*held.borrow_and_update(), "initial sample is paused");

        REFRESH_PAUSED.store(false, Ordering::SeqCst);
        tokio::time::timeout(REFRESH_INTERVAL * 2, held.changed())
            .await
            .expect("refresher re-samples on its own timer")
            .expect("refresher alive");
        assert!(!*held.borrow(), "pressure cleared");

        REFRESH_PAUSED.store(true, Ordering::SeqCst);
        tokio::time::timeout(REFRESH_INTERVAL * 2, held.changed())
            .await
            .expect("refresher keeps sampling")
            .expect("refresher alive");
        assert!(*held.borrow(), "pressure back");
    }

    static DISABLED_SAMPLES: AtomicUsize = AtomicUsize::new(0);

    fn disabled_sample() -> Option<MemoryPressure> {
        DISABLED_SAMPLES.fetch_add(1, Ordering::SeqCst);
        Some(pressure(true))
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_pressure_leaves_gate_open_and_never_samples() {
        let monitor = MemoryMonitor::with_sample_fn(false, disabled_sample).without_cache();
        let (held, refresher) = spawn_pressure_signal(false, monitor);
        assert!(held.is_none(), "--no-mem-pressure bypasses the gate");
        assert!(refresher.task.is_none());
        tokio::time::sleep(REFRESH_INTERVAL * 4).await;
        assert_eq!(DISABLED_SAMPLES.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_refresher_stops_sampling() {
        let monitor = MemoryMonitor::with_sample_fn(true, refresh_sample).without_cache();
        let (held, refresher) = spawn_pressure_signal(true, monitor);
        let mut held = held.expect("enabled gate has a signal");
        drop(refresher);
        tokio::task::yield_now().await;
        assert!(
            held.changed().await.is_err(),
            "sender dropped with the aborted task"
        );
    }

    #[test]
    fn trace_is_disabled_without_a_path() {
        assert!(!open_sched_trace(None).is_enabled());
        assert!(!open_sched_trace(Some(OsString::new())).is_enabled());
    }

    #[test]
    fn trace_unopenable_path_disables_tracing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("missing").join("trace.jsonl");
        assert!(!open_sched_trace(Some(path.into_os_string())).is_enabled());
    }

    #[tokio::test]
    async fn trace_written_only_when_path_given() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("trace.jsonl");
        let trace = open_sched_trace(Some(path.clone().into_os_string()));
        assert!(trace.is_enabled());
        trace.run_start(4);
        trace.run_end(IoTotals::default());
        let text = std::fs::read_to_string(&path).expect("trace file");
        let events: Vec<&str> = text
            .lines()
            .map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).expect("json line");
                if value["ev"] == "run_start" {
                    "run_start"
                } else if value["ev"] == "run_end" {
                    "run_end"
                } else {
                    "other"
                }
            })
            .collect();
        assert_eq!(events, ["run_start", "other", "run_end"]);
    }
}
