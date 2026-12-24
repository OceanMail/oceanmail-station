#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Station #715: each Rust side's reported own TX (OCP Q81, Mercury's PTT
lines) beside the simulator's airtime per node, in arm_c4.py and
summarize.py, and the brief's method script (ptt_airtime.py).

  python3 -m unittest -v lab/s0-sim/test_tx_check.py
"""
import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import arm_c4  # noqa: E402
import ptt_airtime  # noqa: E402
import summarize  # noqa: E402

# The summary lines oceanmail-ocp send and listen write (src/bin/oceanmail-ocp.rs).
SEND = ("[ocp-rs send 10:00:%02d] complete: version Some((0, 2)) custody 2/2 item_bytes=900 progress_rx=1 "
        "| peer_offer=0 want=0 declined=0 pulled_custody=0 progress_tx=0 rc=0 tx_ms=%s ptt_keydowns=%d "
        "timeline: hello@0.1s\n")
RECV = ("[ocp-rs recv 10:00:%02d] peer Some(\"N0\") (none) version Some((0, 2)) offer=2 want=2 declined=0 "
        "custody=2 tx_ms=%s ptt_keydowns=%d progress_tx=1 | back_offer=0 back_custody=0 back_bytes=0 "
        "progress_rx=0 end: complete timeline: hello@0.1s\n")


def write(d, name, text):
    p = os.path.join(d, name)
    with open(p, "w") as f:
        f.write(text)
    return p


class ArmC4(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.d = self.tmp.name

    def tearDown(self):
        self.tmp.cleanup()

    def test_lines_still_match_the_older_parsers(self):
        # The new fields leave the summary lines' other readers working.
        s, r = SEND % (1, "1500", 3), RECV % (2, "700", 2)
        self.assertTrue(arm_c4._SEND_LINE.search(s))
        self.assertTrue(arm_c4._PROGRESS_LINE["send"].search(s))
        self.assertTrue(arm_c4._HELLO_DONE["send"].search(s))
        self.assertTrue(arm_c4._RECV_LINE.search(r))
        self.assertTrue(arm_c4._PROGRESS_LINE["recv"].search(r))
        self.assertTrue(arm_c4._HELLO_DONE["recv"].search(r))
        self.assertEqual(arm_c4._TIMELINE.search(s).group(1), "hello@0.1s")

    def test_reported_tx_per_session(self):
        a = write(self.d, "sender-0-0.log", "noise\n" + SEND % (1, "1500", 3) + SEND % (5, "none", 0))
        b = write(self.d, "listener.log", RECV % (2, "700", 2))
        self.assertEqual(arm_c4.reported_tx([a, b, os.path.join(self.d, "missing.log")]), [
            {"role": "caller", "tx_ms": 1500, "ptt_keydowns": 3},
            {"role": "caller", "tx_ms": None, "ptt_keydowns": 0},
            {"role": "responder", "tx_ms": 700, "ptt_keydowns": 2}])

    def test_nodes_summed_and_flagged_over_two_percent(self):
        n0 = write(self.d, "n0-sender.log", SEND % (1, "60000", 10) + SEND % (9, "40500", 7))
        n1 = write(self.d, "n1-listener.log", RECV % (2, "20000", 9))
        n2 = write(self.d, "n2-listener.log", "a Python responder logs no summary line\n")
        tc = arm_c4.tx_check({"N0": [n0], "N1": [n1], "N2": [n2]},
                             {"N0": 100.0, "N1": 21.0, "N2": 5.0}, "/tmp/s0runs/x")
        self.assertEqual(tc["evidence_level"], "SIMULATOR")
        self.assertEqual(tc["run_dir"], "/tmp/s0runs/x")
        self.assertNotIn("N2", tc["nodes"], "no Rust session, no row")
        n0r, n1r = tc["nodes"]["N0"], tc["nodes"]["N1"]
        self.assertEqual((n0r["sessions"], n0r["reported_tx_s"], n0r["ptt_keydowns"]), (2, 100.5, 17))
        self.assertEqual((n0r["diff_s"], n0r["diff_pct"], n0r["flagged"]), (0.5, 0.5, False))
        self.assertEqual((n1r["diff_pct"], n1r["flagged"]), (-4.76, True))
        self.assertEqual(tc["flagged"], ["N1"])

    def test_limit_is_strictly_over_two_percent(self):
        p = write(self.d, "s.log", SEND % (1, "102000", 1))
        self.assertFalse(arm_c4.tx_check({"N0": [p]}, {"N0": 100.0}, "d")["nodes"]["N0"]["flagged"])
        p = write(self.d, "s.log", SEND % (1, "102010", 1))
        self.assertTrue(arm_c4.tx_check({"N0": [p]}, {"N0": 100.0}, "d")["nodes"]["N0"]["flagged"])

    def test_a_session_without_ptt_is_flagged(self):
        p = write(self.d, "s.log", SEND % (1, "100000", 5) + SEND % (2, "none", 0))
        x = arm_c4.tx_check({"N0": [p]}, {"N0": 100.0}, "d")["nodes"]["N0"]
        self.assertEqual((x["reported_tx_s"], x["sessions_without_ptt"], x["flagged"]), (100.0, 1, True))
        p = write(self.d, "s.log", SEND % (1, "none", 0))
        x = arm_c4.tx_check({"N0": [p]}, {"N0": 100.0}, "d")["nodes"]["N0"]
        self.assertEqual((x["reported_tx_s"], x["diff_pct"], x["flagged"]), (None, None, True))

    def test_no_rust_session_is_none(self):
        self.assertIsNone(arm_c4.tx_check({"N0": []}, {"N0": 1.0}, "d"))


def run(run_id, nodes, limit=2.0):
    return {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
            "tx_check": {"limit_pct": limit, "run_dir": "/tmp/s0runs/" + run_id, "nodes": nodes,
                         "flagged": [n for n, x in nodes.items() if x["flagged"]]}}


def node(tx, sim, keydowns=5, sessions=1, no_ptt=0):
    diff = None if tx is None else round(tx - sim, 2)
    pct = None if tx is None else round(100.0 * (tx - sim) / sim, 2)
    return {"sessions": sessions, "sessions_without_ptt": no_ptt, "reported_tx_s": tx, "ptt_keydowns": keydowns,
            "sim_airtime_s": sim, "diff_s": diff, "diff_pct": pct,
            "flagged": bool(no_ptt or tx is None or abs(pct) > 2.0)}


class Summarize(unittest.TestCase):
    def test_table_lists_both_per_node_and_names_flagged_run_dirs(self):
        md = "\n".join(summarize.tx_check_table([
            run("b", {"N0": node(99.6, 100.0), "N1": node(19.0, 20.0)}),
            run("a", {"N0": node(None, 10.0, keydowns=0, no_ptt=1)}),
            {"run_id": "old"}]))
        self.assertIn("| a | N0 | 1 | – | 0 | 10.00 | – | – | **no PTT figure (1 of 1 sessions)** |", md)
        self.assertIn("| b | N0 | 1 | 99.60 | 5 | 100.00 | -0.40 | -0.40 |  |", md)
        self.assertIn("| b | N1 | 1 | 19.00 | 5 | 20.00 | -1.00 | -5.00 | **over 2 %** |", md)
        self.assertLess(md.index("| a | N0"), md.index("| b | N0"))
        self.assertIn("3 nodes in 2 runs; |difference| mean 2.70 %, max 5.00 %.", md)
        self.assertIn("run dir `/tmp/s0runs/b`", md)
        self.assertIn("SIMULATOR", md)
        self.assertEqual(summarize.tx_check_table([{"run_id": "old"}]), [])

    def test_annotations_warn_per_flagged_node(self):
        lines = summarize.tx_check_annotations([run("b", {"N0": node(99.6, 100.0), "N1": node(19.0, 20.0)})])
        self.assertEqual(len(lines), 1)
        self.assertTrue(lines[0].startswith("::warning title=s0 tx check b N1::"), lines[0])
        self.assertIn("(-5.00 %), over 2 %", lines[0])
        self.assertIn("run dir /tmp/s0runs/b", lines[0])

    def test_annotations_notice_when_none_flagged(self):
        lines = summarize.tx_check_annotations([run("b", {"N0": node(99.6, 100.0)})])
        self.assertEqual(lines, ["::notice title=s0 tx check::1 nodes in 1 runs within 2 % of the sim's airtime "
                                 "(max |difference| 0.40 %). SIMULATOR."])
        self.assertEqual(summarize.tx_check_annotations([{"run_id": "old"}]), [])

    def test_annotations_are_capped_and_name_the_rest(self):
        runs = [run("r%02d" % i, {"N0": node(90.0, 100.0)}) for i in range(12)]
        lines = summarize.tx_check_annotations(runs, cap=10)
        self.assertEqual(len(lines), 10)
        self.assertTrue(lines[-1].startswith("::warning title=s0 tx check summary::3 more flagged nodes"))
        self.assertIn("r09 N0, r10 N0, r11 N0", lines[-1])

    def test_cli_tx_annotations(self):
        with tempfile.TemporaryDirectory() as d:
            r = run("b", {"N1": node(19.0, 20.0)})
            r.update({"sim_final": {"late_blocks": 0}})
            with open(os.path.join(d, "b.json"), "w") as f:
                json.dump(r, f)
            out = io.StringIO()
            with mock.patch.object(sys, "argv", ["summarize.py", d, "--tx-annotations"]), redirect_stdout(out):
                summarize.main()
            self.assertEqual(out.getvalue().count("::warning title=s0 tx check b N1::"), 1)
            self.assertNotIn("| Run |", out.getvalue(), "the annotations only, no tables")


class MethodScript(unittest.TestCase):
    def test_ptt_sum_and_station_runs(self):
        with tempfile.TemporaryDirectory() as d:
            write(d, "ctl-x-tnc-N0-ctl.log", "100.0 up CONNECT N0 N1\n100.5 down PTT ON\n102.5 down PTT OFF\n"
                                            "103.0 down PTT OFF\n104.0 down PTT ON\n105.0 down DISCONNECTED\n")
            write(d, "x.json", json.dumps({"total": {"airtime_s": {"N0": 3.1, "N1": 1.0}}}))
            self.assertEqual(ptt_airtime.ptt_sum(os.path.join(d, "ctl-x-tnc-N0-ctl.log")), (3.0, 2))
            rows = ptt_airtime.station_runs([d])
            self.assertEqual(rows, [{"run": "x", "node": "N0", "ptt_s": 3.0, "keydowns": 2, "sim_airtime_s": 3.1,
                                     "diff_s": -0.1, "diff_pct": -3.23}])
            s = ptt_airtime.summary(rows)
            self.assertEqual((s["station_runs"], s["runs"], s["max_abs_err_pct"]), (1, 1, 3.23))


if __name__ == "__main__":
    unittest.main()
