#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for annotate.py (station #357). No Mercury needed."""
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import annotate  # noqa: E402


def arm(run_id, seed=1, late=0, completion=1.0, **kw):
    r = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
         "arm": "C4-OCP-0.2", "profile": "good", "workload": "small", "seed": seed, "drop_at": None,
         "completion": completion, "total": {"airtime_total_s": 123.4},
         "airtime_s_per_delivered_kb": 4.56, "sim_final": {"late_blocks": late}}
    r.update(kw)
    return r


class Annotate(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, obj):
        with open(os.path.join(self.tmp, name), "w") as f:
            json.dump(obj, f) if not isinstance(obj, str) else f.write(obj)

    def run_main(self, *extra):
        out, err = io.StringIO(), io.StringIO()
        argv = sys.argv
        sys.argv = ["annotate.py", self.tmp, "--job", "smoke"] + list(extra)
        try:
            with redirect_stdout(out), redirect_stderr(err):
                self.assertEqual(annotate.main(), 0)
        finally:
            sys.argv = argv
        return out.getvalue().splitlines(), err.getvalue()

    def test_one_notice_per_row_titled_by_scenario_and_seed(self):
        self.put("a.json", arm("c4-good-small-s1"))
        self.put("b.json", arm("c4-good-attach-s2-drop50-bo900", seed=2, workload="attach",
                               drop_at=0.5, blackout_s=900, completion=0.5, late=3))
        lines, _ = self.run_main()
        self.assertEqual(len(lines), 2)
        self.assertTrue(lines[0].startswith("::notice title=s0 smoke C4-OCP-0.2 good/attach drop50%25 bo900 s2::"), lines[0])
        self.assertIn("completion 50%", lines[0])
        self.assertIn("late_blocks 3 (discarded, SIM-5)", lines[0])
        self.assertIn("airtime 123.4 s", lines[1])
        self.assertIn("4.56 s/delivered KB", lines[1])
        self.assertIn("late_blocks 0;", lines[1])
        self.assertIn("run c4-good-small-s1", lines[1])

    def test_calls_rows(self):
        self.put("cc.json", {"schema": "oceanmail-s0-calls-1", "scenario": "call-cost", "run_id": "cc1",
                             "profile": "poor", "profile_def": {"target_inburst_snr3k_db": -6}, "seed": 3,
                             "calls_made": 30, "calls_connected": 27, "miss_rate": 0.1,
                             "connect_s_median": 12.0, "late_blocks": 0})
        self.put("ct.json", {"schema": "oceanmail-s0-calls-1", "scenario": "contention", "run_id": "ct1",
                             "profile": "good", "seed": 1, "boats": 4, "hidden_boats": True, "backoff_s": 30,
                             "completed_sessions_in_window": 3, "airtime_total_s": 900.0,
                             "wasted_airtime_s": 80.0, "late_blocks": 0})
        lines, _ = self.run_main()
        text = "\n".join(lines)
        self.assertIn("title=s0 smoke call-cost poor snr-6 s3::connected 27 of 30; miss 10%", text)
        self.assertIn("title=s0 smoke contention b4 hidden bo30 s1::completed 3 of 4 in window", text)

    def test_preempt_rows(self):
        # station #690: the radio claim arm
        self.put("p.json", {"schema": "oceanmail-s0-preempt-1", "scenario": "preempt", "run_id": "p1",
                            "profile": "poor", "max_version": "0.3", "seed": 2, "end": "Preempted",
                            "phase": "custody", "claim_to_disconnected_s": 81.44,
                            "mercury_buffer_at_claim": 16671,
                            "resume": "not needed: the preempted session delivered the item whole",
                            "deliveries": 1, "late_blocks": 2})
        lines, _ = self.run_main()
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].startswith("::notice title=s0 smoke preempt poor v0.3 s2::"), lines[0])
        self.assertIn("end Preempted in custody; claim to DISCONNECTED 81.4 s; Mercury buffer at claim 16671 B", lines[0])
        self.assertIn("deliveries 1; late_blocks 2 (discarded, SIM-5); run p1", lines[0])

    def test_past_the_cap_a_summary_row_names_the_rest(self):
        for i in range(14):
            self.put("r%02d.json" % i, arm("run-%02d" % i, seed=i + 1, late=1 if i == 13 else 0))
        lines, _ = self.run_main("--max", "10")
        self.assertEqual(len(lines), 10)
        last = lines[-1]
        self.assertTrue(last.startswith("::notice title=s0 smoke summary::5 more rows not annotated"), last)
        for i in range(9, 14):
            self.assertIn("run-%02d" % i, last)
        self.assertIn("late_blocks total 1 in 1 runs", last)

    def test_long_summary_is_clipped_and_counts_what_it_leaves_out(self):
        for i in range(200):
            self.put("r%03d.json" % i, arm("c4-good-small-uuxcomp-like-h1-s%03d-long-id" % i, seed=i))
        lines, _ = self.run_main()
        last = lines[-1].split("::", 2)[2]
        self.assertLessEqual(len(last), annotate.MESSAGE_MAX + 20)
        self.assertIn("more (see summarize.py output)", last)

    def test_other_schemas_and_bad_json_are_skipped_and_empty_says_so(self):
        self.put("cmp4.json", {"schema": "oceanmail-s0-cmp4-1"})
        self.put("bad.json", "{not json")
        lines, err = self.run_main()
        self.assertEqual(lines, ["::notice title=s0 smoke::no S0 result rows found (the run wrote no result file)"])
        self.assertIn("bad.json", err)

    def test_escaping(self):
        self.assertEqual(annotate.esc_data("a%b\nc"), "a%25b%0Ac")
        self.assertEqual(annotate.esc_prop("a:b,c"), "a%3Ab%2Cc")


if __name__ == "__main__":
    unittest.main()
