use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
    time::Duration,
};

use luchta_types::WorkerDefinition;
use tempfile::TempDir;
use tokio::{process::Command, sync::Barrier, time::Instant};

use super::{WorkerError, WorkerManager};
use crate::{task_graph::TaskResolver, worker::io_tasks::evict_worker_handle, WorkerRequest};
use luchta_worker::{TaskProgress, WorkerDonePayload};

#[derive(Clone, Copy)]
struct TestWorkerRef<'a> {
    name: &'a str,
}

impl<'a> TestWorkerRef<'a> {
    const fn new(name: &'a str) -> Self {
        Self { name }
    }
}

#[derive(Clone, Copy)]
struct TestJobRef<'a> {
    worker: &'a str,
    id: &'a str,
}

impl<'a> TestJobRef<'a> {
    const fn new(worker: &'a str, id: &'a str) -> Self {
        Self { worker, id }
    }
}

#[tokio::test]
async fn single_job_happy_path() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = echo_then_done_worker(temp.path(), "happy-worker.sh", Some("hello"), 7);
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let outcome = run_one_job(&manager).await.expect("job succeeds");

    assert_eq!(outcome.exit_code, 7);
    assert_eq!(outcome.detected_outputs, None);
    assert!(outcome.logs.is_empty());
    manager.shutdown().await;
}

#[tokio::test]
async fn sequential_jobs_reuse_single_process() {
    let temp = TempDir::new().expect("tempdir");
    let pid_file = temp.path().join("pid.txt");
    let count_file = temp.path().join("count.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "reuse-worker.sh",
        &format!(
            r#"#!/bin/sh
if [ ! -f "{pid}" ]; then
  echo $$ > "{pid}"
fi
count=0
while IFS= read -r line; do
  count=$((count + 1))
  echo "$count" > "{count_file}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            pid = pid_file.display(),
            count_file = count_file.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    manager
        .run_job("fake", WorkerRequest::new("pkg#one", "echo one"), None)
        .await
        .expect("first job succeeds");
    manager
        .run_job("fake", WorkerRequest::new("pkg#two", "echo two"), None)
        .await
        .expect("second job succeeds");
    manager.shutdown().await;

    let pid = fs::read_to_string(&pid_file).expect("pid recorded");
    let count = fs::read_to_string(&count_file).expect("count recorded");
    assert!(!pid.trim().is_empty());
    assert_eq!(count.trim(), "2");
}

#[tokio::test]
async fn concurrent_jobs_interleave_without_crosstalk() {
    let temp = TempDir::new().expect("tempdir");
    let counter = Arc::new(AtomicU32::new(0));
    let gate_file = temp.path().join("gate.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "concurrent-worker.sh",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  (
    printf '{{"type":"log","id":"%s","stream":"stdout","line":"start"}}\n' "$id"
    while [ ! -f "{gate}" ]; do
      sleep 0.01
    done
    printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
  ) &
done
wait
"#,
            gate = gate_file.display(),
        ),
    );
    let manager = Arc::new(manager_with_worker(
        TestWorkerRef::new("fake"),
        &worker_path,
    ));
    let barrier = Arc::new(Barrier::new(3));

    let spawn_job = |id: &'static str| {
        let manager = Arc::clone(&manager);
        let barrier = Arc::clone(&barrier);
        let counter = Arc::clone(&counter);
        tokio::spawn(async move {
            barrier.wait().await;
            let outcome = manager
                .run_job("fake", WorkerRequest::new(id, "echo hi"), None)
                .await
                .expect("job succeeds");
            counter.fetch_add(1, Ordering::SeqCst);
            outcome.exit_code
        })
    };

    let first = spawn_job("pkg#one");
    let second = spawn_job("pkg#two");
    barrier.wait().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&gate_file, "go").expect("gate written");

    assert_eq!(first.await.expect("first joined"), 0);
    assert_eq!(second.await.expect("second joined"), 0);
    assert_eq!(counter.load(Ordering::SeqCst), 2);

    Arc::try_unwrap(manager)
        .expect("manager only ref")
        .shutdown()
        .await;
}

