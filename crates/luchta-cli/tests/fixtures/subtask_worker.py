#!/usr/bin/env python3
"""Resident fixture worker for the worker-subtask end-to-end tests.

Usage: subtask_worker.py STATE_DIR

STATE_DIR/plan.json maps run ids (`pkg#task`) to a behaviour object; ids
without an entry just log `start` and send `done 0`. Keys of a behaviour:

- `wait_event`: event line prefix (see below) to wait for before doing
  anything else. Every `*_event`/`held_until`/`hold_until`/
  `fallback_after` value is matched as a line prefix.
- `held_until`: log `held`, send `runHeld`, wait for this event, log `ready`,
  send `runReady`, and log `resumed` once `resumeRun` arrives. The run fails
  if it wasn't offered subtask protocol version 2 or later.
- `subtasks`: list of `[key, weight]` to announce with `spawnSubtasks` when the
  run offers subtask protocol version 1 or later (`"subtasks": 1`). Without
  an offer the worker takes its fallback path: it logs `fallback` and runs the
  units itself.
- `spawn_version`: the `version` to put in `spawnSubtasks` (default 1). The
  string `"missing"` leaves the field out; `null` sends `"version":null`.
- `hold_first_run`: on the first `run` of this id, log `holding` and wait for
  the worker to be killed; a retried run proceeds normally.
- `hold_until`: event line that must appear before any granted subtask
  settles. Grants are collected while waiting.
- `fail_key`: this key's unit "fails"; it still settles, and `done` exits 1.
- `unsettled_key`: never send `subtaskDone` for this key, then `done 0`.
- `teardown_barrier`: after every key settled, log `teardown-waiting` and
  wait for STATE_DIR/<name> to exist, then log `teardown-released` and send
  `done`. If it never appears the run fails with `done 1`.
- `fallback_after`: in fallback mode, wait for this event first.
- `fallback_watch`: in fallback mode, then watch this many seconds for the
  `fallback_watch_event` line and log `saw <event>` if it shows up.

Every received `run` request is appended verbatim to STATE_DIR/runs.log.
Progress is appended to STATE_DIR/events.log as `<id> <event>` lines in the
order things happen, which the tests read back. Waits give up after
WAIT_LIMIT seconds and fail the run, so a broken engine fails the test
instead of hanging it.
"""

import json
import os
import queue
import sys
import threading
import time

WAIT_LIMIT = 60.0
POLL = 0.02

STATE_DIR = sys.argv[1]
OUT_LOCK = threading.Lock()
LOG_LOCK = threading.Lock()
# Engine-to-worker frames for each running job: `runSubtask` and `resumeRun`.
GRANTS = {}
GRANTS_LOCK = threading.Lock()


def send(frame):
    line = json.dumps(frame, separators=(",", ":")) + "\n"
    with OUT_LOCK:
        sys.stdout.write(line)
        sys.stdout.flush()


def append(name, line):
    with LOG_LOCK:
        with open(os.path.join(STATE_DIR, name), "a", encoding="utf-8") as out:
            out.write(line + "\n")


def event(job_id, what):
    append("events.log", f"{job_id} {what}")


def events():
    try:
        with open(os.path.join(STATE_DIR, "events.log"), encoding="utf-8") as src:
            return [line.rstrip("\n") for line in src]
    except FileNotFoundError:
        return []


def wait_until(check, limit=WAIT_LIMIT):
    deadline = time.monotonic() + limit
    while time.monotonic() < deadline:
        if check():
            return True
        time.sleep(POLL)
    return False


def wait_event(prefix, limit=WAIT_LIMIT):
    return wait_until(lambda: any(line.startswith(prefix) for line in events()), limit)


def plan_for(job_id):
    try:
        with open(os.path.join(STATE_DIR, "plan.json"), encoding="utf-8") as src:
            return json.load(src).get(job_id, {})
    except FileNotFoundError:
        return {}


def runs_of(job_id):
    # Under LOG_LOCK so a concurrent append can't leave a half-written line.
    with LOG_LOCK:
        try:
            with open(os.path.join(STATE_DIR, "runs.log"), encoding="utf-8") as src:
                return [line for line in src if json.loads(line).get("id") == job_id]
        except FileNotFoundError:
            return []


def finish(job_id, code):
    event(job_id, f"done {code}")
    send({"type": "done", "id": job_id, "exitCode": code})


