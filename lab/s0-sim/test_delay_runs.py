#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Added one-way delay runs (station #326, gate OCP-5): arm_c4.guard_timeouts
on Rust session-summary lines, the --one-way-delay-s argument check, and how
summarize.py shows a delay run. No Mercury needed. SIMULATOR only.

  python3 -m unittest -v lab/s0-sim/test_delay_runs.py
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
import arm_c4  # noqa: E402

# Lines as src/bin/oceanmail-ocp.rs writes them (session summaries).
SEND_GUARD = ("[ocp-rs send 12:00:01] guard timeout in phase want: version Some((0, 2)) custody 0/1 "
              "item_bytes=0 progress_rx=0 | peer_offer=0 want=0 declined=0 pulled_custody=0 progress_tx=0 "
              "rc=1 timeline: x\n")
SEND_OK = SEND_GUARD.replace("guard timeout in phase want", "complete")
RECV_GUARD = ("[ocp-rs recv 12:00:02] peer Some(\"N0\") (unauthenticated) version Some((0, 2)) offer=1 "
              "want=1 declined=0 custody=0 progress_tx=0 | back_offer=0 back_custody=0 back_bytes=0 "
              "progress_rx=0 end: guard timeout in phase item timeline: x\n")
RECV_OK = RECV_GUARD.replace("end: guard timeout in phase item", "end: complete")


class GuardTimeouts(unittest.TestCase):
    def write(self, d, name, text):
        p = os.path.join(d, name)
        with open(p, "w") as f:
            f.write(text)
        return p

    def test_counts_each_side_from_its_summary_lines(self):
        with tempfile.TemporaryDirectory() as d:
            c = [self.write(d, "sender-0-0.log", SEND_GUARD), self.write(d, "sender-0-1.log", SEND_OK + SEND_GUARD)]
            r = [self.write(d, "listener.log", RECV_OK + RECV_GUARD + RECV_OK)]
            self.assertEqual(arm_c4.guard_timeouts(c, r), {"caller": 2, "responder": 1})

    def test_missing_logs_are_unknown_not_zero(self):
        with tempfile.TemporaryDirectory() as d:
            c = [self.write(d, "sender-0-0.log", SEND_OK)]
            self.assertEqual(arm_c4.guard_timeouts(c, [os.path.join(d, "none.log")]),
                             {"caller": 0, "responder": None})

    def test_a_note_naming_the_end_is_not_a_summary(self):
        with tempfile.TemporaryDirectory() as d:
            c = [self.write(d, "sender-0-0.log", "[ocp-rs send 12:00:01] peer auth: session ended: "
                                                  "guard timeout in phase want\n")]
            self.assertEqual(arm_c4.guard_timeouts(c, [])["caller"], 0)


class Args(unittest.TestCase):
    def test_negative_or_infinite_delay_is_refused(self):
        for bad in ("-1", "inf", "nan"):
            p = subprocess.run([sys.executable, os.path.join(HERE, "arm_c4.py"), "--one-way-delay-s", bad,
                                "--out", os.devnull],
                               capture_output=True, text=True)
            self.assertEqual(p.returncode, 2, bad)
            self.assertIn("--one-way-delay-s must be a finite number >= 0", p.stderr)


def result(run_id, delay, seed=1, resent=0, guard=(0, 0)):
    return {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
            "arm": "C4-OCP-0.2", "profile": "moderate", "workload": "small", "seed": seed, "drop_at": None,
            "mail_count": 1, "payload_bytes": 1000, "object_bytes": 1100, "completion": 1.0,
            "return_workload": "small", "return_completion": 1.0,
            "duplicates": 0, "total": {"airtime_total_s": 90.0}, "airtime_s_per_delivered_kb": 9.0,
            "resent_item_bytes_received": resent, "sim_final": {"late_blocks": 0},
            "one_way_delay_s": delay, "guard_timeouts": {"caller": guard[0], "responder": guard[1]},
            "progress": {"caller_sent": 0, "responder_sent": 2},
            "hop_results": [{"attempts": [{"rc": 0}]}]}


