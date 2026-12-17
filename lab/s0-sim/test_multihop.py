#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""OCP 0.2 multi-hop, two-way runs (station #203, gate G-6): the call order
arm_c4.py follows on a chain, how it reads each call's custody records, the
relay-copy count and the G-6 check. It also covers the argument checks of
--drop-hop and --return-workload. No Mercury needed. SIMULATOR only.

  python3 -m unittest -v lab/s0-sim/test_multihop.py
"""
import json
import os
import subprocess
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import arm_c4  # noqa: E402


class LegPlan(unittest.TestCase):
    def test_one_hop_is_one_call_either_way(self):
        self.assertEqual(arm_c4.leg_plan(1, False), [(0, "fwd")])
        self.assertEqual(arm_c4.leg_plan(1, True), [(0, "fwd")])

    def test_one_way_chain_calls_each_hop_once_outward(self):
        self.assertEqual(arm_c4.leg_plan(3, False), [(0, "fwd"), (1, "fwd"), (2, "fwd")])

    def test_two_way_chain_brings_return_mail_back_one_hop_per_call(self):
        # the last forward call pulls the return mail from N3 to N2; then
        # N1 calls N2 and N0 calls N1
        self.assertEqual(arm_c4.leg_plan(3, True),
                         [(0, "fwd"), (1, "fwd"), (2, "fwd"), (1, "ret"), (0, "ret")])
        self.assertEqual(arm_c4.leg_plan(2, True), [(0, "fwd"), (1, "fwd"), (0, "ret")])


class Records(unittest.TestCase):
    def test_jsonl_since_reads_only_what_each_call_added(self):
        with tempfile.TemporaryDirectory() as d:
            path = os.path.join(d, "custody-received.jsonl")
            self.assertEqual(arm_c4.jsonl_since(path, 0), ([], 0))
            with open(path, "w") as f:
                f.write(json.dumps({"fp": "a", "status": 0}) + "\n")
            first, off = arm_c4.jsonl_since(path, 0)
            self.assertEqual(first, [{"fp": "a", "status": 0}])
            with open(path, "a") as f:
                f.write(json.dumps({"fp": "b", "status": 0}) + "\n")
                f.write(json.dumps({"fp": "c", "status": 2}) + "\n")
            second, off2 = arm_c4.jsonl_since(path, off)
            self.assertEqual([r["fp"] for r in second], ["b", "c"])
            self.assertEqual(arm_c4.jsonl_since(path, off2), ([], off2))

    def test_verified_copies_counts_only_intact_named_items(self):
        good, bad, other = b"item one", b"item two", b"not wanted"
        with tempfile.TemporaryDirectory() as d:
            for name, data in ((arm_c4.fp(good), good), (arm_c4.fp(bad), b"item two, changed"),
                               (arm_c4.fp(other), other), (arm_c4.fp(good) + ".part", good)):
                with open(os.path.join(d, name), "wb") as f:
                    f.write(data)
            wanted = {arm_c4.fp(good), arm_c4.fp(bad)}
            self.assertEqual(arm_c4.verified_copies(d, wanted), {arm_c4.fp(good)})
            self.assertEqual(arm_c4.verified_copies(os.path.join(d, "missing"), wanted), set())


def leg(ok, expected):
    return {"custody_ok": ok, "custody_expected": expected}


class Check(unittest.TestCase):
    RELAYS = {"N1": {"forward_kept": 4, "forward_expected": 4, "return_kept": 2, "return_expected": 2},
              "N2": {"forward_kept": 4, "forward_expected": 4, "return_kept": 2, "return_expected": 2}}
    LEGS = [leg(4, 4), leg(4, 4), leg(6, 6), leg(2, 2), leg(2, 2)]

    def test_pass_needs_all_three(self):
        c = arm_c4.multihop_check(3, 1.0, 1.0, self.RELAYS, self.LEGS)
        self.assertEqual(c["check"], "PASS")
        self.assertTrue(c["items_unchanged"] and c["relays_keep_copies"] and c["custody_every_hop"])

    def test_missing_return_item_fails(self):
        c = arm_c4.multihop_check(3, 1.0, 0.5, self.RELAYS, self.LEGS)
        self.assertEqual((c["check"], c["items_unchanged"]), ("FAIL", False))

    def test_relay_without_its_copy_fails(self):
        relays = dict(self.RELAYS, N1=dict(self.RELAYS["N1"], forward_kept=3))
        c = arm_c4.multihop_check(3, 1.0, 1.0, relays, self.LEGS)
        self.assertEqual((c["check"], c["relays_keep_copies"]), ("FAIL", False))

    def test_a_call_without_custody_fails(self):
        legs = self.LEGS[:3] + [leg(1, 2)] + self.LEGS[4:]
        c = arm_c4.multihop_check(3, 1.0, 1.0, self.RELAYS, legs)
        self.assertEqual((c["check"], c["custody_every_hop"]), ("FAIL", False))

    def test_one_way_one_hop(self):
        self.assertEqual(arm_c4.multihop_check(1, 1.0, None, {}, [leg(3, 3)])["check"], "PASS")
        self.assertEqual(arm_c4.multihop_check(1, 1.0, None, {}, [])["check"], "FAIL")


class Arguments(unittest.TestCase):
    def run_arm(self, *args):
        return subprocess.run([sys.executable, os.path.join(HERE, "arm_c4.py"), "--out", os.devnull] + list(args),
                              capture_output=True, text=True, timeout=60)

    def test_drop_hop_must_be_on_the_chain(self):
        r = self.run_arm("--hops", "3", "--drop-hop", "3", "--drop-at", "0.5")
        self.assertEqual(r.returncode, 2)
        self.assertIn("--drop-hop must name a hop of the chain: 0..2", r.stderr)

    def test_drop_hop_needs_a_plan(self):
        r = self.run_arm("--hops", "3", "--drop-hop", "1")
        self.assertEqual(r.returncode, 2)
        self.assertIn("--drop-hop needs a blackout plan", r.stderr)

    def test_return_workload_needs_rust_but_not_one_hop(self):
        r = self.run_arm("--hops", "3", "--return-workload", "small")
        self.assertEqual(r.returncode, 2)
        self.assertIn("--return-workload needs --impl rust", r.stderr)
        # with Rust it is accepted on a chain; it then stops on the missing binary
        r = self.run_arm("--hops", "3", "--return-workload", "small", "--impl", "rust", "--ocp-bin", "/nonexistent")
        self.assertIn("--impl rust needs --ocp-bin", r.stderr)


if __name__ == "__main__":
    unittest.main()