def run_job(request):
    job_id = request["id"]
    version = request.get("subtasks")
    offered = isinstance(version, int) and not isinstance(version, bool) and version >= 1
    plan = plan_for(job_id)
    event(job_id, f"start offered={str(offered).lower()}")

    if plan.get("hold_first_run") and len(runs_of(job_id)) == 1:
        event(job_id, "holding")
        time.sleep(WAIT_LIMIT)
        event(job_id, "timeout holding the first run")
        finish(job_id, 1)
        return

    if "wait_event" in plan and not wait_event(plan["wait_event"]):
        event(job_id, f"timeout waiting for {plan['wait_event']}")
        finish(job_id, 1)
        return

    if "held_until" in plan and not hold(job_id, plan["held_until"], offered and version >= 2):
        finish(job_id, 1)
        return

    units = plan.get("subtasks")
    if not units:
        finish(job_id, 0)
        return
    if offered:
        run_subtasks(job_id, plan, units)
    else:
        run_fallback(job_id, plan, units)


def hold(job_id, until, offered):
    """Hold the run until the event `until`, then get its weight back. False
    when a step went wrong, which fails the run."""
    if not offered:
        event(job_id, "hold not offered")
        return False
    # Logged before sending, so a run the engine admits on the released weight
    # always starts after this line.
    event(job_id, "held")
    send({"type": "runHeld", "id": job_id})
    if not wait_event(until):
        event(job_id, f"timeout waiting for {until}")
        return False
    event(job_id, "ready")
    send({"type": "runReady", "id": job_id})
    try:
        frame = GRANTS[job_id].get(timeout=WAIT_LIMIT)
    except queue.Empty:
        event(job_id, "timeout waiting for resumeRun")
        return False
    if frame["type"] != "resumeRun":
        event(job_id, f"unexpected {frame['type']} while held")
        return False
    event(job_id, "resumed")
    return True


def run_subtasks(job_id, plan, units):
    grants = GRANTS[job_id]
    frame = {"type": "spawnSubtasks", "id": job_id}
    version = plan.get("spawn_version", 1)
    if version != "missing":
        frame["version"] = version
    frame["subtasks"] = [{"key": key, "weight": weight} for key, weight in units]
    # Logged before sending: the engine may kill the worker as soon as it
    # reads a bad spawn, before an event written afterwards reaches the log.
    event(job_id, "spawning")
    send(frame)
    event(job_id, "spawned")

    if "hold_until" in plan:
        if not wait_event(plan["hold_until"]):
            event(job_id, f"timeout waiting for {plan['hold_until']}")
            finish(job_id, 1)
            return
        event(job_id, f"saw {plan['hold_until']}")

    failed = False
    for _ in units:
        try:
            grant = grants.get(timeout=WAIT_LIMIT)
        except queue.Empty:
            event(job_id, "timeout waiting for a grant")
            finish(job_id, 1)
            return
        key = grant["key"]
        event(job_id, f"grant {key} {grant['weight']}")
        if key == plan.get("unsettled_key"):
            continue
        if key == plan.get("fail_key"):
            failed = True
        send({"type": "subtaskDone", "id": job_id, "key": key, "grant": grant["grant"]})
        event(job_id, f"settled {key}")

    if not teardown(job_id, plan):
        failed = True
    finish(job_id, 1 if failed else 0)


def run_fallback(job_id, plan, units):
    event(job_id, "fallback")
    after = plan.get("fallback_after")
    if after and not wait_event(after):
        event(job_id, f"timeout waiting for {after}")
        finish(job_id, 1)
        return
    watch = plan.get("fallback_watch_event")
    if watch and wait_event(watch, plan.get("fallback_watch", 0)):
        event(job_id, f"saw {watch}")
    failed = any(key == plan.get("fail_key") for key, _ in units)
    if not teardown(job_id, plan):
        failed = True
    finish(job_id, 1 if failed else 0)


def teardown(job_id, plan):
    """Wait for the plan's teardown barrier, if any. False when it timed out,
    which fails the run."""
    barrier = plan.get("teardown_barrier")
    if not barrier:
        return True
    event(job_id, "teardown-waiting")
    if not wait_until(lambda: os.path.exists(os.path.join(STATE_DIR, barrier))):
        event(job_id, "timeout waiting for teardown barrier")
        return False
    event(job_id, "teardown-released")
    return True


def main():
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        message = json.loads(line)
        kind = message.get("type")
        job_id = message.get("id")
        if kind == "resolveTask":
            send({"type": "resolved", "id": job_id, "result": {"decision": "accept"}})
        elif kind == "run":
            append("runs.log", line)
            with GRANTS_LOCK:
                GRANTS[job_id] = queue.Queue()
            threading.Thread(target=run_job, args=(message,), daemon=True).start()
        elif kind in ("runSubtask", "resumeRun"):
            with GRANTS_LOCK:
                grants = GRANTS.get(job_id)
            if grants is None:
                event(job_id, f"{kind} for unknown job")
            else:
                grants.put(message)
        else:
            event(job_id, f"unexpected frame {kind}")


if __name__ == "__main__":
    main()
