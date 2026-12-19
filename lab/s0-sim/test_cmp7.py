#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""CMP-7, v2 against v1 item bytes on the link (station #567): arm_c4's
`--item-format mail-v1` items and summarize.py's CMP-7 table. No Mercury
needed. SIMULATOR only.

  python3 -m unittest -v lab/s0-sim/test_cmp7.py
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

MSG = b"Message-ID: <cmp7@s0.test>\nSubject: hello\n\n" + b"the same line again\n" * 200


class MailV1Item(unittest.TestCase):
    def test_v1_item_has_the_v2_header_and_the_message_as_it_is(self):
        it = arm_c4.mail_v1_item(MSG)
        self.assertEqual(it, b"OCEANMAIL-MAIL 1\nfrom n0@s0.test\nrcpt n1@s0.test\n\n" + MSG)
        v2 = arm_c4.mail_v2_item(MSG)
        # the same header bar the version digit, so only the body differs
        self.assertEqual(it.split(b"\n\n", 1)[0][16:], v2.split(b"\n\n", 1)[0][16:])
        self.assertEqual(arm_c4.mail_v1_message(it), MSG)

    def test_each_reader_takes_only_its_own_version(self):
        v1, v2 = arm_c4.mail_v1_item(MSG), arm_c4.mail_v2_item(MSG)
        self.assertIsNone(arm_c4.mail_v1_message(v2))
        self.assertIsNone(arm_c4.mail_v2_message(v1))
        head, body = v1.split(b"\n\n", 1)
        for bad in (head + b"\nexec x\n\n" + body,
                    head.replace(b"\nrcpt n1@s0.test", b"") + b"\n\n" + body,
                    head):
            self.assertIsNone(arm_c4.mail_v1_message(bad), bad[:40])

    def test_mail_formats_round_trip(self):
        self.assertEqual(sorted(arm_c4.MAIL_FORMATS), ["mail-v1", "mail-v2"])
        for f, (make, read) in arm_c4.MAIL_FORMATS.items():
            self.assertEqual(read(make(MSG)), MSG, f)

    def test_the_argument_takes_mail_v1(self):
        p = subprocess.run([sys.executable, os.path.join(HERE, "arm_c4.py"), "--help"],
                           capture_output=True, text=True, check=True)
        self.assertIn("mail-v1", p.stdout)