class Summary(unittest.TestCase):
    def run_summarize(self, results):
        with tempfile.TemporaryDirectory() as d:
            for r in results:
                with open(os.path.join(d, r["run_id"] + ".json"), "w") as f:
                    json.dump(r, f)
            out_csv = os.path.join(d, "out.csv")
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--csv", out_csv],
                               capture_output=True, text=True, check=True)
            with open(out_csv, newline="") as f:
                return p.stdout, list(csv.DictReader(f))

    def test_delay_runs_have_their_own_table(self):
        md, rows = self.run_summarize([result("d0", 0), result("d2", 2.0, seed=2),
                                       result("d10", 10.0, seed=3, resent=4096, guard=(1, 0))])
        self.assertEqual({r["run_id"]: (r["one_way_delay_s"], r["guard_timeouts_caller"]) for r in rows},
                         {"d0": ("0", "0"), "d2": ("2.0", "0"), "d10": ("10.0", "1")})
        clean, delayed = md.split("Added one-way delay")
        delayed = delayed.split("PROGRESS cost")[0]
        self.assertIn("| C4-OCP-0.2 | moderate | small | 1 | 100% |", clean)
        self.assertIn("| d2 | moderate | small | small | 2 | 2 | 100% | 100% | 0 / 0 | 0 / 2 | 0 |", delayed)
        self.assertIn("| d10 | moderate | small | small | 3 | 10 | 100% | 100% | 1 / 0 | 0 / 2 | 4096 |", delayed)
        # the 0 s baseline of the same scenario is listed with them
        self.assertIn("| d0 | moderate | small | small | 1 | 0 | 100% | 100% | 0 / 0 | 0 / 2 | 0 |", delayed)
        self.assertIn("to be explained from the run's logs: d10.", delayed)

    def test_other_scenarios_are_not_listed_as_baselines(self):
        other = result("m0", 0)
        other["workload"] = "medium"
        md, _ = self.run_summarize([other, result("d2", 2.0, seed=2)])
        self.assertNotIn("| m0 |", md.split("Added one-way delay")[1].split("PROGRESS cost")[0])

    def test_a_delayed_drop_is_measured_against_no_drop_runs_at_the_same_delay(self):
        # Codex on #537: 0 s baseline writes 100, 2 s baseline 180, delayed
        # drop 200: the drop cost 20 bytes, not 100
        runs = []
        for run_id, delay, up, drop in (("b0", 0, 100, None), ("b2", 2.0, 180, None),
                                        ("x2", 2.0, 200, 0.5), ("x0", 0, 130, 0.5)):
            r = result(run_id, delay)
            r["tnc_bytes_up_total"], r["drop_at"] = up, drop
            runs.append(r)
        md, rows = self.run_summarize(runs)
        drops = md.split("Forced drop during")[1].split("\n\n")[1]
        self.assertIn("| C4-OCP-0.2 | moderate (delay 2s) | 50% | 1 | 100% | 20 |", drops)
        self.assertIn("| C4-OCP-0.2 | moderate | 50% | 1 | 100% | 30 |", drops)

    def test_a_profile_change_run_is_not_a_baseline(self):
        # Adama's N2 on #537: a 0 s run whose profile changed part-way is not
        # the clean baseline of a delay run
        changing = result("pc0", 0)
        changing["profile_schedule"] = [{"at": 0.3, "profile": "poor"}]
        md, _ = self.run_summarize([changing, result("d0", 0), result("d2", 2.0, seed=2)])
        delayed = md.split("Added one-way delay")[1].split("PROGRESS cost")[0]
        self.assertIn("| d0 |", delayed)
        self.assertNotIn("| pc0 |", delayed)

    def test_no_table_without_delay_runs(self):
        md, _ = self.run_summarize([result("d0", 0)])
        self.assertNotIn("Added one-way delay", md)


if __name__ == "__main__":
    unittest.main()
