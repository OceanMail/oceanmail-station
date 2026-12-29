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


class FakeCtl:
    def __init__(self, lines):
        self.lines = lines


class Hangup(unittest.TestCase):
    def test_abort_and_disconnect_exactly(self):
        lab = type("Lab", (), {})()
        lab.proxies = {"n0": {"ctl": FakeCtl([
            (9.0, "up", "DISCONNECT"),           # before the claim
            (10.0, "down", "BUFFER 16671"),
            (10.1, "up", "ABORT"),
            (10.2, "up", "ABORTED"),             # not a command of ours: not matched
            (20.1, "up", "ABORT"),               # #852's second ABORT
            (21.0, "down", "DISCONNECTED")])}}
        self.assertEqual(arm_preempt.hangups(lab, "n0", 10.0), [(10.1, "ABORT"), (20.1, "ABORT")])
        self.assertEqual(arm_preempt.hangups(lab, "n0", 0.0)[0], (9.0, "DISCONNECT"))


class Resume(unittest.TestCase):
    def test_handed_off_already(self):
        self.assertEqual(arm_preempt.classify_resume({"delivered_by_preempted_session": 1}, {})[1], None)

    def test_from_the_wire_offset_not_the_file(self):
        rp = {"mid_item_resumes": [{"offset": 2048, "size": 16671}], "parse_errors": 0}
        self.assertEqual(arm_preempt.classify_resume({"stored_offset_at_next_call": 2772}, rp),
                         ("from stored offset 2048", 2048))

    def test_restart_from_zero_with_a_partial_is_not_a_resume(self):
        r = {"stored_offset_at_next_call": 2772}
        text, off = arm_preempt.classify_resume(r, {"mid_item_resumes": [], "parse_errors": 0})
        self.assertEqual(off, 0)
        self.assertTrue(text.startswith("from 0: the stored partial"))

    def test_unparsed_capture_is_not_established(self):
        text, off = arm_preempt.classify_resume({"stored_offset_at_next_call": 5},
                                                {"mid_item_resumes": [], "parse_errors": 1})
        self.assertIsNone(off)
        self.assertTrue(text.startswith("not established"))

    def test_no_partial(self):
        self.assertEqual(arm_preempt.classify_resume({}, {"mid_item_resumes": [], "parse_errors": 0}),
                         ("from 0: no partial stored", 0))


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
        # A double hand-off fails the run, and still shows as delivered twice.
        self.put("g.json", row("t3", "tier01", 190.0, ok=False, deliveries=2))
        self.put("h.json", row("m1", "moderate", 150.0, ok=False, deliveries=2))
        text = arm_preempt.table(self.tmp)
        self.assertIn("| good | 2 | 86 / 112 / 138 | 2 | 0 | 0 |", text)
        self.assertIn("| tier01 | 1 | 183 / 183 / 183 | 0 | 1 | 1 |", text)
        self.assertIn("| moderate | 0 | - | - | - | 1 |", text)
        self.assertIn("| poor | 0 | - | - | - | 0 |", text)
        self.assertIn("Left out (late_blocks > 0, SIM-5, or the run failed): m1, p1, t2, t3.", text)


if __name__ == "__main__":
    unittest.main()
