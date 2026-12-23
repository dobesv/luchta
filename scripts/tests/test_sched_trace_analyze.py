#!/usr/bin/env python3
"""Checks for sched-trace-analyze.py: python3 -m unittest discover -s scripts/tests."""
import importlib.util
import io
import json
from contextlib import redirect_stdout
from pathlib import Path
import sys
import unittest


SCRIPTS = Path(__file__).resolve().parents[1]
FIXTURES = Path(__file__).resolve().parent / "fixtures"
SAMPLE = FIXTURES / "sched-trace-sample.jsonl"
LOCAL_SAMPLE = FIXTURES / "local-trace-sample.jsonl"

sys.dont_write_bytecode = True
_spec = importlib.util.spec_from_file_location("sched_trace_analyze", SCRIPTS / "sched-trace-analyze.py")
ANALYZE = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ANALYZE)


def run_json(*args):
    out = io.StringIO()
    with redirect_stdout(out):
        ANALYZE.main(["--json", *map(str, args)])
    return json.loads(out.getvalue())


class SampleTraceTests(unittest.TestCase):
    def test_sample_trace_produces_every_metric(self):
        report = run_json(SAMPLE)
        self.assertIsNone(report["local"])
        first, second = report["runs"]
        self.assertEqual(first["max_weight"], 4)
        self.assertTrue(first["complete"])
        self.assertAlmostEqual(first["wall_s"], 3.2)
        # 1.0-1.2 (weight 1 free, oldest queued weight 1) and 2.0-2.1 (2 free, needs 2).
        self.assertAlmostEqual(first["idle_while_queued_s"], 0.3)
        self.assertAlmostEqual(first["queued_s"], 1.6)
        self.assertAlmostEqual(first["free_weight_s_while_queued"], 0.8)
        self.assertAlmostEqual(first["gate_held_s"], 0.4)
        self.assertEqual(first["peak_in_use_weight"], 4)
        self.assertEqual(first["tasks"], 2)
        self.assertEqual(first["task_acquisitions"], 2)
        self.assertEqual(first["subtasks_announced"], 5)
        self.assertEqual(first["subtasks_dispatched"], 5)
        self.assertEqual(first["zero_weight_subtasks"], 1)
        self.assertEqual(first["subtask_acquisitions"], 4)
        self.assertEqual(first["gate_waits"], 1)
        self.assertEqual(
            first["io"],
            {"to_worker_frames": 8, "to_worker_bytes": 1200,
             "from_worker_frames": 20, "from_worker_bytes": 3400},
        )
        self.assertEqual(second["max_weight"], 2)
        self.assertEqual(second["cancelled_acquisitions"], 1)
        self.assertAlmostEqual(second["queued_s"], 0.3)
        self.assertAlmostEqual(second["idle_while_queued_s"], 0.0)

    def test_local_trace_metrics_are_reported_separately(self):
        local = run_json("--local-trace", LOCAL_SAMPLE, SAMPLE)["local"]
        self.assertEqual(local["scopes"], 1)
        self.assertEqual(local["units"], 2)
        self.assertAlmostEqual(local["wall_s"], 1.5)
        self.assertAlmostEqual(local["queued_s"], 0.5)
        self.assertAlmostEqual(local["idle_while_queued_s"], 0.0)
        self.assertAlmostEqual(local["free_weight_s_while_queued"], 0.5)
        self.assertEqual(local["peak_in_use_weight"], 2)

    def test_text_report_labels_both_budgets(self):
        out = io.StringIO()
        with redirect_stdout(out):
            ANALYZE.main(["--local-trace", str(LOCAL_SAMPLE), str(SAMPLE)])
        text = out.getvalue()
        for label in ("run 1: max_weight 4", "run 2: max_weight 2", "shared budget",
                      "idle while queued", "free weight x s while queued", "peak in-use weight",
                      "subtasks dispatched", "bytes to / from workers", "local queue"):
            self.assertIn(label, text)

    def test_truncated_run_uses_last_event(self):
        events = [json.loads(line) for line in SAMPLE.read_text().splitlines()][:15]
        summary = ANALYZE.analyze_run(events)
        self.assertFalse(summary["complete"])
        self.assertAlmostEqual(summary["wall_s"], 1.0)


if __name__ == "__main__":
    unittest.main()