def result(run_id, fmt, seed, items, workload="small", drop_at=None):
    """A run result with a per-item check: `items` is [(bytes, delivered)]."""
    got = sum(1 for _, d in items if d)
    return {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
            "arm": "C4-OCP-0.2", "profile": "moderate", "workload": workload, "seed": seed,
            "drop_at": drop_at, "compression": fmt, "mail_count": len(items), "payload_bytes": 1000,
            "object_bytes": sum(b for b, _ in items), "completion": got / len(items), "duplicates": 0,
            "total": {"airtime_total_s": 90.0}, "airtime_s_per_delivered_kb": 9.0,
            "sim_final": {"late_blocks": 0}, "hop_results": [{"attempts": [{"rc": 0}]}],
            "cmp4_check": {"items": [{"fp": "%02d" % i, "object_bytes": b, "delivered": d}
                                     for i, (b, d) in enumerate(items)]}}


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

    def cmp7(self, md):
        self.assertIn("CMP-7 mean item bytes delivered", md)
        return md.split("CMP-7 mean item bytes delivered")[1].split("\n\n")[1]

    def test_v2_against_v1_per_workload(self):
        md, rows = self.run_summarize([
            result("s-v1-1", "mail-v1", 1, [(1000, True), (3000, True)]),
            result("s-v1-2", "mail-v1", 2, [(2000, True)]),
            result("s-v2-1", "mail-v2", 1, [(600, True), (1800, True)]),
            result("s-v2-2", "mail-v2", 2, [(1200, True)]),
            result("m-v1-1", "mail-v1", 1, [(10000, True)], workload="medium"),
            result("m-v2-1", "mail-v2", 1, [(8000, True)], workload="medium"),
        ])
        table = self.cmp7(md)
        # small: v1 mean 2000, v2 mean 1200, a 40% drop; medium: 20%
        self.assertIn("| C4-OCP-0.2 | moderate | small | 2 | 100% | 2000 | 2 | 100% | 1200 | 40.0% | PASS |",
                      table)
        self.assertIn("| C4-OCP-0.2 | moderate | medium | 1 | 100% | 10000 | 1 | 100% | 8000 | 20.0% | FAIL |",
                      table)
        by_id = {r["run_id"]: r for r in rows}
        self.assertEqual((by_id["s-v1-1"]["item_format"], by_id["s-v1-1"]["delivered_items"],
                          by_id["s-v1-1"]["delivered_item_bytes"]), ("mail-v1", "2", "4000"))
        # v1 and v2 runs are kept apart in the clean-run table
        clean = md.split("Mixed workload")[0]
        self.assertIn("| C4-OCP-0.2 mail-v1 | moderate | small | 2 | 100% |", clean)
        self.assertIn("| C4-OCP-0.2 mail-v2 | moderate | small | 2 | 100% |", clean)

    def test_only_delivered_items_of_clean_runs_count(self):
        md, _ = self.run_summarize([
            result("v1", "mail-v1", 1, [(1000, True), (99999, False)]),
            result("v2", "mail-v2", 1, [(500, True), (1, False)]),
            # a drop run is not a CMP-7 run
            result("v2-drop", "mail-v2", 2, [(5, True)], drop_at=0.5),
        ])
        self.assertIn("| C4-OCP-0.2 | moderate | small | 1 | 50% | 1000 | 1 | 50% | 500 | 50.0% | PASS |",
                      self.cmp7(md))

    def test_a_profile_change_run_is_not_a_cmp7_run(self):
        # main skips a profile-change run as not clean (station #216); CMP-7
        # must too, or it is averaged in (#571 review)
        changed = result("v2-pc", "mail-v2", 2, [(5, True)])
        changed["profile_schedule"] = [{"profile": "poor", "at": 0.3}]
        md, _ = self.run_summarize([result("v1", "mail-v1", 1, [(1000, True)]),
                                    result("v2", "mail-v2", 1, [(500, True)]), changed])
        self.assertIn("| C4-OCP-0.2 | moderate | small | 1 | 100% | 1000 | 1 | 100% | 500 | 50.0% | PASS |",
                      self.cmp7(md))

    def test_partial_completion_is_named_under_the_table(self):
        md, _ = self.run_summarize([
            result("v1", "mail-v1", 1, [(1000, True), (99999, False)]),
            result("v2", "mail-v2", 1, [(500, True)]),
        ])
        self.assertIn("Completion below 100%: C4-OCP-0.2 moderate small mail-v1. Those means cover only", md)
        md, _ = self.run_summarize([result("v1", "mail-v1", 1, [(1000, True)]),
                                    result("v2", "mail-v2", 1, [(500, True)])])
        self.assertNotIn("Completion below 100%", md)

    def mixed(self, md):
        return md.split("Mixed workload")[1].split("\n\n")[1]

    def test_cmp7_runs_are_not_a_mixed_workload_seed(self):
        # the README recipe: small and medium in both formats, one seed.
        # Four runs, but not the four workloads (station #567 review)
        md, _ = self.run_summarize([
            result("s1", "mail-v1", 1, [(1000, True)]), result("s2", "mail-v2", 1, [(600, True)]),
            result("m1", "mail-v1", 1, [(9000, True)], workload="medium"),
            result("m2", "mail-v2", 1, [(7000, True)], workload="medium"),
        ])
        mixed = self.mixed(md)
        self.assertIn("| C4-OCP-0.2 mail-v1 | moderate | 0 | – |", mixed)
        self.assertIn("| C4-OCP-0.2 mail-v2 | moderate | 0 | – |", mixed)

    def test_all_four_workloads_in_both_formats_make_one_seed_each(self):
        rs = [result("%s-%s" % (w, f), f, 1, [(1000, True)], workload=w)
              for w in ("small", "medium", "attach", "burst20") for f in ("mail-v1", "mail-v2")]
        mixed = self.mixed(self.run_summarize(rs)[0])
        self.assertIn("| C4-OCP-0.2 mail-v1 | moderate | 1 |", mixed)
        self.assertIn("| C4-OCP-0.2 mail-v2 | moderate | 1 |", mixed)
        # four runs with a workload twice and one missing are not a mixed seed
        twice = [r for r in rs if r["run_id"] != "burst20-mail-v1"]
        twice.append(result("small-again", "mail-v1", 1, [(1000, True)]))
        mixed = self.mixed(self.run_summarize(twice)[0])
        self.assertIn("| C4-OCP-0.2 mail-v1 | moderate | 0 |", mixed)
        self.assertIn("| C4-OCP-0.2 mail-v2 | moderate | 1 |", mixed)

    def test_a_missing_format_shows_no_verdict(self):
        md, _ = self.run_summarize([result("v1", "mail-v1", 1, [(1000, True)])])
        self.assertIn("| C4-OCP-0.2 | moderate | small | 1 | 100% | 1000 | 0 | – | – | – | – |", self.cmp7(md))

    def test_no_table_without_mail_item_runs(self):
        md, rows = self.run_summarize([result("u", "uuxcomp-like", 1, [(1000, True)])])
        self.assertNotIn("CMP-7", md)
        self.assertIn("| C4-OCP-0.2 | moderate | small | 1 | 100% |", md)
        self.assertEqual(rows[0]["item_format"], "uuxcomp-like")


if __name__ == "__main__":
    unittest.main()