/// Regression test for issue #64: a worker that emits far more log lines than
/// the per-job response channel capacity (64) must not lose any of them. The
/// shared stdout reader applies back-pressure (`send().await`) instead of
/// dropping responses when the channel is full, so every emitted line is
/// delivered to the consumer and captured by the sink.
#[tokio::test]
async fn high_log_volume_does_not_drop_lines() {
    const LINE_COUNT: usize = 1000;

    let temp = TempDir::new().expect("tempdir");
    // For each request, emit LINE_COUNT log lines (each tagged with its
    // sequence number) and then report done. LINE_COUNT greatly exceeds the
    // 64-slot per-job channel, so the old `try_send` path would have dropped
    // lines once the consumer fell behind.
    let worker_path = write_worker_script(
        temp.path(),
        "high-volume-worker.sh",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  i=1
  while [ "$i" -le {count} ]; do
    printf '{{"type":"log","id":"%s","stream":"stdout","line":"line-%s"}}\n' "$id" "$i"
    i=$((i + 1))
  done
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            count = LINE_COUNT,
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);
    let sink = crate::ExecutionLogSink::new();

    let outcome = manager
        .run_job(
            "fake",
            WorkerRequest::new("pkg#task", "echo hi"),
            Some(&sink),
        )
        .await
        .expect("job succeeds");
    assert_eq!(outcome.exit_code, 0);

    let lines = sink.lines();
    assert_eq!(
        lines.len(),
        LINE_COUNT,
        "all worker log lines must be captured, none dropped"
    );
    // Every line must be present exactly once, in order, with no gaps.
    for (index, captured) in lines.iter().enumerate() {
        assert_eq!(captured.line, format!("line-{}", index + 1));
    }

    manager.shutdown().await;
}

#[tokio::test]
async fn run_negotiates_progress_only_when_a_sink_is_attached() {
    let temp = TempDir::new().expect("tempdir");
    let requests = temp.path().join("requests.jsonl");
    let worker_path = write_worker_script(
        temp.path(),
        "progress-capability-worker.sh",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{requests}"
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            requests = requests.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    manager
        .run_job("fake", WorkerRequest::new("without", "build"), None)
        .await
        .expect("job without sink succeeds");
    let sink = crate::ExecutionLogSink::new();
    manager
        .run_job("fake", WorkerRequest::new("with", "build"), Some(&sink))
        .await
        .expect("job with sink succeeds");

    let lines = fs::read_to_string(requests).expect("requests recorded");
    let requests = lines
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("request JSON"))
        .collect::<Vec<_>>();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].get("progress"), None);
    assert_eq!(requests[1]["progress"], true);
    manager.shutdown().await;
}

