#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for arm_broadcast.py (station #840). No Mercury needed."""
import json
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import arm_broadcast  # noqa: E402


def listener(rebuilt=True, after=1, cq=True):
    return {"state": "LISTEN ON", "rebuilt": rebuilt, "after_pass": after if rebuilt else None,
            "s": 80.0, "heard_cq": cq}


def row(run_id, profile, air=118.0, late=0, ls=None):
    return {"schema": arm_broadcast.SCHEMA, "run_id": run_id, "profile": profile, "airtime_s": air,
            "late_blocks": late, "listeners": ls or {n: listener() for n in "BCD"}}


class Item(unittest.TestCase):
    def test_item_is_stable_per_seed(self):
        self.assertEqual(arm_broadcast.item_bytes(2048, 1), arm_broadcast.item_bytes(2048, 1))
        self.assertEqual(len(arm_broadcast.item_bytes(2048, 1)), 2048)
        self.assertNotEqual(arm_broadcast.item_bytes(2048, 1), arm_broadcast.item_bytes(2048, 2))


class Cq(unittest.TestCase):
    def test_only_the_senders_cqframe_counts(self):
        c = arm_broadcast.Ctl.__new__(arm_broadcast.Ctl)
        c.lines = [(1.0, "CQFRAME STB 2300"), (2.0, "BUFFER 0")]
        self.assertFalse(c.heard_cq("STA"))
        c.lines.append((3.0, "CQFRAME STA 2300"))
        self.assertTrue(c.heard_cq("STA"))


class Table(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, obj):
        with open(os.path.join(self.tmp, name), "w") as f:
            json.dump(obj, f)

    def test_per_level_with_late_runs_left_out(self):
        self.put("a.json", row("g1", "good"))
        self.put("b.json", row("t1", "tier01", air=150.0, ls={
            "B": listener(after=2), "C": listener(rebuilt=False, cq=False), "D": listener(after=3)}))
        self.put("c.json", row("t2", "tier01", air=120.0))
        self.put("d.json", row("p1", "poor", late=4))
        self.put("e.json", {"schema": "oceanmail-s0-preempt-1"})
        text = arm_broadcast.table(self.tmp)
        self.assertIn("| good | 1 | 3 of 3 | 3 / 0 / 0 | 3 of 3 | 118 / 118 |", text)
        self.assertIn("| tier01 | 2 | 5 of 6 | 3 / 1 / 1 | 5 of 6 | 120 / 150 |", text)
        self.assertNotIn("| poor |", text)
        self.assertIn("Left out (late_blocks > 0, SIM-5): p1.", text)


if __name__ == "__main__":
    unittest.main()
