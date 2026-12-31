"""Protocol worker for worker_interrupt_integration.rs.

Usage: interrupt_worker.py MODE STATE_DIR

A `run` starts a task process that lasts until STATE_DIR/release exists, then
creates STATE_DIR/started. Every process stays in the worker's process group.
A job whose id ends in `#fail` waits for `started` and then fails.

MODE says how the worker reacts to being stopped:
  cancel        stdin EOF kills the task; SIGTERM kills the worker
  drain         stdin EOF waits for the task; SIGTERM kills the worker
  ignore        stdin EOF waits for the task; SIGTERM is ignored, by the task too
  cleanup       stdin EOF waits for the task; SIGTERM logs more than a pipe
                holds, creates STATE_DIR/cleaned-up and exits
  slow-cleanup  finishes each run at once, but needs 1.5s after EOF or SIGTERM
                before it creates STATE_DIR/cleaned-up and exits
"""

import json
import os
import pathlib
import signal
import subprocess
import sys
import threading
import time

MODE = sys.argv[1]
STATE = pathlib.Path(sys.argv[2])
# Bounded, so that even a test that's killed outright can't leave it for long.
TASK = 'n=0; while [ ! -e "$1" ] && [ $n -lt 1200 ]; do sleep 0.1; n=$((n+1)); done'

output_lock = threading.Lock()
tasks = []
threads = []


def send(message):
    with output_lock:
        os.write(1, (json.dumps(message) + "\n").encode())


def run_task(job_id):
    task = subprocess.Popen(["sh", "-c", TASK, "task", str(STATE / "release")], stdin=subprocess.DEVNULL)
    tasks.append(task)
    (STATE / "started").touch()
    send({"type": "done", "id": job_id, "exitCode": 0 if task.wait() == 0 else 1})


def fail_once_started(job_id):
    while not (STATE / "started").exists():
        time.sleep(0.01)
    send({"type": "done", "id": job_id, "exitCode": 7})


def start_run(job_id):
    if MODE == "slow-cleanup":
        (STATE / "started").touch()
        send({"type": "done", "id": job_id, "exitCode": 0})
        return
    body = fail_once_started if job_id.endswith("#fail") else run_task
    thread = threading.Thread(target=body, args=(job_id,), daemon=True)
    thread.start()
    threads.append(thread)


def on_cleanup_signal(_signum, _frame):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    for _ in range(200):
        send({"type": "log", "id": "a#build", "stream": "stdout", "line": "x" * 1000})
    (STATE / "cleaned-up").touch()
    os._exit(0)


def slow_cleanup():
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    time.sleep(1.5)
    (STATE / "cleaned-up").touch()
    os._exit(0)


if MODE == "ignore":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.signal(signal.SIGINT, signal.SIG_IGN)
elif MODE == "cleanup":
    signal.signal(signal.SIGTERM, on_cleanup_signal)
elif MODE == "slow-cleanup":
    signal.signal(signal.SIGTERM, lambda *_: slow_cleanup())
else:
    signal.signal(signal.SIGINT, signal.SIG_DFL)

for line in sys.stdin:
    message = json.loads(line)
    if message["type"] == "resolveTask":
        send({"type": "resolved", "id": message["id"], "result": {"decision": "accept"}})
    elif message["type"] == "run":
        start_run(message["id"])

if MODE == "cancel":
    for task in tasks:
        task.kill()
elif MODE == "slow-cleanup":
    slow_cleanup()
for thread in threads:
    thread.join()
