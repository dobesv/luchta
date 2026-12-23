//! (ix) A trace produced by a real run is readable by the analysis script and
//! yields every metric.

use std::path::Path;
use std::process::Command;

use serde_json::Value;

use super::harness::{is, settle_grants, Rig};

fn analyze(trace: &Path) -> Value {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/sched-trace-analyze.py");
    let output = Command::new("python3")
        .arg(&script)
        .arg("--json")
        .arg(trace)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run python3");
    assert!(
        output.status.success(),
        "analysis failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("analysis JSON")
}

// qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
#[tokio::test]
async fn engine_trace_feeds_analysis_script() {
    let rig = Rig::new(2);
    let (parent, mut conn) = rig.start_on_new_worker("parent", 2).await;
    conn.spawn(&parent.id, &[("a", 1), ("b", 1), ("c", 0)])
        .await;
    // qual:allow(dry, fragment) reason: "each test drives its own fake-worker exchange step by step"
    settle_grants(&mut conn, &parent.id, 3).await;
    rig.trace
        .wait_for("b released", is("released", &parent.id, Some("b")))
        .await;
    conn.done(&parent.id, 0).await;
    parent.succeeds().await;
    rig.executor.finish_sched_trace(rig.manager.io_totals());

    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("trace.jsonl");
    let lines: Vec<String> = rig.trace.events().iter().map(Value::to_string).collect();
    std::fs::write(&path, lines.join("\n") + "\n").expect("write trace");
    let report = analyze(&path);
    let run = &report["runs"][0];
    assert_eq!(report["runs"].as_array().map(Vec::len), Some(1));
    assert_eq!(run["complete"], true);
    assert_eq!(run["max_weight"], 2);
    assert_eq!(run["peak_in_use_weight"], 2);
    assert_eq!(run["task_acquisitions"], 1);
    assert_eq!(run["subtasks_announced"], 3);
    assert_eq!(run["subtasks_dispatched"], 3);
    assert_eq!(run["zero_weight_subtasks"], 1);
    assert_eq!(run["subtask_acquisitions"], 2);
    for metric in [
        "wall_s",
        "idle_while_queued_s",
        "queued_s",
        "free_weight_s_while_queued",
        "gate_held_s",
    ] {
        assert!(run[metric].as_f64().is_some(), "{metric} missing: {run}");
    }
    // run + three runSubtask frames to the worker; spawn, three subtaskDone
    // and done back.
    assert_eq!(run["io"]["to_worker_frames"], 4);
    assert_eq!(run["io"]["from_worker_frames"], 5);
    assert!(run["io"]["to_worker_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(run["io"]["from_worker_bytes"].as_u64().unwrap_or(0) > 0);
    rig.finish_quiet().await;
}

/// The checked-in sample (`scripts/tests/fixtures/sched-trace-sample.jsonl`)
/// produces every metric with hand-computed values.
#[test]
fn checked_in_sample_trace_produces_every_metric() {
    let sample = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../scripts/tests/fixtures/sched-trace-sample.jsonl");
    let report = analyze(&sample);
    let run = &report["runs"][0];
    assert_eq!(report["runs"].as_array().map(Vec::len), Some(2));
    let close = |metric: &str, want: f64| {
        let got = run[metric].as_f64().unwrap_or(f64::NAN);
        assert!((got - want).abs() < 1e-9, "{metric}: {got} != {want}");
    };
    close("wall_s", 3.2);
    close("idle_while_queued_s", 0.3);
    close("queued_s", 1.6);
    close("free_weight_s_while_queued", 0.8);
    close("gate_held_s", 0.4);
    assert_eq!(run["peak_in_use_weight"], 4);
    assert_eq!(run["subtasks_announced"], 5);
    assert_eq!(run["subtasks_dispatched"], 5);
    assert_eq!(run["subtask_acquisitions"], 4);
    assert_eq!(run["io"]["to_worker_frames"], 8);
    assert_eq!(run["io"]["from_worker_bytes"], 3400);
}
