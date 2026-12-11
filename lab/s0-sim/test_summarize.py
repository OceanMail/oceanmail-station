#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""summarize.py: a run with late_blocks > 0 is discarded (pre-RF gate SIM-5).

  python3 -m unittest -v lab/s0-sim/test_summarize.py
"""
import csv
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import summarize  # noqa: E402


def result(run_id, late, seed=1, airtime=10.0):
    r = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
         "arm": "c4-rust", "profile": "good", "workload": "small", "seed": seed, "drop_at": None,
         "mail_count": 5, "payload_bytes": 2048, "object_bytes": 2100, "completion": 1.0,
         "duplicates": 0, "total": {"airtime_total_s": airtime},
         "airtime_s_per_delivered_kb": airtime / 2.0}
    if late is not None:
        r["sim_final"] = {"late_blocks": late, "max_late_ms": 40.0 * late}
    return r


class SplitLate(unittest.TestCase):
    def test_late_run_is_discarded(self):
        on_time, late, old = result("a", 0), result("b", 3), result("c", None)
        kept, dropped = summarize.split_late([on_time, late, old])
        self.assertEqual([r["run_id"] for r in kept], ["a", "c"])
        self.assertEqual([r["run_id"] for r in dropped], ["b"])

    def test_no_discard_section_when_nothing_is_late(self):
        self.assertEqual(summarize.discarded_md([]), [])


class Main(unittest.TestCase):
    def run_summarize(self, results):
        with tempfile.TemporaryDirectory() as d:
            for r in results:
                with open(os.path.join(d, r["run_id"] + ".json"), "w") as f:
                    json.dump(r, f)
            out_csv = os.path.join(d, "out.csv")
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--csv", out_csv],
                               capture_output=True, text=True, check=True)
            rows = []
            if os.path.exists(out_csv):
                with open(out_csv, newline="") as f:
                    rows = list(csv.DictReader(f))
            return p.stdout, rows

    def test_output_drops_late_run_and_says_so(self):
        md, rows = self.run_summarize([result("ontime", 0, seed=1, airtime=10.0),
                                       result("late", 7, seed=2, airtime=99.0)])
        self.assertEqual([r["run_id"] for r in rows], ["ontime"])
        table = md.split("Discarded runs")[0]
        self.assertIn("| c4-rust | good | small | 1 | 100% | 5.0 |", table)
        self.assertNotIn("late", table)
        self.assertIn("Discarded runs: 1 run(s) fell behind real time", md)
        self.assertIn("| late | 7 | 280.0 |", md)

    def test_output_has_no_discard_note_when_all_on_time(self):
        md, rows = self.run_summarize([result("x", 0)])
        self.assertEqual(len(rows), 1)
        self.assertNotIn("Discarded runs", md)

    def test_all_runs_late(self):
        md, rows = self.run_summarize([result("l1", 1)])
        self.assertEqual(rows, [])
        self.assertIn("| l1 | 1 | 40.0 |", md)


if __name__ == "__main__":
    unittest.main()
