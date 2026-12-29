#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for arm_preempt.py (station #690). No Mercury needed."""
import json
import os
import shutil
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import arm_preempt  # noqa: E402


def row(run_id, profile, t, late=0, ok=True, whole=0, resume="from stored offset 2772", deliveries=1):
    return {"schema": arm_preempt.SCHEMA, "run_id": run_id, "profile": profile, "claim_to_disconnected_s": t,
            "late_blocks": late, "ok": ok, "delivered_by_preempted_session": whole, "resume": resume,
            "deliveries": deliveries}


class Logs(unittest.TestCase):
    def test_preempted_line(self):
        m = arm_preempt.PREEMPT_RE.search(
            "[ocp-rs station 20:52:18] call n1: preempted by the scheduler in phase custody (emergency)")
        self.assertEqual(m.group(1, 2), ("n1", "custody"))

    def test_recv_summary_line(self):
        line = ("[ocp-rs recv 20:54:12] peer Some(\"n0\") (unauthenticated) version Some((0, 2)) offer=1 want=1 "
                "declined=0 custody=0 tx_ms=27061 ptt_keydowns=12 progress_tx=0 | back_offer=0 back_custody=0 "
                "back_bytes=0 progress_rx=0 end: link closed in phase items timeline: hello@0.0s end@141.5s")
        self.assertEqual(arm_preempt.RECV_RE.findall(line), [("0", "2", "1", "1", "0", "link closed in phase items")])

    def test_mail_item_is_stable_and_a_mail_item(self):
        a, b = arm_preempt.mail_item(16, 1), arm_preempt.mail_item(16, 1)
        self.assertEqual(a, b)
        self.assertTrue(a.startswith(b"OCEANMAIL-MAIL 1\nfrom a@n0.test\nrcpt b@n1.test\n\n"))
        self.assertNotEqual(a, arm_preempt.mail_item(16, 2))


class Table(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, obj):
        with open(os.path.join(self.tmp, name), "w") as f:
            json.dump(obj, f)

    def test_per_level_with_late_and_failed_runs_left_out(self):
        self.put("a.json", row("g1", "good", 86.0, whole=1, resume="not needed: whole"))
        self.put("b.json", row("g2", "good", 138.0, whole=1, resume="not needed: whole"))
        self.put("c.json", row("t1", "tier01", 183.0))
        self.put("d.json", row("t2", "tier01", 999.0, late=3))
        self.put("e.json", row("p1", "poor", None, ok=False))
        self.put("f.json", {"schema": "oceanmail-s0-result-1"})
        text = arm_preempt.table(self.tmp)
        self.assertIn("| good | 2 | 86 / 112 / 138 | 2 | 0 | 0 |", text)
        self.assertIn("| tier01 | 1 | 183 / 183 / 183 | 0 | 1 | 0 |", text)
        self.assertNotIn("| poor |", text)
        self.assertIn("Left out (late_blocks > 0, SIM-5, or the run failed): p1, t2.", text)


if __name__ == "__main__":
    unittest.main()
