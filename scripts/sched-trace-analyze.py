#!/usr/bin/env python3
"""Summarise a Luchta scheduling trace.

Record one with `LUCHTA_SCHED_TRACE=/tmp/sched.jsonl luchta run test`, then:

    scripts/sched-trace-analyze.py /tmp/sched.jsonl
    scripts/sched-trace-analyze.py --json /tmp/sched.jsonl
    scripts/sched-trace-analyze.py --local-trace /tmp/units.jsonl /tmp/sched.jsonl

The file is appended to, so a watch session or repeated runs produce several
runs; each `run_start` begins a new one and is reported separately.

Shared-budget metrics (from the Luchta trace):
  wall_s                     run_start to run_end (or the last event)
  idle_while_queued_s        elapsed seconds during which at least one
                             acquisition was queued at the semaphore and the
                             free weight was at least the oldest queued
                             acquisition's weight
  queued_s                   elapsed seconds with at least one acquisition queued
  free_weight_s_while_queued free weight integrated over time while anything
                             was queued (weight x seconds, not elapsed time)
  gate_held_s                elapsed seconds with at least one subtask
                             acquisition held by the memory-pressure gate
  peak_in_use_weight         highest weight held at once
  subtask and acquisition counts, worker frame and byte totals

Local-queue metrics (optional `--local-trace`, e.g. the app's
LUCHTA_TEST_TRACE): JSON lines with `t` (seconds), `ev` (`unit_eligible`,
`unit_started`, `unit_finished`), `unit` (id), `weight`, `capacity` (the local
budget) and optional `scope` (one local queue per scope, e.g. per worker
process). The same idle/queued/peak definitions are applied per scope against
`capacity`; seconds are summed over scopes and peaks are the per-scope maximum.

Only the Python standard library is used.
"""

import argparse
import json
import sys
from collections import OrderedDict


def read_events(path):
    events = []
    with open(path, encoding="utf-8") as handle:
        for number, line in enumerate(handle, 1):
            line = line.strip()
            if not line:
                continue
            try:
                events.append(json.loads(line))
            except json.JSONDecodeError as err:
                raise SystemExit(f"{path}:{number}: invalid JSON: {err}")
    return events


def split_runs(events):
    runs = []
    for event in events:
        if event.get("ev") == "run_start" or not runs:
            runs.append([])
        runs[-1].append(event)
    return runs


class QueueClock:
    """Integrates queued/idle time for one budget as events arrive in order."""

    def __init__(self, capacity):
        self.capacity = capacity
        self.queue = OrderedDict()
        self.held = {}
        self.in_use = 0
        self.peak = 0
        self.last_t = None
        self.queued_s = 0.0
        self.idle_s = 0.0
        self.free_weight_s = 0.0

    def advance(self, t):
        if self.last_t is not None and t > self.last_t and self.queue:
            dt = t - self.last_t
            free = max(self.capacity - self.in_use, 0)
            oldest = next(iter(self.queue.values()))
            self.queued_s += dt
            self.free_weight_s += free * dt
            if free >= oldest:
                self.idle_s += dt
        if self.last_t is None or t > self.last_t:
            self.last_t = t

    def request(self, ident, weight):
        self.queue[ident] = weight

    def grant(self, ident, weight):
        self.queue.pop(ident, None)
        self.held[ident] = weight
        self.in_use += weight
        self.peak = max(self.peak, self.in_use)

    def cancel(self, ident):
        self.queue.pop(ident, None)

    def release(self, ident):
        self.in_use -= self.held.pop(ident, 0)


def analyze_run(events):
    events = sorted(events, key=lambda event: event.get("t", 0.0))
    start = events[0]
    max_weight = start.get("max_weight", 0)
    clock = QueueClock(max_weight)
    gate_open = set()
    gate_held_s = 0.0
    last_t = None
    summary = {
        "max_weight": max_weight,
        "complete": any(event.get("ev") == "run_end" for event in events),
        "task_acquisitions": 0,
        "subtask_acquisitions": 0,
        "cancelled_acquisitions": 0,
        "tasks": set(),
        "subtasks_announced": 0,
        "subtasks_dispatched": 0,
        "zero_weight_subtasks": 0,
        "gate_waits": 0,
        "gate_waits_ended_idle": 0,
        "io": {
            "to_worker_frames": 0,
            "to_worker_bytes": 0,
            "from_worker_frames": 0,
            "from_worker_bytes": 0,
        },
    }
    for event in events:
        t = event.get("t", 0.0)
        if last_t is not None and gate_open and t > last_t:
            gate_held_s += t - last_t
        last_t = t if last_t is None else max(last_t, t)
        clock.advance(t)
        apply_event(event, clock, gate_open, summary)

    summary["tasks"] = len(summary["tasks"])
    summary["wall_s"] = round(last_t - start.get("t", 0.0), 6)
    summary["idle_while_queued_s"] = round(clock.idle_s, 6)
    summary["queued_s"] = round(clock.queued_s, 6)
    summary["free_weight_s_while_queued"] = round(clock.free_weight_s, 6)
    summary["gate_held_s"] = round(gate_held_s, 6)
    summary["peak_in_use_weight"] = clock.peak
    return summary


