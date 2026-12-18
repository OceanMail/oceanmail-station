#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Profile change during a run (station #216, gate SIM-4): s0lib.profile_schedule,
s0lib.profile_watcher against a fake lab, s0sim's `profile` command against a
fake channel model, and how summarize.py shows such a run. No Mercury needed.
SIMULATOR only.

  python3 -m unittest -v lab/s0-sim/test_profile_change.py
"""
import argparse
import csv
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import s0lib  # noqa: E402
import s0sim  # noqa: E402

# A channel model that notes its arguments and seed, then passes audio through.
RECORDING = """#!%s
import os, sys
with open(os.environ["FAKE_WATTERSON_LOG"], "a") as f:
    f.write(" ".join(sys.argv[1:] + ["seed=" + os.environ.get("MERCURY_WATTERSON_SEED", "")]) + "\\n")
while True:
    b = os.read(0, 65536)
    if not b:
        break
    os.write(1, b)
""" % sys.executable


class Schedule(unittest.TestCase):
    def test_good_poor_good(self):
        self.assertEqual(s0lib.profile_schedule("poor@0.3,good@0.7", "good"), [(0.3, "poor"), (0.7, "good")])
        self.assertEqual(s0lib.profile_schedule(" moderate@0.5 ", "good"), [(0.5, "moderate")])

    def test_bad_specs_are_refused(self):
        for spec, why in (("", "empty"), ("poor", "PROFILE@SHARE"), ("lousy@0.3", "unknown profile"),
                          ("poor@x", "not a number"), ("poor@0", "strictly"), ("poor@1", "strictly"),
                          ("poor@0.6,good@0.4", "strictly"), ("poor@0.5,good@0.5", "strictly"),
                          ("good@0.3", "already good"), ("poor@0.30001", "4 decimals"), ("poor@0.3,poor@0.6", "already poor")):
            with self.subTest(spec=spec):
                with self.assertRaisesRegex(ValueError, why):
                    s0lib.profile_schedule(spec, "good")

    def test_run_id_share_keeps_every_decimal(self):
        import arm_c4
        self.assertEqual([arm_c4.pc_share(f) for f in (0.3, 0.7, 0.3015, 0.301, 0.0001, 0.9999)],
                         ["30", "70", "30.15", "30.1", "0.01", "99.99"])

    def test_run_id_schedule_is_hashed_only_when_the_socket_path_would_not_fit(self):
        import arm_c4
        plan = s0lib.profile_schedule("poor@0.3,good@0.7", "good")
        self.assertEqual(arm_c4.pc_tag(plan, "c4-good-small-mail-v2-h1-s1-rs"), "-pc-poor30-good70")
        self.assertEqual(arm_c4.pc_tag([], "c4-good-small-mail-v2-h1-s1-rs"), "")
        # Codex on #517: attach both ways, peer auth, moderate then awgn-clean
        plan = s0lib.profile_schedule("moderate@0.3,awgn-clean@0.7", "good")
        base = "c4-good-attach-uuxcomp-like-h1-s1-rs-ret-attach-pa-require"
        full = "-pc-moderate30-awgn-clean70"
        self.assertFalse(arm_c4.sock_path_fits(base + full))
        tag = arm_c4.pc_tag(plan, base)
        self.assertRegex(tag, r"^-pc[0-9a-f]{10}$")
        self.assertTrue(arm_c4.sock_path_fits(base + tag))
        # a different plan gets a different tag
        other = s0lib.profile_schedule("moderate@0.3,awgn-clean@0.71", "good")
        self.assertNotEqual(arm_c4.pc_tag(other, base), tag)

    def test_sim_names_and_noise(self):
        self.assertEqual(s0lib.sim_profile("poor"), "poor")
        self.assertEqual(s0lib.sim_profile("tier1"), "moderate")
        self.assertEqual(s0lib.sim_profile("awgn-clean"), "awgn-clean")
        self.assertEqual(s0lib.no_for("poor"), -13.6)


class FakeData:
    def __init__(self):
        self.down = 0

    def counters(self):
        return {"down": self.down}


class FakeLab(s0lib.Lab):
    def __init__(self):  # no sim, no Mercury: only what the watcher touches
        self.snr_db = None
        self.data = FakeData()
        self.proxies = {"N1": {"data": self.data}}
        self.cmds = []

    def sim_cmd(self, cmd):
        self.cmds.append((cmd, self.data.down))
        return "OK " + cmd


class Watcher(unittest.TestCase):
    def test_changes_at_each_byte_share(self):
        lab, state = FakeLab(), {}
        lab.data.down = 500  # bytes before the watcher starts do not count
        plan = [(0.3, "poor"), (0.7, "good")]
        t = threading.Thread(target=s0lib.profile_watcher, args=(lab, "N1", 1000, plan, state))
        t.start()
        time.sleep(0.2)
        self.assertEqual(lab.cmds, [])
        lab.data.down = 820
        deadline = time.time() + 3
        while not lab.cmds and time.time() < deadline:
            time.sleep(0.02)
        self.assertEqual(lab.cmds, [("profile poor -13.60", 820)])
        lab.data.down = 1200
        t.join(timeout=5)
        self.assertFalse(t.is_alive())
        self.assertEqual(lab.cmds[1], ("profile good -25.60", 1200))
        self.assertEqual([(c["at"], c["profile"], c["rx_bytes"]) for c in state["profile_changes"]],
                         [(0.3, "poor", 320), (0.7, "good", 700)])

    def test_stops_when_the_hop_is_done(self):
        lab, state = FakeLab(), {}
        t = threading.Thread(target=s0lib.profile_watcher, args=(lab, "N1", 1000, [(0.5, "poor")], state))
        t.start()
        state["done"] = True
        t.join(timeout=2)
        self.assertFalse(t.is_alive())
        self.assertEqual((lab.cmds, state["profile_changes"]), ([], []))


class SimCommand(unittest.TestCase):
    """s0sim `profile NAME [No]` restarts every channel model with NAME's
    preset and the given No, with a fresh seed per change, and records it."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.wbin = os.path.join(self.tmp.name, "watterson")
        with open(self.wbin, "w") as f:
            f.write(RECORDING)
        os.chmod(self.wbin, stat.S_IRWXU)
        self.log = os.path.join(self.tmp.name, "wlog")
        os.environ["FAKE_WATTERSON_LOG"] = self.log
        a = argparse.Namespace(nodes="A,B", links="A-B", profile="good", no=-25.6, seed=7, watterson=self.wbin,
                               one_way_delay_s=0, run_dir=os.path.join(self.tmp.name, "run"))
        self.sim = s0sim.Sim(a)

    def tearDown(self):
        for ch in self.sim.chans.values():
            ch.close()
        for st in self.sim.stations.values():
            st.ln.close()
        os.environ.pop("FAKE_WATTERSON_LOG", None)
        self.tmp.cleanup()

    def lines(self, n):
        deadline = time.time() + 5
        while time.time() < deadline:
            if os.path.exists(self.log):
                with open(self.log) as f:
                    ls = f.read().splitlines()
                if len(ls) >= n:
                    return ls
            time.sleep(0.02)
        self.fail("channel models did not start")

    def test_profile_change_restarts_each_channel(self):
        self.assertEqual(sorted(self.lines(2)), ["- - --No -25.60 --ccir-good seed=8",
                                                 "- - --No -25.60 --ccir-good seed=9"])
        self.sim.block = 1500
        self.assertEqual(self.sim.handle("profile poor -13.60"), "OK profile poor No -13.60 on 2 channels from block 1500")
        self.assertEqual(sorted(self.lines(4)[2:]), ["- - --No -13.60 --ccir-poor seed=1008",
                                                     "- - --No -13.60 --ccir-poor seed=1009"])
        self.sim.block = 3000
        self.assertTrue(self.sim.handle("profile good -25.60").startswith("OK"))
        self.assertEqual(sorted(self.lines(6)[4:]), ["- - --No -25.60 --ccir-good seed=2008",
                                                     "- - --No -25.60 --ccir-good seed=2009"])
        st = self.sim.stats()
        self.assertEqual((st["profile"], st["preset"], st["No_dBHz"]), ("good", "--ccir-good", -25.6))
        self.assertEqual(st["profile_changes"], [
            {"block": 1500, "virtual_s": 30.0, "profile": "poor", "No_dBHz": -13.6},
            {"block": 3000, "virtual_s": 60.0, "profile": "good", "No_dBHz": -25.6}])
        # the new models carry audio, and a blackout set before the change still holds
        for ch in self.sim.chans.values():
            x = np.arange(s0sim.BLOCK, dtype=np.int16)
            self.assertTrue((ch.process(x) == x).all())

    def test_blackout_survives_a_change(self):
        self.sim.handle("blackout all 10")
        until = {k: c.blackout_until for k, c in self.sim.chans.items()}
        self.sim.handle("profile poor")
        self.assertEqual({k: c.blackout_until for k, c in self.sim.chans.items()}, until)
        self.assertEqual(self.sim.no, -40.0)  # s0sim's own default No for poor

    def test_bad_commands_change_nothing(self):
        for cmd in ("profile lousy", "profile poor x", "profile poor nan"):
            with self.subTest(cmd=cmd):
                self.assertTrue(self.sim.handle(cmd).startswith("ERR"))
        self.assertEqual((self.sim.profile, self.sim.profile_changes), ("good", []))


