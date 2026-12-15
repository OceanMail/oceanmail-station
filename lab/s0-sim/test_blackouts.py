#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Seeded blackout schedule (station #215, gate SIM-3): s0lib.blackout_schedule,
s0lib.blackout_watcher against a fake lab, and how summarize.py shows a run
that used one. No Mercury needed. SIMULATOR only.

  python3 -m unittest -v lab/s0-sim/test_blackouts.py
"""
import csv
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import s0lib  # noqa: E402


class Schedule(unittest.TestCase):
    def test_same_seed_same_schedule(self):
        for seed in range(1, 11):
            self.assertEqual(s0lib.blackout_schedule(seed, 2, 900), s0lib.blackout_schedule(seed, 2, 900))
            self.assertEqual(s0lib.blackout_schedule(seed, 3, 240, 900),
                             s0lib.blackout_schedule(seed, 3, 240, 900))

    def test_pinned_values_do_not_drift(self):
        # A change here changes every past run's schedule: make it on purpose.
        self.assertEqual(s0lib.blackout_schedule(1, 2, 900), PINNED_SEED1)

    def test_seeds_differ(self):
        plans = {tuple(s0lib.blackout_schedule(seed, 2, 900)) for seed in range(1, 11)}
        self.assertEqual(len(plans), 10)

    def test_points_are_in_range_sorted_and_apart(self):
        for seed in range(1, 201):
            for count in (1, 2, 3, 5):
                plan = s0lib.blackout_schedule(seed, count, 240, 900)
                self.assertEqual(len(plan), count)
                fracs = [f for f, _ in plan]
                self.assertEqual(fracs, sorted(fracs))
                for f, secs in plan:
                    self.assertGreaterEqual(f, 0.1)
                    self.assertLessEqual(f, 0.9)
                    self.assertTrue(240 <= secs <= 900 and isinstance(secs, int), secs)
                for x, y in zip(fracs, fracs[1:]):
                    self.assertGreaterEqual(y - x, 0.1 - 1e-4, (seed, count, fracs))

    def test_fixed_length_without_max(self):
        self.assertEqual({s for _, s in s0lib.blackout_schedule(4, 3, 900)}, {900})

    def test_bad_arguments_are_refused(self):
        for args in [(1, 0, 900), (1, 2, 0), (1, 2, 900, 600), (1, 10, 900)]:
            with self.assertRaises(ValueError, msg=args):
                s0lib.blackout_schedule(*args)


PINNED_SEED1 = [(0.2666, 900), (0.8126, 900)]


class FakeData:
    def __init__(self):
        self.down = 0

    def counters(self):
        return {"down": self.down}


class FakeLab:
    def __init__(self):
        self.data = FakeData()
        self.proxies = {"N1": {"data": self.data}}
        self.cmds = []

    def sim_cmd(self, cmd):
        self.cmds.append((cmd, self.data.down))
        return "OK blackout 2 channels until block 1"


class Watcher(unittest.TestCase):
    def test_fires_each_blackout_at_its_byte_share_and_not_while_one_runs(self):
        lab, state = FakeLab(), {}
        lab.data.down = 500  # bytes before the watcher starts do not count
        plan = [(0.2, 1), (0.5, 2)]
        t = threading.Thread(target=s0lib.blackout_watcher, args=(lab, "N1", 1000, plan, state))
        t.start()
        time.sleep(0.2)
        self.assertEqual(lab.cmds, [])
        lab.data.down = 700
        deadline = time.time() + 3
        while not lab.cmds and time.time() < deadline:
            time.sleep(0.02)
        self.assertEqual(lab.cmds, [("blackout all 1", 700)])
        # Past the second share at once, but the first blackout still runs.
        lab.data.down = 1100
        time.sleep(0.3)
        self.assertEqual(len(lab.cmds), 1)
        t.join(timeout=5)
        self.assertFalse(t.is_alive())
        self.assertEqual(lab.cmds[1], ("blackout all 2", 1100))
        fired = state["blackouts"]
        self.assertEqual([(b["at"], b["blackout_s"], b["rx_bytes"]) for b in fired], [(0.2, 1, 200), (0.5, 2, 600)])
        self.assertGreaterEqual(fired[1]["wall"], fired[0]["wall"] + 1)
        self.assertAlmostEqual(state["blackout_end"], fired[1]["wall"] + 2)

    def test_stops_when_the_hop_is_done(self):
        lab, state = FakeLab(), {}
        t = threading.Thread(target=s0lib.blackout_watcher, args=(lab, "N1", 1000, [(0.5, 1)], state))
        t.start()
        state["done"] = True
        t.join(timeout=2)
        self.assertFalse(t.is_alive())
        self.assertEqual((lab.cmds, state["blackouts"]), ([], []))


def result(run_id, seed=1, schedule=None, fired=0):
    r = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
         "arm": "C4-OCP-0.2", "profile": "poor", "workload": "attach", "seed": seed, "drop_at": None,
         "mail_count": 1, "payload_bytes": 103000, "object_bytes": 103500, "completion": 1.0,
         "duplicates": 0, "total": {"airtime_total_s": 900.0}, "airtime_s_per_delivered_kb": 9.0,
         "resent_item_bytes_received": 0, "sim_final": {"late_blocks": 0},
         "hop_results": [{"attempts": [{"rc": 0}] * (fired + 1)}]}
    if schedule:
        r["blackout_schedule"] = [{"at": f, "blackout_s": s} for f, s in schedule]
        r["drop"] = {"blackouts": [{"at": f, "blackout_s": s} for f, s in schedule[:fired]]}
    return r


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

    def test_blackout_run_has_its_own_table_and_stays_out_of_the_clean_one(self):
        md, rows = self.run_summarize([result("clean", seed=1),
                                       result("rb", seed=2, schedule=[(0.25, 900), (0.61, 900)], fired=2)])
        self.assertEqual({r["run_id"]: (r["blackouts"], r["blackouts_fired"]) for r in rows},
                         {"clean": ("0", "0"), "rb": ("2", "2")})
        clean = md.split("Seeded blackout schedule")[0]
        self.assertIn("| C4-OCP-0.2 | poor | attach | 1 | 100% |", clean)
        self.assertIn("| rb | poor | attach | 2 | 25% 900s, 61% 900s | 2 | 100% | 0 | 3 |", md)
        self.assertEqual({r["run_id"]: r["blackout_plan"] for r in rows}, {"clean": "", "rb": "25% 900s, 61% 900s"})

    def test_peer_auth_pairs_only_runs_with_the_same_plan(self):
        # #485 review: a clean require run must not be set against a blackout off run.
        def pa(run_id, policy, schedule, airtime):
            r = result(run_id, schedule=schedule, fired=len(schedule or []))
            r.update(peer_auth_policy=policy, hops=1, total={"airtime_total_s": airtime})
            return r
        plan = [(0.25, 900), (0.61, 900)]
        md, _ = self.run_summarize([pa("req-clean", "require", None, 900.0), pa("off-rb", "off", plan, 1800.0)])
        self.assertIn("poor/attach h1 blackouts 25% 900s, 61% 900s", md)
        self.assertNotIn("off vs require", md)
        md, _ = self.run_summarize([pa("req-rb", "require", plan, 1890.0), pa("off-rb", "off", plan, 1800.0)])
        self.assertIn("| poor/attach h1 blackouts 25% 900s, 61% 900s | 1 | 100% / 100% |", md)
        self.assertIn("+5.0%", md)

    def test_no_blackout_table_without_such_runs(self):
        md, _ = self.run_summarize([result("clean")])
        self.assertNotIn("Seeded blackout schedule", md)


if __name__ == "__main__":
    unittest.main()