def apply_event(event, clock, gate_open, summary):
    ev = event.get("ev")
    if ev == "acquire_requested":
        clock.request(event["acq"], event.get("weight", 0))
        summary["tasks"].add(event.get("task"))
    elif ev == "acquire_granted":
        clock.grant(event["acq"], event.get("weight", 0))
        kind = "subtask_acquisitions" if event.get("kind") == "subtask" else "task_acquisitions"
        summary[kind] += 1
    elif ev == "acquire_cancelled":
        clock.cancel(event["acq"])
        summary["cancelled_acquisitions"] += 1
    elif ev == "released":
        clock.release(event["acq"])
    elif ev == "subtasks_announced":
        summary["subtasks_announced"] += event.get("count", 0)
    elif ev == "subtask_dispatched":
        summary["subtasks_dispatched"] += 1
        if event.get("weight", 0) == 0:
            summary["zero_weight_subtasks"] += 1
    elif ev == "gate_wait_start":
        gate_open.add((event.get("task"), event.get("attempt")))
        summary["gate_waits"] += 1
    elif ev == "gate_wait_end":
        gate_open.discard((event.get("task"), event.get("attempt")))
        if event.get("reason") == "idle":
            summary["gate_waits_ended_idle"] += 1
    elif ev == "io_totals":
        for name in summary["io"]:
            summary["io"][name] += event.get(name, 0)


def analyze_local(events):
    scopes = OrderedDict()
    for event in sorted(events, key=lambda event: event.get("t", 0.0)):
        scope = event.get("scope", "")
        clock = scopes.get(scope)
        if clock is None:
            clock = scopes[scope] = QueueClock(event.get("capacity", 0))
            clock.first_t = event.get("t", 0.0)
            clock.units = 0
        t = event.get("t", 0.0)
        clock.advance(t)
        if "capacity" in event:
            clock.capacity = event["capacity"]
        unit, weight, ev = event.get("unit"), event.get("weight", 0), event.get("ev")
        if ev == "unit_eligible":
            clock.request(unit, weight)
            clock.units += 1
        elif ev == "unit_started":
            clock.grant(unit, weight)
        elif ev == "unit_finished":
            clock.release(unit)
    clocks = list(scopes.values())
    return {
        "scopes": len(clocks),
        "units": sum(clock.units for clock in clocks),
        "wall_s": round(
            max((c.last_t for c in clocks), default=0.0)
            - min((c.first_t for c in clocks), default=0.0),
            6,
        ),
        "idle_while_queued_s": round(sum(clock.idle_s for clock in clocks), 6),
        "queued_s": round(sum(clock.queued_s for clock in clocks), 6),
        "free_weight_s_while_queued": round(sum(clock.free_weight_s for clock in clocks), 6),
        "peak_in_use_weight": max((clock.peak for clock in clocks), default=0),
    }


def render_text(runs, local):
    lines = []
    for index, run in enumerate(runs, 1):
        status = "" if run["complete"] else " (no run_end: trace cut short)"
        io = run["io"]
        lines += [
            f"run {index}: max_weight {run['max_weight']}{status}",
            "  shared budget (Luchta semaphore)",
            f"    wall time                       {run['wall_s']:.3f} s",
            f"    idle while queued               {run['idle_while_queued_s']:.3f} s"
            "   (queued and free weight >= oldest queued weight)",
            f"    queued                          {run['queued_s']:.3f} s",
            f"    free weight x s while queued    {run['free_weight_s_while_queued']:.3f}"
            " weight*s",
            f"    held by pressure gate           {run['gate_held_s']:.3f} s"
            f"   ({run['gate_waits']} waits, {run['gate_waits_ended_idle']} via idle exception)",
            f"    peak in-use weight              {run['peak_in_use_weight']}"
            f" / {run['max_weight']}",
            f"    tasks                           {run['tasks']}",
            f"    task acquisitions               {run['task_acquisitions']}",
            f"    subtasks announced              {run['subtasks_announced']}",
            f"    subtasks dispatched             {run['subtasks_dispatched']}"
            f"   ({run['zero_weight_subtasks']} weight 0)",
            f"    subtask acquisitions            {run['subtask_acquisitions']}",
            f"    cancelled acquisitions          {run['cancelled_acquisitions']}",
            f"    frames to / from workers        {io['to_worker_frames']}"
            f" / {io['from_worker_frames']}",
            f"    bytes to / from workers         {io['to_worker_bytes']}"
            f" / {io['from_worker_bytes']}",
        ]
    if local is not None:
        lines += [
            "local queue (worker trace)",
            f"    wall time                       {local['wall_s']:.3f} s",
            f"    idle while queued               {local['idle_while_queued_s']:.3f} s",
            f"    queued                          {local['queued_s']:.3f} s",
            f"    free weight x s while queued    {local['free_weight_s_while_queued']:.3f}"
            " weight*s",
            f"    peak in-use weight              {local['peak_in_use_weight']}",
            f"    units / scopes                  {local['units']} / {local['scopes']}",
        ]
    return "\n".join(lines)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("trace", help="LUCHTA_SCHED_TRACE output (JSON lines)")
    parser.add_argument("--local-trace", help="worker-local queue trace (JSON lines)")
    parser.add_argument("--json", action="store_true", help="print JSON instead of text")
    args = parser.parse_args(argv)

    runs = [analyze_run(run) for run in split_runs(read_events(args.trace))]
    if not runs:
        raise SystemExit(f"{args.trace}: no events")
    local = analyze_local(read_events(args.local_trace)) if args.local_trace else None
    if args.json:
        json.dump({"runs": runs, "local": local}, sys.stdout, indent=2)
        sys.stdout.write("\n")
    else:
        print(render_text(runs, local))


if __name__ == "__main__":
    main()
