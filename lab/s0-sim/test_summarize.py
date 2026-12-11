#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""summarize.py: arm results and calling/contention results side by side
(station #184). No Mercury, no simulator: fixture JSON only."""
import io
import json
import os
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import summarize  # noqa: E402

ARM = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": "c4-good-small-s1",
       "arm": "C4-OCP-0.2", "profile": "good", "workload": "small", "seed": 1, "drop_at": None,
       "mail_count": 5, "payload_bytes": 10240, "object_bytes": 4096, "completion": 1.0, "duplicates": 0,
       "total": {"airtime_total_s": 40.0}, "occupancy_s": 50.0, "airtime_s_per_delivered_kb": 4.0,
       "occupancy_s_per_delivered_kb": 5.0, "tnc_up_per_object": 1.1, "tnc_bytes_up_total": 4500,
       "delivered_payload_bytes": 10240, "hop_results": [{"attempts": [{"rc": 0}]}],
       "sim_final": {"late_blocks": 0}}
COST = {"schema": "oceanmail-s0-calls-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "scenario": "call-cost", "run_id": "callcost-poor-snr-3-n3-s1", "profile": "poor",
        "profile_def": {"preset": "x", "target_inburst_snr3k_db": -3, "snr_overridden": True}, "seed": 1,
        "calls_made": 3, "calls_connected": 2, "miss_rate": 0.3333, "connect_s_median": 12.5,
        "connect_s_p90": 14.0, "caller_airtime_s_per_connected_call_median": 6.2,
        "shore_airtime_s_per_connected_call_median": 3.1, "caller_airtime_s_per_missed_call_median": 20.0,
        "half_open_calls": 1, "late_blocks": 0}
CONT = {"schema": "oceanmail-s0-calls-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "scenario": "contention", "run_id": "contention-good-b4-hidden-bo30-s1", "profile": "good",
        "profile_def": {"preset": "x", "target_inburst_snr3k_db": 20, "snr_overridden": False}, "seed": 1,
        "boats": 4, "hidden_boats": True, "window_s": 300, "backoff_s": 30,
        "completed_sessions_in_window": 3, "sessions_completed_after_window": 1,
        "time_to_first_connect_s": 15.2, "time_to_all_completed_s": None, "call_attempts_total": 7,
        "airtime_total_s": 210.5, "wasted_airtime_s": 60.25, "late_blocks": 2}


class Summarize(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, obj):
        with open(os.path.join(self.tmp, name), "w") as f:
            json.dump(obj, f)

    def run_main(self, *extra):
        out, err = io.StringIO(), io.StringIO()
        argv = sys.argv
        sys.argv = ["summarize.py", self.tmp] + list(extra)
        try:
            with redirect_stdout(out), redirect_stderr(err):
                summarize.main()
        finally:
            sys.argv = argv
        return out.getvalue(), err.getvalue()

    def test_arm_output_is_unchanged_by_calls_results(self):
        self.put("a.json", ARM)
        alone, _ = self.run_main()
        self.put("cc.json", COST)
        self.put("ct.json", CONT)
        both, err = self.run_main()
        self.assertTrue(both.startswith(alone.rstrip("\n")))
        self.assertEqual(err, "")

    def test_both_calls_schemas_get_their_own_tables(self):
        self.put("a.json", ARM)
        self.put("cc.json", COST)
        self.put("ct.json", CONT)
        md, _ = self.run_main()
        self.assertTrue(md.startswith("**SIMULATOR RESULTS (S0, no radio). Not on-air evidence.**"))
        self.assertIn("| C4-OCP-0.2 | good | small | 1 | 100% |", md)
        self.assertIn("Connect-call cost", md)
        self.assertIn("| poor | -3.0 (set) | 1 | 3 | 2 | 33% | 12.5 | 14.0 | 6.2 | 3.1 | 20.0 | 1 | 0 |", md)
        self.assertIn("Window contention", md)
        self.assertIn("| good | 4 | no | 30 | 300 | 1 | 3 of 4 | 1 | 15.2 | – | 7 | 210.5 | 60.2 | 2 |", md)

    def test_calls_only_directory_needs_no_arm_results(self):
        self.put("cc.json", COST)
        csv_path = os.path.join(self.tmp, "out.csv")
        md, _ = self.run_main("--csv", csv_path)
        self.assertIn("Connect-call cost", md)
        self.assertNotIn("Window contention", md)
        self.assertFalse(os.path.exists(csv_path))

    def test_unknown_schema_is_skipped_with_one_line(self):
        self.put("a.json", ARM)
        self.put("odd.json", {"schema": "something-else-1"})
        md, err = self.run_main()
        self.assertNotIn("something-else", md)
        self.assertEqual(err.count("\n"), 1)
        self.assertIn("odd.json", err)
        self.assertIn("something-else-1", err)


if __name__ == "__main__":
    unittest.main()