#[tokio::test]
async fn progress_updates_are_intermediate_latest_wins_and_completion_clears() {
    let temp = TempDir::new().expect("tempdir");
    let gate = temp.path().join("gate");
    let worker_path = write_worker_script(
        temp.path(),
        "progress-worker.sh",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"progress","id":"%s","completed":1,"pending":9}}\n' "$id"
  printf '{{"type":"progress","id":"%s","completed":6,"skipped":2,"running":1,"pending":3}}\n' "$id"
  while [ ! -f "{gate}" ]; do sleep 0.01; done
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            gate = gate.display(),
        ),
    );
    let manager = Arc::new(manager_with_worker(
        TestWorkerRef::new("fake"),
        &worker_path,
    ));
    let sink = crate::ExecutionLogSink::new();
    let job = {
        let manager = Arc::clone(&manager);
        let sink = sink.clone();
        tokio::spawn(async move {
            manager
                .run_job("fake", WorkerRequest::new("pkg#task", "build"), Some(&sink))
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if sink
                .progress()
                .is_some_and(|progress| progress.completed == 6)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("latest progress arrives before terminal response");
    assert_eq!(
        sink.progress(),
        Some(TaskProgress {
            completed: 6,
            skipped: 2,
            running: 1,
            pending: 3,
        })
    );

    fs::write(gate, "go").expect("release worker");
    assert_eq!(
        job.await
            .expect("job task joins")
            .expect("job succeeds")
            .exit_code,
        0
    );
    assert_eq!(sink.progress(), None);

    Arc::try_unwrap(manager)
        .expect("manager only ref")
        .shutdown()
        .await;
}

#[tokio::test]
async fn concurrent_first_calls_spawn_single_worker_process() {
    let temp = TempDir::new().expect("tempdir");
    let pid_file = temp.path().join("pids.txt");
    let gate_file = temp.path().join("gate.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "single-spawn-worker.sh",
        &format!(
            r#"#!/bin/sh
echo $$ >> "{pid_file}"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  while [ ! -f "{gate_file}" ]; do
    sleep 0.01
  done
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            pid_file = pid_file.display(),
            gate_file = gate_file.display(),
        ),
    );
    let manager = Arc::new(manager_with_worker(
        TestWorkerRef::new("fake"),
        &worker_path,
    ));
    let barrier = Arc::new(Barrier::new(9));

    let handles = (0..8)
        .map(|index| {
            let manager = Arc::clone(&manager);
            let barrier = Arc::clone(&barrier);
            tokio::spawn(async move {
                barrier.wait().await;
                manager
                    .run_job(
                        "fake",
                        WorkerRequest::new(format!("pkg#job-{index}"), "echo hi"),
                        None,
                    )
                    .await
                    .expect("job succeeds")
                    .exit_code
            })
        })
        .collect::<Vec<_>>();

    barrier.wait().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    fs::write(&gate_file, "go").expect("gate written");

    for handle in handles {
        assert_eq!(handle.await.expect("job joined"), 0);
    }

    let pid_lines = fs::read_to_string(&pid_file)
        .expect("pid file written")
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    assert_eq!(pid_lines, 1, "expected exactly one worker process");

    Arc::try_unwrap(manager)
        .expect("manager only ref")
        .shutdown()
        .await;
}

#[tokio::test]
async fn report_response_is_collected_and_run_completes_normally() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "report-worker.sh",
        r##"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{"type":"report","id":"%s","filename":"summary.md","mimeType":"text/markdown","content":"# hi"}\n' "$id"
  printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
done
"##,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);
    let sink = crate::ExecutionLogSink::new();

    let outcome = manager
        .run_job(
            "fake",
            WorkerRequest::new("pkg#task", "echo hi"),
            Some(&sink),
        )
        .await
        .expect("job succeeds");

    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        sink.reports(),
        vec![crate::CollectedReport {
            filename: "summary.md".to_owned(),
            mime_type: "text/markdown".to_owned(),
            content: "# hi".to_owned(),
        }]
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn invalid_report_filename_is_dropped_and_run_continues() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "invalid-report-worker.sh",
        r##"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{"type":"report","id":"%s","filename":"../escape.txt","mimeType":"text/plain","content":"bad"}\n' "$id"
  printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
done
"##,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);
    let sink = crate::ExecutionLogSink::new();

    let outcome = manager
        .run_job(
            "fake",
            WorkerRequest::new("pkg#task", "echo hi"),
            Some(&sink),
        )
        .await
        .expect("job succeeds");

    assert_eq!(outcome.exit_code, 0);
    assert!(sink.reports().is_empty());

    manager.shutdown().await;
}

#[tokio::test]
async fn duplicate_report_filename_uses_last_wins() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "duplicate-report-worker.sh",
        r##"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{"type":"report","id":"%s","filename":"summary.md","mimeType":"text/plain","content":"first"}\n' "$id"
  printf '{"type":"report","id":"%s","filename":"summary.md","mimeType":"text/plain","content":"second"}\n' "$id"
  printf '{"type":"done","id":"%s","exitCode":0}\n' "$id"
done
"##,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);
    let sink = crate::ExecutionLogSink::new();

    let outcome = manager
        .run_job(
            "fake",
            WorkerRequest::new("pkg#task", "echo hi"),
            Some(&sink),
        )
        .await
        .expect("job succeeds");

    assert_eq!(outcome.exit_code, 0);
    assert_eq!(
        sink.reports(),
        vec![crate::CollectedReport {
            filename: "summary.md".to_owned(),
            mime_type: "text/plain".to_owned(),
            content: "second".to_owned(),
        }]
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn unexpected_done_response_to_resolve_returns_protocol_error_with_worker_and_id() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "unexpected-done-worker.sh",
        r#"#!/bin/sh
read -r line
id=$(printf '%s
' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
printf '{"type":"done","id":"%s","exitCode":0}
' "$id"
while IFS= read -r _; do :; done
"#,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .resolve(
            "fake",
            luchta_worker::ResolveTask {
                id: "pkg#protocol".to_string(),
                name: "build".to_string(),
                command: String::new(),
                package: "pkg".to_string(),
                cwd: None,
                scripts: Vec::new(),
                inputs: Vec::new(),
                mode: luchta_worker::ResolveMode::Run,
            },
        )
        .await
        .expect_err("unexpected done response should fail protocol check");

    assert!(
        error.contains(
            "worker 'fake' protocol error for job 'pkg#protocol': unexpected 'done' response"
        ),
        "unexpected protocol display: {error}"
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn worker_exit_without_done_returns_crashed() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "crash-worker.sh",
        r#"#!/bin/sh
read -r _
exit 0
"#,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .run_job("fake", WorkerRequest::new("pkg#task", "echo hi"), None)
        .await
        .expect_err("job should fail");

    assert_crashed_job(&error, TestJobRef::new("fake", "pkg#task"));
    manager.shutdown().await;
}

#[tokio::test]
async fn oversized_worker_stdout_line_returns_crashed() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "oversized-line-worker.sh",
        r#"#!/bin/sh
read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
python3 - "$id" <<'PY'
import sys
job_id = sys.argv[1]
print('{"type":"log","id":"' + job_id + '","stream":"stdout","line":"' + ('x' * 1048600) + '"}')
PY
"#,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .run_job("fake", WorkerRequest::new("pkg#task", "echo hi"), None)
        .await
        .expect_err("oversized line should crash worker job");

    assert_crashed_job(&error, TestJobRef::new("fake", "pkg#task"));
    manager.shutdown().await;
}

#[tokio::test]
async fn post_crash_job_retries_within_timeout() {
    let temp = TempDir::new().expect("tempdir");
    let crash_count_file = temp.path().join("crash-count.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "post-crash-timeout.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
if [ "$count" -eq 1 ]; then
  read -r _
  echo "boom from first worker" >&2
  exit 17
fi
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            count_file = crash_count_file.display(),
        ),
    );
    let manager = manager_with_worker_timeout(
        TestWorkerRef::new("fake"),
        &worker_path,
        Duration::from_millis(200),
    );

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        manager.run_job("fake", WorkerRequest::new("pkg#crash", "echo hi"), None),
    )
    .await
    .expect("crash-then-retry job must not hang")
    .expect("job should succeed after retry");
    assert_eq!(outcome.exit_code, 0);

    let spawn_count = fs::read_to_string(&crash_count_file).expect("spawn count recorded");
    assert_eq!(
        spawn_count.trim(),
        "2",
        "timeout test should still perform exactly one retry"
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn crashed_worker_retry_respawns_and_reuses_successor() {
    let temp = TempDir::new().expect("tempdir");
    let spawn_count_file = temp.path().join("spawn-count.txt");
    let pid_file = temp.path().join("pids.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "respawn-worker.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
pid_file="{pid_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
echo $$ >> "$pid_file"
if [ "$count" -eq 1 ]; then
  read -r _
  echo "first instance crashed" >&2
  exit 23
fi
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
done
"#,
            count_file = spawn_count_file.display(),
            pid_file = pid_file.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let outcome = manager
        .run_job("fake", WorkerRequest::new("pkg#crash", "echo hi"), None)
        .await
        .expect("job should transparently succeed after respawn");
    assert_eq!(outcome.exit_code, 0);

    let spawn_count = fs::read_to_string(&spawn_count_file).expect("spawn count recorded");
    assert_eq!(spawn_count.trim(), "2");

    let pid_contents = fs::read_to_string(&pid_file).expect("pid file written");
    let pid_lines = pid_contents
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>();
    assert_eq!(pid_lines.len(), 2, "expected crash to force respawn");
    assert_ne!(pid_lines[0], pid_lines[1], "expected different worker pids");

    manager.shutdown().await;
}

#[tokio::test]
async fn crash_twice_run_job_stops_after_second_attempt() {
    let temp = TempDir::new().expect("tempdir");
    let spawn_count_file = temp.path().join("spawn-count.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "retry-twice-crash-worker.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
read -r _
echo "instance $count crashed" >&2
exit 23
"#,
            count_file = spawn_count_file.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .run_job(
            "fake",
            WorkerRequest::new("pkg#retry-crash", "echo hi"),
            None,
        )
        .await
        .expect_err("job should fail after second crash");

    assert_crashed_job(&error, TestJobRef::new("fake", "pkg#retry-crash"));
    let spawn_count = fs::read_to_string(&spawn_count_file).expect("spawn count recorded");
    assert_eq!(
        spawn_count.trim(),
        "2",
        "expected retry limit of two attempts"
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn crash_during_shutdown_does_not_retry() {
    let temp = TempDir::new().expect("tempdir");
    let spawn_count_file = temp.path().join("spawn-count.txt");
    let request_received_file = temp.path().join("request-received.txt");
    let gate_file = temp.path().join("gate.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "shutdown-crash-no-retry-worker.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
read -r _
echo received > "{request_file}"
while [ ! -f "{gate_file}" ]; do
  sleep 0.01
done
exit 0
"#,
            count_file = spawn_count_file.display(),
            request_file = request_received_file.display(),
            gate_file = gate_file.display(),
        ),
    );
    let manager = Arc::new(manager_with_worker_timeout(
        TestWorkerRef::new("fake"),
        &worker_path,
        Duration::from_millis(50),
    ));
    let running_manager = Arc::clone(&manager);
    let job = tokio::spawn(async move {
        running_manager
            .run_job(
                "fake",
                WorkerRequest::new("pkg#shutdown-crash", "echo hi"),
                None,
            )
            .await
    });

    wait_for_startup_file(&request_received_file).await;
    manager.shutdown_immediate().await;
    fs::write(&gate_file, "release").expect("gate written");

    let error = tokio::time::timeout(Duration::from_secs(2), job)
        .await
        .expect("job join must not hang")
        .expect("job task joined")
        .expect_err("shutdown-killed in-flight job should report crashed");

    assert_crashed_job(&error, TestJobRef::new("fake", "pkg#shutdown-crash"));
    // The returned error must carry the killed worker's crash detail (the
    // signal/exit status gathered on the FIRST attempt). If the shutdown guard
    // were missing, the retry would run, `dispatch_message` would refuse work
    // while shutting down, and the surfaced error would be a bare
    // detail-less `Crashed` — so this detail assertion fails on regression.
    assert_crash_detail_contains(
        &error,
        &[
            "worker 'fake'",
            "pkg#shutdown-crash",
            "signal",
            "when luchta stopped it",
            &format!("command: sh -c {}", worker_path.display()),
        ],
    );
    let spawn_count = fs::read_to_string(&spawn_count_file).expect("spawn count recorded");
    assert_eq!(
        spawn_count.trim(),
        "1",
        "shutdown path must not retry after crash-style channel close"
    );
    assert!(
        manager.is_shutdown(),
        "manager should remain in shutdown state"
    );
}

#[tokio::test]
async fn task_failure_exit_code_does_not_retry() {
    let temp = TempDir::new().expect("tempdir");
    let spawn_count_file = temp.path().join("spawn-count.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "task-failure-no-retry-worker.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  printf '{{"type":"done","id":"%s","exitCode":5}}\n' "$id"
done
"#,
            count_file = spawn_count_file.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let outcome = manager
        .run_job("fake", WorkerRequest::new("pkg#exit-5", "echo hi"), None)
        .await
        .expect("nonzero exit code is successful protocol completion");

    assert_eq!(outcome.exit_code, 5);
    let spawn_count = fs::read_to_string(&spawn_count_file).expect("spawn count recorded");
    assert_eq!(spawn_count.trim(), "1", "task failure must not retry");

    manager.shutdown().await;
}

#[tokio::test]
async fn protocol_error_on_resolve_does_not_retry() {
    let temp = TempDir::new().expect("tempdir");
    let spawn_count_file = temp.path().join("spawn-count.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "protocol-no-retry-worker.sh",
        &format!(
            r#"#!/bin/sh
count_file="{count_file}"
count=0
if [ -f "$count_file" ]; then
  count=$(cat "$count_file")
fi
count=$((count + 1))
echo "$count" > "$count_file"
read -r line
id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
printf '{{"type":"done","id":"%s","exitCode":0}}\n' "$id"
while IFS= read -r _; do :; done
"#,
            count_file = spawn_count_file.display(),
        ),
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .resolve(
            "fake",
            luchta_worker::ResolveTask {
                id: "pkg#protocol-run".to_string(),
                name: "build".to_string(),
                command: String::new(),
                package: "pkg".to_string(),
                cwd: None,
                scripts: Vec::new(),
                inputs: Vec::new(),
                mode: luchta_worker::ResolveMode::Run,
            },
        )
        .await
        .expect_err("protocol mismatch should fail without retry");

    assert!(
        error.contains(
            "worker 'fake' protocol error for job 'pkg#protocol-run': unexpected 'done' response"
        ),
        "unexpected protocol display: {error}"
    );
    let spawn_count = fs::read_to_string(&spawn_count_file).expect("spawn count recorded");
    assert_eq!(spawn_count.trim(), "1", "protocol error must not retry");

    manager.shutdown().await;
}

// WorkerError::Spawn is not retried; current integration harness launches workers via
// `sh -c`, so missing/non-executable worker commands surface as worker crashes, not
// `WorkerError::Spawn`. Protocol no-retry is covered by
// `protocol_error_on_resolve_does_not_retry`.

#[tokio::test]
async fn crash_error_includes_exit_status_and_stderr_detail() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = write_worker_script(
        temp.path(),
        "crash-detail-worker.sh",
        r#"#!/bin/sh
read -r _
echo "worker error: io error: Resource temporarily unavailable (os error 11)" >&2
exit 19
"#,
    );
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let error = manager
        .run_job("fake", WorkerRequest::new("pkg#task", "echo hi"), None)
        .await
        .expect_err("job should fail with crash detail");

    assert_crash_detail_contains(
        &error,
        &[
            &format!("command: sh -c {}", worker_path.display()),
            "exited with code 19",
            "--- worker 'fake' stderr (last 1 lines) ---",
            "worker error: io error: Resource temporarily unavailable (os error 11)",
            "--- end worker 'fake' stderr ---",
        ],
    );
    assert!(
        !error.to_string().contains("when luchta stopped it"),
        "it exited by itself: {error}"
    );
    manager.shutdown().await;
}

#[tokio::test]
async fn wait_error_is_recorded_in_crash_info() {
    let mut crash_state = super::super::handle::WorkerCrashState::default();
    crash_state.set_wait_error(std::io::Error::other("wait blew up"));

    let crash_info = crash_state.crash_info("fake").expect("crash info present");
    assert!(crash_info.detail.contains("wait error: wait blew up"));
}

#[tokio::test]
async fn try_reuse_worker_keeps_respawned_successor_registered() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = echo_then_done_worker(temp.path(), "successor-worker.sh", None, 0);
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);

    let stale = manager
        .spawn_worker("fake", &manager.definitions["fake"])
        .await
        .expect("spawn stale handle");
    let successor = manager
        .spawn_worker("fake", &manager.definitions["fake"])
        .await
        .expect("spawn successor handle");

    {
        let mut workers = manager.workers.lock().await;
        workers.insert("fake".to_owned(), Arc::clone(&successor));
    }

    // Drive the PRODUCTION eviction helper with the now-stale handle: because the
    // registry entry is the successor (a different Arc instance), the instance
    // guard must leave it in place.
    evict_worker_handle(&manager.workers, &stale).await;

    let cached = {
        let workers = manager.workers.lock().await;
        workers
            .get("fake")
            .cloned()
            .expect("successor remains registered")
    };
    assert!(
        Arc::ptr_eq(&cached, &successor),
        "evict_worker_handle must not remove a respawned successor"
    );

    // Now evict the handle that IS the current registry entry: the guard matches,
    // so it is removed. This proves the helper isn't a no-op.
    evict_worker_handle(&manager.workers, &successor).await;
    assert!(
        manager.workers.lock().await.get("fake").is_none(),
        "evict_worker_handle must remove the currently-registered handle"
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn shutdown_is_idempotent() {
    let temp = TempDir::new().expect("tempdir");
    let worker_path = echo_then_done_worker(temp.path(), "idempotent-worker.sh", None, 0);
    let manager = manager_with_worker(TestWorkerRef::new("fake"), &worker_path);
    run_one_job(&manager).await.expect("job succeeds");

    // Calling shutdown twice must be safe and must not hang or panic.
    for _ in 0..2 {
        manager.shutdown().await;
    }
}

#[tokio::test]
async fn shutdown_kills_sleep_forever_worker_within_timeout() {
    let temp = TempDir::new().expect("tempdir");
    let pid_file = temp.path().join("pid.txt");
    let worker_path = write_worker_script(
        temp.path(),
        "sleep-forever.sh",
        &format!(
            r#"#!/bin/sh
echo $$ > "{pid}"
trap '' TERM INT
while IFS= read -r _; do
  while :; do
    sleep 60
  done
 done
"#,
            pid = pid_file.display(),
        ),
    );
    let manager = manager_with_worker_timeout(
        TestWorkerRef::new("fake"),
        &worker_path,
        Duration::from_millis(200),
    );

    let _ = manager.get_or_spawn("fake").await.expect("spawn worker");
    wait_for_startup_file(&pid_file).await;
    let start = Instant::now();
    manager.shutdown().await;
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(2),
        "shutdown took {elapsed:?}"
    );

    let pid = fs::read_to_string(&pid_file).expect("pid recorded");
    assert!(!process_exists(pid.trim().parse().expect("pid parse")).await);
}

/// Wait for the child to start instead of assuming spawning finishes in 50 ms.
pub(super) async fn wait_for_startup_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match fs::read_to_string(path) {
                Ok(contents) if !contents.trim().is_empty() => return,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => panic!("failed to read startup file {}: {error}", path.display()),
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("worker did not create startup file {}", path.display()));
}

fn manager_with_worker(worker: TestWorkerRef, worker_path: &Path) -> WorkerManager {
    manager_with_worker_timeout(worker, worker_path, Duration::from_secs(5))
}

fn manager_with_worker_timeout(
    worker: TestWorkerRef,
    worker_path: &Path,
    timeout: Duration,
) -> WorkerManager {
    let mut definitions = HashMap::new();
    definitions.insert(
        worker.name.to_owned(),
        WorkerDefinition {
            command: worker_path.display().to_string(),
            depends_on: Vec::new(),
            env: std::collections::BTreeMap::new(),
            cache: None,
        },
    );
    WorkerManager::with_shutdown_timeout(definitions, timeout)
}

/// Runs a single representative job against `manager` and returns its result.
async fn run_one_job(manager: &WorkerManager) -> Result<WorkerDonePayload, crate::WorkerError> {
    let job = TestJobRef::new("fake", "pkg#task");
    manager
        .run_job(job.worker, WorkerRequest::new(job.id, "echo hi"), None)
        .await
}

/// Writes a worker script that, for each request, optionally logs a line and
/// then reports `done` with `exit_code`. Shared by the happy-path and shutdown
/// idempotency tests to avoid duplicated script bodies.
fn echo_then_done_worker(
    dir: &Path,
    name: &str,
    log_line: Option<&str>,
    exit_code: i32,
) -> PathBuf {
    let log = match log_line {
        Some(line) => format!(
            "  printf '{{\"type\":\"log\",\"id\":\"%s\",\"stream\":\"stdout\",\"line\":\"{line}\"}}\\n' \"$id\"\n"
        ),
        None => String::new(),
    };
    let body = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s\n' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
{log}  printf '{{"type":"done","id":"%s","exitCode":{exit_code}}}\n' "$id"
done
"#
    );
    write_worker_script(dir, name, &body)
}

pub(super) fn write_worker_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).expect("worker script written");
    let mut permissions = fs::metadata(&path).expect("metadata").permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&path, permissions).expect("chmod");
    path
}

fn assert_crashed_job(error: &WorkerError, job: TestJobRef) {
    assert!(matches!(
        error,
        WorkerError::Crashed {
            worker,
            id,
            detail: _,
            detail_suffix: _,
        } if worker == job.worker && id == job.id
    ));
}

fn assert_crash_detail_contains(error: &WorkerError, expected_parts: &[&str]) {
    let WorkerError::Crashed { detail, .. } = error else {
        panic!("expected crashed worker error, got {error:?}");
    };
    let rendered = error.to_string();
    detail.as_deref().expect("crash detail present");
    for part in expected_parts {
        assert!(
            rendered.contains(part),
            "expected crashed display '{rendered}' to contain '{part}'"
        );
    }
}

async fn process_exists(pid: i32) -> bool {
    let status = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -0 {pid}"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    matches!(status, Ok(status) if status.success())
}