def result(run_id, seed=1, plan=None, fired=0):
    r = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
         "arm": "C4-OCP-0.2", "profile": "good", "workload": "attach", "seed": seed, "drop_at": None,
         "mail_count": 1, "payload_bytes": 103000, "object_bytes": 103500, "completion": 1.0,
         "duplicates": 0, "total": {"airtime_total_s": 900.0}, "airtime_s_per_delivered_kb": 9.0,
         "resent_item_bytes_received": 0, "sim_final": {"late_blocks": 0},
         "hop_results": [{"attempts": [{"rc": 0}]}]}
    if plan:
        r["profile_schedule"] = [{"at": f, "profile": n, "No_dBHz": s0lib.no_for(n)} for f, n in plan]
        r["profile_changes"] = [{"at": f, "profile": n} for f, n in plan[:fired]]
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

    def test_changing_run_has_its_own_table_and_stays_out_of_the_clean_one(self):
        md, rows = self.run_summarize([result("clean", seed=1),
                                       result("pc", seed=2, plan=[(0.3, "poor"), (0.7, "good")], fired=1)])
        self.assertEqual({r["run_id"]: (r["profile_plan"], r["profile_changes_fired"]) for r in rows},
                         {"clean": ("", "0"), "pc": ("good, poor at 30%, good at 70%", "1")})
        clean = md.split("Profile change during the run")[0]
        self.assertIn("| C4-OCP-0.2 | good | attach | 1 | 100% |", clean)
        self.assertIn("| pc | good, poor at 30%, good at 70% | attach | 2 | 1 of 2 | 100% | 0 | 1 |", md)

    def test_plans_that_differ_in_decimals_stay_apart(self):
        # #517 review: the peer-auth pairing keys on profile_plan
        a = result("pc-a", seed=1, plan=[(0.301, "poor")], fired=1)
        b = result("pc-b", seed=1, plan=[(0.3015, "poor")], fired=1)
        _, rows = self.run_summarize([a, b])
        self.assertEqual({r["run_id"]: r["profile_plan"] for r in rows},
                         {"pc-a": "good, poor at 30.1%", "pc-b": "good, poor at 30.15%"})

    def test_no_table_without_such_runs(self):
        md, _ = self.run_summarize([result("clean")])
        self.assertNotIn("Profile change during the run", md)


if __name__ == "__main__":
    unittest.main()
