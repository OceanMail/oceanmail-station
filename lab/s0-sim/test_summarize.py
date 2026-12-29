#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""summarize.py: a run with late_blocks > 0 is discarded (pre-RF gate SIM-5);
arm results and calling/contention results side by side (station #184).

  python3 -m unittest -v lab/s0-sim/test_summarize.py
"""
import csv
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import corpus  # noqa: E402
import summarize  # noqa: E402


def result(run_id, late, seed=1, airtime=10.0):
    r = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "run_id": run_id,
         "arm": "c4-rust", "profile": "good", "workload": "small", "seed": seed, "drop_at": None,
         "mail_count": 5, "payload_bytes": 2048, "object_bytes": 2100, "completion": 1.0,
         "duplicates": 0, "total": {"airtime_total_s": airtime},
         "airtime_s_per_delivered_kb": airtime / 2.0}
    if late is not None:
        r["sim_final"] = {"late_blocks": late, "max_late_ms": 40.0 * late}
    return r


class SplitLate(unittest.TestCase):
    def test_late_run_is_discarded(self):
        on_time, late, old = result("a", 0), result("b", 3), result("c", None)
        kept, dropped = summarize.split_late([on_time, late, old])
        self.assertEqual([r["run_id"] for r in kept], ["a", "c"])
        self.assertEqual([r["run_id"] for r in dropped], ["b"])

    def test_no_discard_section_when_nothing_is_late(self):
        self.assertEqual(summarize.discarded_md([]), [])


def cmp4_sim5_script():
    """The SIM-5 step of the c4-v02 CMP-4 check, cut from the workflow."""
    with open(os.path.join(HERE, "..", "..", ".github", "workflows", "s0-sim.yml")) as f:
        wf = f.read()
    start = wf.index("# SIM-5 before the compare (station #719)")
    start = wf.index('python3 -c "\n', start) + len('python3 -c "\n')
    end = wf.index('\n          " "$R/c4-$NAME.json"', start)
    return "\n".join(l[10:] for l in wf[start:end].split("\n")) + "\n"


class Cmp4Sim5(unittest.TestCase):
    """Station #719: CMP-4 fails on a run SIM-5 would discard."""

    def test_refusals(self):
        late, unknown = summarize.sim5_refusals([
            ("run 1", result("a", 0)), ("run 2", result("b", 3)),
            ("run 3", result("c", None)), ("run 4", None)])
        self.assertEqual(late, ["run 2: late_blocks 3, discarded under SIM-5, run it again"])
        self.assertEqual(unknown, ["run 3: late_blocks unknown (no sim_final.late_blocks)",
                                   "run 4: late_blocks unknown (no readable result)"])

    def test_workflow_step(self):
        script = cmp4_sim5_script()
        with tempfile.TemporaryDirectory() as d:
            def run(*late):
                paths = []
                for i, n in enumerate(late):
                    p = os.path.join(d, "%s-r%d.json" % ("-".join(map(str, late)), i))
                    if n != "missing":
                        with open(p, "w") as f:
                            json.dump(result("r%d" % i, n), f)
                    paths.append(p)
                return subprocess.run([sys.executable, "-c", script, *paths],
                                      cwd=os.path.join(HERE, "..", ".."),
                                      capture_output=True, text=True)
            ok = run(0, 0)
            self.assertEqual((ok.returncode, ok.stdout), (0, ""))
            bad = run(0, 2)
            self.assertEqual(bad.returncode, 1)
            self.assertIn("::error title=cmp4 SIM-5::run 2: late_blocks 2, discarded under SIM-5, "
                          "run it again", bad.stdout)
            unknown = run(None, "missing")
            self.assertEqual(unknown.returncode, 0)
            self.assertIn("::warning title=cmp4 SIM-5::run 1: late_blocks unknown", unknown.stdout)
            self.assertIn("::warning title=cmp4 SIM-5::run 2: late_blocks unknown (no readable "
                          "result)", unknown.stdout)


class Main(unittest.TestCase):
    def run_summarize(self, results):
        with tempfile.TemporaryDirectory() as d:
            for r in results:
                with open(os.path.join(d, r["run_id"] + ".json"), "w") as f:
                    json.dump(r, f)
            out_csv = os.path.join(d, "out.csv")
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--csv", out_csv],
                               capture_output=True, text=True, check=True)
            rows = []
            if os.path.exists(out_csv):
                with open(out_csv, newline="") as f:
                    rows = list(csv.DictReader(f))
            return p.stdout, rows

    def test_output_drops_late_run_and_says_so(self):
        md, rows = self.run_summarize([result("ontime", 0, seed=1, airtime=10.0),
                                       result("late", 7, seed=2, airtime=99.0)])
        self.assertEqual([r["run_id"] for r in rows], ["ontime"])
        table = md.split("Discarded runs")[0]
        self.assertIn("| c4-rust | good | small | 1 | 100% | 5.0 |", table)
        self.assertNotIn("late", table)
        self.assertIn("Discarded runs: 1 run(s) fell behind real time", md)
        self.assertIn("| late | 7 | 280.0 |", md)

    def test_output_has_no_discard_note_when_all_on_time(self):
        md, rows = self.run_summarize([result("x", 0)])
        self.assertEqual(len(rows), 1)
        self.assertNotIn("Discarded runs", md)

    def test_all_runs_late(self):
        md, rows = self.run_summarize([result("l1", 1)])
        self.assertEqual(rows, [])
        self.assertIn("| l1 | 1 | 40.0 |", md)

    def test_all_runs_late_removes_an_older_csv(self):
        # station #861: an older CSV at --csv must not pass for this result.
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "l1.json"), "w") as f:
                json.dump(result("l1", 1), f)
            out_csv = os.path.join(d, "out.csv")
            with open(out_csv, "w") as f:
                f.write("run_id,completion\nold-run,1.0\n")
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--csv", out_csv],
                               capture_output=True, text=True, check=True)
            self.assertFalse(os.path.exists(out_csv))
            self.assertIn("no kept runs, so %s was removed" % out_csv, p.stderr)
            self.assertIn("| l1 | 1 | 40.0 |", p.stdout)
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--csv", out_csv],
                               capture_output=True, text=True, check=True)
            self.assertIn("no kept runs, so no CSV was written to %s" % out_csv, p.stderr)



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
        "half_open_calls": 1, "late_blocks": 0, "sim_final": {"late_blocks": 0, "max_late_ms": 0.0}}
CONT = {"schema": "oceanmail-s0-calls-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "scenario": "contention", "run_id": "contention-good-b4-hidden-bo30-s1", "profile": "good",
        "profile_def": {"preset": "x", "target_inburst_snr3k_db": 20, "snr_overridden": False}, "seed": 1,
        "boats": 4, "hidden_boats": True, "window_s": 300, "backoff_s": 30,
        "completed_sessions_in_window": 3, "sessions_completed_after_window": 1,
        "time_to_first_connect_s": 15.2, "time_to_all_completed_s": None, "call_attempts_total": 7,
        "airtime_total_s": 210.5, "wasted_airtime_s": 60.25, "late_blocks": 0,
        "sim_final": {"late_blocks": 0, "max_late_ms": 0.0}}


class Calls(unittest.TestCase):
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
        self.assertIn("| good | 20.0 | 4 | no | 30 | 300 | 1 | 3 of 4 | 1 | 15.2 | – | 7 | 210.5 | 60.2 | 0 |", md)

    def test_contention_rows_show_the_effective_snr(self):
        # station #534: runs that differ only in --snr-db rendered the same row
        self.put("ct.json", CONT)
        self.put("ct2.json", dict(CONT, run_id="contention-good-snr5-b4-hidden-bo30-s1",
                                  profile_def=dict(CONT["profile_def"], target_inburst_snr3k_db=5,
                                                   snr_overridden=True)))
        md, _ = self.run_main()
        rows = [ln for ln in md.splitlines() if ln.startswith("| good |")]
        self.assertEqual(len(rows), 2)
        self.assertNotEqual(rows[0], rows[1])
        self.assertIn("| good | 20.0 | 4 | no |", rows[0])
        self.assertIn("| good | 5.0 (set) | 4 | no |", rows[1])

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


    def test_late_calls_results_are_discarded_like_arm_runs(self):
        late = dict(CONT, run_id="contention-late", late_blocks=5,
                    sim_final={"late_blocks": 5, "max_late_ms": 900.0})
        self.put("a.json", ARM)
        self.put("cc.json", COST)
        self.put("ct.json", late)
        md, _ = self.run_main()
        tables = md.split("Discarded runs")[0]
        self.assertIn("Connect-call cost", tables)
        self.assertNotIn("Window contention", tables)
        self.assertIn("Discarded runs: 1 run(s) fell behind real time", md)
        self.assertIn("| contention-late | 5 | 900.0 |", md)


def session(turns, version="0.2", end="complete", progress=0, reason=None):
    """One arm_c4.turnarounds() session record, checked the way it does."""
    s = {"turnarounds": turns, "caller_disconnected": True, "end": end, "version": version,
         "progress": progress, "check": None, "reason": None}
    if end == "complete" and version not in (None, "0.1"):
        if reason is None and turns > 5 and progress:
            reason = "over 5 with PROGRESS, whose turn is not identified"
        s["reason"] = reason
        s["check"] = "INSUFFICIENT" if reason else ("PASS" if turns <= 5 else "FAIL")
    return s


class Turnarounds(unittest.TestCase):
    """Station #331 (gate OCP-5): turnarounds per session, PASS/FAIL against
    five for whole OCP 0.2 sessions; INSUFFICIENT when the transcripts cannot
    decide (station #139), and then the run's line is not PASS."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    def test_drop_free_session_in_five_passes(self):
        r = result("c4-good-small-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [session(5)]}}
        md, rows = self.run_summarize([r, result("c4-old", 0, seed=2)])
        by = {x["run_id"]: x for x in rows}
        self.assertEqual(by["c4-good-small-rs"]["turnarounds_checked"], "1")
        self.assertEqual(by["c4-good-small-rs"]["turnarounds_failed"], "0")
        self.assertEqual(by["c4-good-small-rs"]["turnarounds_insufficient"], "0")
        self.assertEqual(by["c4-good-small-rs"]["turnarounds_max"], "5")
        self.assertEqual(by["c4-old"]["turnarounds_checked"], "")
        self.assertIn("| c4-good-small-rs | N0-N1 | 1 | 0.2 | complete | 5 | 0 | PASS | – |", md)
        self.assertIn("OCP-5 in S0: 1 checked session(s), 0 over 5 turnarounds, 0 not decided: **PASS**.", md)

    def test_an_undecided_session_keeps_the_line_off_pass(self):
        r = result("c4-moderate-medium-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [session(5, progress=7), session(9, progress=2),
                                                    session(1, reason="no responder transcript")]}}
        md, rows = self.run_summarize([r])
        # PROGRESS that cost no turn (as in S0 so far) changes nothing
        self.assertIn("| c4-moderate-medium-rs | N0-N1 | 1 | 0.2 | complete | 5 | 7 | PASS | – |", md)
        self.assertIn("| c4-moderate-medium-rs | N0-N1 | 2 | 0.2 | complete | 9 | 2 | INSUFFICIENT | "
                      "over 5 with PROGRESS, whose turn is not identified |", md)
        self.assertIn("| 3 | 0.2 | complete | 1 | 0 | INSUFFICIENT | no responder transcript |", md)
        self.assertEqual((rows[0]["turnarounds_failed"], rows[0]["turnarounds_insufficient"]), ("0", "2"))
        self.assertEqual(rows[0]["turnarounds_max"], "5")
        self.assertIn("3 checked session(s), 0 over 5 turnarounds, 2 not decided: **INSUFFICIENT EVIDENCE**.", md)
        self.assertNotIn("**PASS**", md)

    def test_extra_turn_without_progress_fails(self):
        r = result("c4-bad-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [session(7, progress=0), session(6, progress=1)]}}
        md, rows = self.run_summarize([r])
        self.assertIn("| c4-bad-rs | N0-N1 | 1 | 0.2 | complete | 7 | 0 | FAIL | – |", md)
        self.assertIn("| c4-bad-rs | N0-N1 | 2 | 0.2 | complete | 6 | 1 | INSUFFICIENT |", md)
        self.assertEqual(rows[0]["turnarounds_failed"], "1")
        self.assertEqual(rows[0]["turnarounds_max"], "7")
        self.assertIn("2 checked session(s), 1 over 5 turnarounds, 1 not decided: **FAIL**.", md)

    def test_progress_only_turns_are_not_counted(self):
        # station #646: seven runs, two of them a PROGRESS-only turn and the
        # rejoined run after it; the gate counts five
        s = session(7, progress=1, reason="")
        s.update(turnarounds_without_progress=5, check="PASS", reason=None)
        r = result("c4-delay-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [s, session(5)]}}
        md, rows = self.run_summarize([r])
        self.assertIn("| c4-delay-rs | N0-N1 | 1 | 0.2 | complete | 7 (5 without PROGRESS-only turns) | 1 | PASS | – |",
                      md)
        self.assertIn("| c4-delay-rs | N0-N1 | 2 | 0.2 | complete | 5 | 0 | PASS | – |", md)
        self.assertEqual(rows[0]["turnarounds_max"], "5")
        self.assertIn("**PASS**", md)

    def test_buffer_blips_show_next_to_the_count(self):
        # station #676: the raw count with Mercury's BUFFER blips stays in view
        s = session(5)
        s.update(turnarounds_raw=6, blips=1)
        r = result("c4-blip-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [s]}}
        md, rows = self.run_summarize([r])
        self.assertIn("| c4-blip-rs | N0-N1 | 1 | 0.2 | complete | 5; 6 with 1 BUFFER blip(s) | 0 | PASS | – |", md)
        self.assertEqual(rows[0]["turnarounds_max"], "5")

    def test_dropped_and_0_1_sessions_are_not_checked(self):
        r = result("c4-drop-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [session(3, end="link closed in phase items"),
                                                    session(8, version="0.1"), session(5)]}}
        md, rows = self.run_summarize([r])
        self.assertIn("| c4-drop-rs | N0-N1 | 1 | 0.2 | link closed in phase items | 3 | 0 | not checked | – |", md)
        self.assertIn("| c4-drop-rs | N0-N1 | 2 | 0.1 | complete | 8 | 0 | not checked | – |", md)
        self.assertEqual(rows[0]["turnarounds_checked"], "1")
        self.assertIn("**PASS**", md)

    def test_session_without_a_count_is_listed(self):
        r = result("c4-nocaller-rs", 0)
        r["turnarounds"] = {"N0-N1": {"sessions": [session(None, reason="no call in the caller transcript")]}}
        md, rows = self.run_summarize([r])
        self.assertIn("| c4-nocaller-rs | N0-N1 | 1 | 0.2 | complete | – | 0 | INSUFFICIENT | "
                      "no call in the caller transcript |", md)
        self.assertEqual(rows[0]["turnarounds_max"], "")

    def test_no_table_without_turnarounds(self):
        md, rows = self.run_summarize([result("x", 0)])
        self.assertNotIn("Radio turnarounds", md)
        self.assertIn("turnarounds_checked", rows[0])


class ResumeWait(unittest.TestCase):
    """Station #330 (ocp-draft 7.5): the wait before each resumed ITEM, per
    run and per profile; unmatched runs are named, not dropped."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    @staticmethod
    def wait(secs, saves, session=2):
        return {"session": session, "fp": "abababab", "offset": 4096, "size": 9000,
                "connect_to_item_s": secs, "turnarounds_before_item": 2, "saving_max_s": saves}

    def test_per_run_and_per_profile(self):
        a, b, c = result("c4-poor-a", 0, seed=1), result("c4-poor-b", 0, seed=2), result("c4-good-a", 0, seed=3)
        a.update(profile="poor", resume_wait={"matched": True, "sessions": [self.wait(40.0, 30.0)]})
        b.update(profile="poor", resume_wait={"matched": True, "sessions": [self.wait(60.0, 50.0, 3)]})
        c.update(resume_wait={"matched": False, "sessions": []})
        d = result("c4-poor-d", 0, seed=5)
        d.update(profile="poor", resume_wait={"matched": True, "sessions": [
            dict(self.wait(None, None), turnarounds_before_item=None)]})
        md, _ = self.run_summarize([a, b, c, d, result("c4-old", 0, seed=4)])
        self.assertIn("| c4-poor-a | poor | 1 | 2 | 4096 / 9000 | 40.0 | 2 | 30.0 |", md)
        self.assertIn("| c4-poor-b | poor | 2 | 3 | 4096 / 9000 | 60.0 | 2 | 50.0 |", md)
        self.assertIn("| c4-poor-d | poor | 5 | 2 | 4096 / 9000 | – | – | – |", md)
        self.assertIn("| poor | 3 | 50.0 / 60.0 | 2 | 40.0 / 50.0 |", md)
        self.assertIn("no wait is given for: c4-good-a.", md)
        self.assertIn("a turn went unrecorded), so no wait is given for: c4-poor-d session 2.", md)
        self.assertNotIn("c4-old |", md.split("Wait before the resumed ITEM")[1])

    def test_no_table_without_the_block(self):
        md, _ = self.run_summarize([result("x", 0)])
        self.assertNotIn("Wait before the resumed ITEM", md)


class Progress(unittest.TestCase):
    """Station #329: the PROGRESS cost per run, in the CSV and its own table."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    def test_progress_columns_and_table(self):
        r = result("c4-poor-attach-rs", 0)
        r.update(profile="poor", workload="attach", drop_at=0.5)
        r["progress"] = {"caller_sent": 0, "caller_received": 3, "caller_sessions": 2,
                         "responder_sent": 4, "responder_received": 0, "responder_sessions": 2,
                         "frames_on_link": 3, "bytes_on_link": 21, "parse_errors": 0,
                         "extra_reverse_turns_max": 4}
        old = result("c4-old", 0, seed=2)
        md, rows = self.run_summarize([r, old])
        by = {x["run_id"]: x for x in rows}
        self.assertEqual(by["c4-poor-attach-rs"]["progress_responder_sent"], "4")
        self.assertEqual(by["c4-poor-attach-rs"]["progress_bytes_on_link"], "21")
        self.assertEqual(by["c4-poor-attach-rs"]["progress_extra_reverse_turns_max"], "4")
        self.assertEqual(by["c4-old"]["progress_caller_sent"], "")
        self.assertIn("PROGRESS cost per run", md)
        self.assertIn("| c4-poor-attach-rs | poor | attach | 1 | 50% | 0 | 4 | 3 | 21 | 4 |", md)
        self.assertNotIn("| c4-old |", md.split("PROGRESS cost per run")[1])

    def test_csv_header_has_every_readme_progress_field(self):
        """Station #392: the README promises these PROGRESS fields in the CSV."""
        r = result("c4-poor-attach-rs", 0)
        r["progress"] = {"caller_sent": 0, "caller_received": 3, "caller_sessions": 2,
                         "responder_sent": 4, "responder_received": 0, "responder_sessions": 2,
                         "frames_on_link": 3, "bytes_on_link": 21, "parse_errors": 0,
                         "extra_reverse_turns_max": 4}
        _, rows = self.run_summarize([r])
        cols = [k for k in rows[0] if k.startswith("progress_")]
        self.assertEqual(cols, ["progress_caller_sent", "progress_caller_received", "progress_caller_sessions",
                                "progress_responder_sent", "progress_responder_received",
                                "progress_responder_sessions", "progress_frames_on_link",
                                "progress_bytes_on_link", "progress_extra_reverse_turns_max",
                                "progress_missing_summaries"])
        self.assertEqual(rows[0]["progress_caller_received"], "3")
        self.assertEqual(rows[0]["progress_responder_sessions"], "2")
        with open(os.path.join(HERE, "README.md")) as f:
            readme = f.read()
        for c in cols:
            self.assertIn("`" + c[len("progress_"):], readme, c)

    def test_missing_summary_reads_unknown(self):
        """Station #135: a bound made unknown by a missing summary says so."""
        r = result("c4-moderate-medium-rs", 0)
        r.update(profile="moderate", workload="medium")
        r["progress"] = {"caller_sent": 0, "caller_received": 2, "caller_sessions": 1,
                         "responder_sent": None, "responder_received": None, "responder_sessions": 0,
                         "frames_on_link": 2, "bytes_on_link": 14, "parse_errors": 0,
                         "missing_summaries": ["responder: no session summary"],
                         "extra_reverse_turns_max": None}
        md, rows = self.run_summarize([r])
        self.assertEqual(rows[0]["progress_extra_reverse_turns_max"], "")
        self.assertEqual(rows[0]["progress_missing_summaries"], "responder: no session summary")
        self.assertIn("| c4-moderate-medium-rs | moderate | medium | 1 | – | 0 | – | 2 | 14 | "
                      "unknown (responder: no session summary) |", md)

    def test_no_progress_table_without_progress_counts(self):
        md, rows = self.run_summarize([result("x", 0)])
        self.assertNotIn("PROGRESS", md)
        self.assertIn("progress_caller_sent", rows[0])


class PeerAuth(unittest.TestCase):
    """Station #312: peer-auth cost per run and off vs require, in the CSV and the report."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    def pa(self, run_id, policy, airtime, tags):
        r = result(run_id, 0, airtime=airtime)
        r.update(arm="C4-OCP-0.3-auth-" + policy, hops=1, peer_auth_policy=policy,
                 return_workload="small", return_completion=1.0,
                 resume_points={"mid_item_resumes": [{"fp": "x"}]})
        side = {"sessions_03": 1 if tags else 0, "handshake_bytes_per_session": 71.0 if tags else None,
                "tags": tags, "tag_bytes": 16 * tags, "item_tag_overhead_pct": 0.39 if tags else None,
                "auth_pct_of_link": 1.47 if tags else 0.0}
        r["peer_auth"] = {"policy": policy, "sides": {"caller": side, "responder": dict(side, tags=tags - 2 if tags else 0,
                                                                     tag_bytes=16 * (tags - 2) if tags else 0)},
                          "parse_errors": 0}
        return r

    def test_cost_table_and_pairing(self):
        off, req = self.pa("c4-x-pa-off", "off", 10.0, 0), self.pa("c4-x-pa-require", "require", 10.5, 7)
        md, rows = self.run_summarize([off, req, result("c4-old", 0, seed=2)])
        by = {x["run_id"]: x for x in rows}
        self.assertEqual(by["c4-x-pa-require"]["pa_caller_tag_bytes"], "112")
        self.assertEqual(by["c4-x-pa-require"]["peer_auth"], "require")
        self.assertEqual(by["c4-old"]["pa_caller_tags"], "")
        self.assertIn("Peer authentication cost per run", md)
        self.assertIn("| c4-x-pa-require | require | good/small+ret-small h1 | 1 | 1 / 1 | 71.0 / 71.0 | 7 / 5 | "
                      "112 / 80 | 0.39 / 0.39 | 1.47 / 1.47 | 0 |", md)
        self.assertIn("| good/small+ret-small h1 | 1 | 100% / 100% | 100% / 100% | 10.0 / 10.5 | +5.0% | "
                      "1 / 1 |", md)
        self.assertNotIn("c4-old", md.split("Peer authentication cost per run")[1])

    def test_runs_with_other_blackouts_are_not_paired(self):
        # station #576: a forced drop with a 240 s blackout against one with
        # 900 s, same seed: not a pair, and both are listed as unpaired
        off, req = self.pa("c4-bo240-pa-off", "off", 10.0, 0), self.pa("c4-bo900-pa-require", "require", 16.0, 7)
        for r, bo in ((off, 240), (req, 900)):
            r.update(drop_at=0.5, drop_hop=0, blackout_s=bo)
        md, _ = self.run_summarize([off, req])
        self.assertNotIn("Peer authentication off vs require", md)
        self.assertNotIn("+60.0%", md)
        self.assertIn("Not paired (no single run with the other policy on identical settings", md)
        self.assertIn("c4-bo240-pa-off (off, good/small+ret-small h1 drop50% bo240s)", md)
        # station #598: the sentence names every setting a pair must share
        sentence = md.split("Not paired (")[1].split("station #576")[0]
        for k in ("arm",) + summarize.PAIR_SETTINGS:
            self.assertIn(k, sentence, k)
        self.assertIn("c4-bo900-pa-require (require, good/small+ret-small h1 drop50% bo900s)", md)
        # the same blackout on both sides pairs again
        req["blackout_s"] = 240
        md, _ = self.run_summarize([off, req])
        self.assertIn("| good/small+ret-small h1 drop50% bo240s | 1 | 100% / 100% | 100% / 100% | 10.0 / 16.0 | "
                      "+60.0% |", md)
        self.assertNotIn("Not paired", md)

    def test_pairing_needs_every_setting_and_one_run_per_policy(self):
        base = lambda rid, pol: self.pa(rid, pol, 10.0, 7 if pol == "require" else 0)
        cases = {"drop_hop": (0, 1), "start_jitter_s": (0, 5), "compression": ("uuxcomp-like", "mail-v2"),
                 "one_way_delay_s": (0, 2), "implementation": ("rust-station", "rust-caller+python-responder"),
                 "blackout_schedule": ([{"at": 0.3, "blackout_s": 240}], [{"at": 0.3, "blackout_s": 900}])}
        for k, (a, b) in cases.items():
            off, req = base("off-" + k, "off"), base("req-" + k, "require")
            off[k], req[k] = a, b
            md, _ = self.run_summarize([off, req])
            self.assertNotIn("Peer authentication off vs require", md, k)
            self.assertIn("Not paired", md, k)
        # two off runs on the same settings: which one pairs is not decided
        md, _ = self.run_summarize([base("off-a", "off"), base("off-b", "off"), base("req", "require")])
        self.assertNotIn("Peer authentication off vs require", md)
        self.assertIn("off-a (off,", md)
        self.assertIn("req (require,", md)

    def test_no_peer_auth_tables_without_policy(self):
        md, rows = self.run_summarize([result("x", 0)])
        self.assertNotIn("Peer authentication", md)
        self.assertIn("pa_caller_tags", rows[0])


def ocp3a_run(seed, sessions=2, resent=0, custody=1, completion=1.0, late=0, delivered=True, resumed=None):
    """An arm_c4 result in the OCP-3 (a) scenario: poor, attach, two seeded
    900 s blackouts; the item got through in session `sessions`, resumed
    mid-item when a later session carried it (unless `resumed` says)."""
    if resumed is None:
        resumed = sessions > 1
    r = result("c4-poor-attach-uuxcomp-like-h1-s%d-rb2-bo900-rs" % seed, late, seed=seed)
    left = [1] * (sessions - 1) + [0] if sessions else [1, 1, 1]
    r.update({"arm": "C4-OCP-0.2", "profile": "poor", "workload": "attach", "hops": 1, "mail_count": 1,
              "completion": completion, "resent_item_bytes_received": resent,
              "blackout_schedule": [{"at": 0.3, "blackout_s": 900}, {"at": 0.7, "blackout_s": 900}],
              "drop": {"blackouts": [{"wall": 1.0}, {"wall": 2.0}]},
              "hop_results": [{"attempts": [{"rc": 0, "items_left": n} for n in left]}],
              "cmp4_check": {"items": [{"fp": "ab" * 32, "object_bytes": 77332,
                                        "delivered": delivered, "message_matches": None,
                                        "custody_records": custody, "mid_item_resumed": resumed}]}})
    return r


class Ocp3a(unittest.TestCase):
    """Station #328 (gate OCP-3 (a)): per-seed check for poor, attach, two
    blackouts, ten seeds; PASS only with a kept, passing run for every seed."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    def test_ten_passing_seeds_pass(self):
        md, _ = self.run_summarize([ocp3a_run(s, sessions=2 + s % 2) for s in range(1, 11)])
        self.assertIn("| 3 | c4-poor-attach-uuxcomp-like-h1-s3-rb2-bo900-rs | 30% 900s, 70% 900s; 2 | 3 | yes | 1 | "
                      "unchanged | 0 | PASS |", md)
        self.assertIn("OCP-3 (a) in S0: 10 seed(s) pass, 0 fail: **PASS**.", md)

    def test_each_failure_is_named_with_its_logs(self):
        runs = [ocp3a_run(s) for s in range(1, 7)]
        runs += [ocp3a_run(7, resent=512), ocp3a_run(8, sessions=0, completion=0.0),
                 ocp3a_run(9, custody=2), ocp3a_run(10, resent=None)]
        md, _ = self.run_summarize(runs)
        self.assertIn("**FAIL**: 512 bytes re-sent |", md)
        self.assertIn("**FAIL**: completion 0%; not through within 3 sessions |", md)
        self.assertIn("**FAIL**: CUSTODY 0 records [2], not one per item |", md)
        self.assertIn("**FAIL**: re-sent bytes unknown (capture did not parse) |", md)
        self.assertIn("Failed: seed 8, logs in `/tmp/s0runs/c4-poor-attach-uuxcomp-like-h1-s8-rb2-bo900-rs/`", md)
        self.assertIn("6 seed(s) pass, 4 fail: **FAIL**.", md)

    def test_a_fourth_session_fails(self):
        r = ocp3a_run(1, sessions=4)
        md, _ = self.run_summarize([r])
        self.assertIn("| 1 | %s | 30%% 900s, 70%% 900s; 2 | 4 | yes | 1 | unchanged | 0 | **FAIL**: not through "
                      "within 3 sessions |" % r["run_id"], md)

    def test_a_blackout_that_did_not_fire_fails(self):
        # planned is not fired: the watcher stops once the call is over
        # (station #555 review)
        r = ocp3a_run(1)
        r["drop"]["blackouts"] = r["drop"]["blackouts"][:1]
        md, _ = self.run_summarize([r])
        self.assertIn("| 1 | %s | 30%% 900s, 70%% 900s; 1 | 2 | yes | 1 | unchanged | 0 | **FAIL**: 1 of 2 "
                      "blackouts fired |" % r["run_id"], md)

    def test_a_run_with_no_resume_fails(self):
        # both blackouts ridden out inside one session (ARQ): nothing resumed,
        # so the run is no evidence for the gate (station #555 review)
        r = ocp3a_run(1, sessions=1)
        md, _ = self.run_summarize([r])
        self.assertIn("| 1 | %s | 30%% 900s, 70%% 900s; 2 | 1 | **no** | 1 | unchanged | 0 | **FAIL**: no mid-item "
                      "resume (no blackout ended a session: use --blackout-s 900) |" % r["run_id"], md)
        self.assertIn("0 seed(s) pass, 1 fail: **FAIL**.", md)

    def test_missing_and_discarded_seeds_are_insufficient(self):
        runs = [ocp3a_run(s) for s in range(1, 9)] + [ocp3a_run(9, late=3)]
        md, _ = self.run_summarize(runs)
        self.assertIn("Discarded (SIM-5, late_blocks 3): seed 9, `c4-poor-attach-uuxcomp-like-h1-s9-rb2-bo900-rs`", md)
        self.assertIn("8 seed(s) pass, 0 fail: **INSUFFICIENT: no kept run for seed(s) 9, 10**.", md)

    def test_other_scenarios_have_no_table(self):
        one_blackout = ocp3a_run(1)
        one_blackout["blackout_schedule"] = one_blackout["blackout_schedule"][:1]
        good = ocp3a_run(2)
        good["profile"] = "good"
        md, _ = self.run_summarize([one_blackout, good, result("x", 0)])
        self.assertNotIn("OCP-3 (a)", md)


def ocp3b_run(seed, sessions=1, resent=0, fired=2, guard=(0, 0), late=0):
    """An arm_c4 result in the OCP-3 (b) scenario (station #275): attach on
    `good`, changing to `poor` at 30% and back to `good` at 70%."""
    r = ocp3a_run(seed, sessions=sessions, resent=resent, late=late, resumed=sessions > 1)
    r.update({"run_id": "c4-good-attach-uuxcomp-like-h1-s%d-pc-poor30-good70-rs" % seed, "profile": "good",
              "blackout_schedule": None, "drop": None,
              "profile_schedule": [{"at": 0.3, "profile": "poor", "No_dBHz": 39.0},
                                   {"at": 0.7, "profile": "good", "No_dBHz": 32.0}],
              "profile_changes": [{"at": 0.3 + 0.4 * i, "profile": p} for i, p in enumerate(["poor", "good"][:fired])],
              "implementation": "rust-station",
              "guard_timeouts": None if guard is None else {"caller": guard[0], "responder": guard[1]}})
    return r


class Ocp3b(unittest.TestCase):
    """Station #275 (gate OCP-3 (b)): per-seed check for attach with the
    profile changing good -> poor -> good, five seeds; the (a) thresholds,
    and no session ended on the idle guard."""

    def run_summarize(self, results):
        return Main.run_summarize(self, results)

    def test_five_passing_seeds_pass(self):
        runs = [ocp3b_run(s, sessions=1 + s % 2) for s in range(1, 6)]
        md, _ = self.run_summarize(runs)
        self.assertIn("Gate OCP-3 (b) (station #275): `attach`, profile `good` → `poor` → `good` during each run, "
                      "5 seeds;", md)
        self.assertIn("| 2 | %s | good, poor at 30%%, good at 70%%; 2 | 1 | 0, 0 | 1 | unchanged | 0 | PASS |"
                      % runs[1]["run_id"], md)
        self.assertIn("| 1 | %s | good, poor at 30%%, good at 70%%; 2 | 2 | 0, 0 | 1 | unchanged | 0 | PASS |"
                      % runs[0]["run_id"], md)
        self.assertIn("OCP-3 (b) in S0: 5 seed(s) pass, 0 fail: **PASS**.", md)
        self.assertNotIn("OCP-3 (a)", md)

    def test_each_failure_is_named(self):
        runs = [ocp3b_run(1, guard=(1, 0)), ocp3b_run(2, guard=(0, 2)), ocp3b_run(3, guard=None),
                ocp3b_run(4, fired=1), ocp3b_run(5, resent=512), ocp3b_run(6, sessions=4)]
        md, _ = self.run_summarize(runs)
        self.assertIn("| 1, 0 | 1 | unchanged | 0 | **FAIL**: 1 session(s) ended on the idle guard |", md)
        self.assertIn("| 0, 2 | 1 | unchanged | 0 | **FAIL**: 2 session(s) ended on the idle guard |", md)
        self.assertIn("| –, – | 1 | unchanged | 0 | **FAIL**: guard timeouts unknown (a side is not Rust, or its "
                      "log was not read) |", md)
        self.assertIn("good, poor at 30%, good at 70%; 1 | 1 | 0, 0 | 1 | unchanged | 0 | **FAIL**: 1 of 2 "
                      "profile changes fired |", md)
        self.assertIn("**FAIL**: 512 bytes re-sent |", md)
        self.assertIn("**FAIL**: not through within 3 sessions |", md)
        self.assertIn("Failed: seed 4, logs in `/tmp/s0runs/%s/`" % runs[3]["run_id"], md)
        self.assertIn("OCP-3 (b) in S0: 0 seed(s) pass, 6 fail: **FAIL**.", md)

    def test_a_python_side_is_no_guard_evidence(self):
        # arm_c4 counts only Rust session summaries, so a Python side's 0
        # proves nothing (#619 review, Codex P2)
        runs = []
        for s, impl in ((1, "rust-caller+python-responder"), (2, "python-caller+rust-responder"),
                        (3, "python-prototype"), (4, None)):
            r = ocp3b_run(s)
            r["implementation"] = impl
            runs.append(r)
        md, _ = self.run_summarize(runs)
        for r, cells in zip(runs, ("0, –", "–, 0", "–, –", "–, –")):
            self.assertIn("| %s | 1 | unchanged | 0 | **FAIL**: guard timeouts unknown" % cells, md)
            self.assertIn("Failed: seed %d," % r["seed"], md)
        self.assertIn("OCP-3 (b) in S0: 0 seed(s) pass, 4 fail: **FAIL**.", md)

    def test_missing_and_discarded_seeds_are_insufficient(self):
        runs = [ocp3b_run(s) for s in (1, 2, 3)] + [ocp3b_run(4, late=2)]
        md, _ = self.run_summarize(runs)
        self.assertIn("Discarded (SIM-5, late_blocks 2): seed 4, `%s`. Run it again." % runs[3]["run_id"], md)
        self.assertIn("OCP-3 (b) in S0: 3 seed(s) pass, 0 fail: **INSUFFICIENT: no kept run for seed(s) 4, 5**.", md)

    def test_other_scenarios_have_no_table(self):
        # a blackout as well, the profile back to something else, another
        # workload, or no change at all: not the (b) scenario
        blackout = ocp3b_run(1)
        blackout["blackout_schedule"] = [{"at": 0.5, "blackout_s": 900}]
        other_end = ocp3b_run(2)
        other_end["profile_schedule"][1]["profile"] = "moderate"
        small = ocp3b_run(3)
        small["workload"] = "small"
        flat = ocp3b_run(4)
        flat["profile_schedule"] = None
        md, _ = self.run_summarize([blackout, other_end, small, flat])
        self.assertNotIn("OCP-3 (b)", md)



class Ocp3Gate(unittest.TestCase):
    """Station #623: with --gate-ocp3 the job fails on an OCP-3 FAIL, and
    only on a FAIL. A missing seed is not a failure of the code under test."""

    def gate(self, results, *extra):
        with tempfile.TemporaryDirectory() as d:
            for r in results:
                with open(os.path.join(d, r["run_id"] + ".json"), "w") as f:
                    json.dump(r, f)
            return subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d, "--gate-ocp3"]
                                  + list(extra), capture_output=True, text=True)

    def test_an_ocp3a_fail_exits_1_naming_the_seed_and_run(self):
        runs = [ocp3a_run(s) for s in range(1, 10)] + [ocp3a_run(10, resent=512)]
        p = self.gate(runs)
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertIn("OCP-3 (a) in S0: 9 seed(s) pass, 1 fail: **FAIL**.", p.stderr)
        self.assertIn("Failed: seed 10, logs in `/tmp/s0runs/%s/`" % runs[9]["run_id"], p.stderr)
        self.assertIn("Gate OCP-3: **FAIL** (OCP-3 (a)). The job fails.", p.stderr)
        # the Markdown on stdout is the same as without the flag
        self.assertIn("**FAIL**: 512 bytes re-sent |", p.stdout)

    def test_an_ocp3b_fail_exits_1(self):
        runs = [ocp3b_run(s) for s in range(1, 5)] + [ocp3b_run(5, guard=(1, 0))]
        p = self.gate(runs)
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertIn("Failed: seed 5, logs in `/tmp/s0runs/%s/`" % runs[4]["run_id"], p.stderr)
        self.assertIn("Gate OCP-3: **FAIL** (OCP-3 (b)). The job fails.", p.stderr)

    def test_a_fail_with_a_pass_still_exits_1(self):
        runs = [ocp3a_run(s) for s in range(1, 11)] + [ocp3b_run(1, fired=1)]
        p = self.gate(runs)
        self.assertEqual(p.returncode, 1, p.stderr)
        self.assertIn("OCP-3 (a) in S0: 10 seed(s) pass, 0 fail: **PASS**.", p.stderr)
        self.assertIn("Gate OCP-3: **FAIL** (OCP-3 (b)).", p.stderr)

    def test_insufficient_exits_0_with_its_line(self):
        runs = [ocp3b_run(s) for s in (1, 2, 3)] + [ocp3b_run(4, late=2)]
        p = self.gate(runs)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("**INSUFFICIENT: no kept run for seed(s) 4, 5**.", p.stderr)
        self.assertIn("Gate OCP-3: no FAIL (OCP-3 (b) INSUFFICIENT: no kept run for seed(s) 4, 5).", p.stderr)

    def test_pass_exits_0(self):
        runs = [ocp3a_run(s) for s in range(1, 11)] + [ocp3b_run(s) for s in range(1, 6)]
        p = self.gate(runs)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Gate OCP-3: no FAIL (OCP-3 (a) PASS; OCP-3 (b) PASS).", p.stderr)

    def test_no_run_in_the_scenario_exits_0(self):
        p = self.gate([result("x", 0)])
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("Gate OCP-3: no run in the OCP-3 (a) or (b) scenario.", p.stderr)
        self.assertNotIn("OCP-3 (a) in S0", p.stdout)

    def test_without_the_flag_a_fail_exits_0(self):
        with tempfile.TemporaryDirectory() as d:
            r = ocp3b_run(1, guard=(1, 0))
            with open(os.path.join(d, r["run_id"] + ".json"), "w") as f:
                json.dump(r, f)
            p = subprocess.run([sys.executable, os.path.join(HERE, "summarize.py"), d],
                               capture_output=True, text=True)
        self.assertEqual(p.returncode, 0, p.stderr)
        self.assertIn("**FAIL**.", p.stdout)
        self.assertNotIn("Gate OCP-3:", p.stderr)

class ItemsFromBinary(unittest.TestCase):
    """station #128: with --ocp-bin, a row says where its v2 bytes came from,
    the report labels modeled rows, and the round trip parses the queued item.
    A stand-in for `oceanmail-ocp enqueue` keeps v1 for the first mail."""

    def run_items(self, fake):
        with mock.patch.object(summarize, "ocp_enqueue_item", fake):
            return summarize.items_report([1], "/opt/bin/oceanmail-ocp")

    def test_v1_kept_by_the_binary_is_a_modeled_row(self):
        first = corpus.workload("small", 1)[0]

        def enqueue(ocp_bin, m, sender, rcpts):
            return corpus.mail_item(m, 1 if m == first else 2, sender, rcpts)

        rows, summary, md = self.run_items(enqueue)
        modeled = [r for r in rows if r["v2_source"] == "model"]
        self.assertEqual(len(modeled), 1)
        self.assertEqual((modeled[0]["workload"], modeled[0]["queued_version"]), ("small", 1))
        self.assertTrue(all(r["v2_source"] == "binary" for r in rows if r is not modeled[0]))
        self.assertEqual((summary["small"]["v2_modeled"], summary["medium"]["v2_modeled"]), (1, 0))
        self.assertIn("except 1 of %d items, which the binary queued as v1" % len(rows), md)
        self.assertTrue(summary["small"]["round_trip_ok"])

    def test_round_trip_parses_the_queued_item(self):
        def enqueue(ocp_bin, m, sender, rcpts):
            return corpus.mail_item(m, 1, sender, rcpts) + b"x"   # not the corpus mail

        rows, summary, md = self.run_items(enqueue)
        self.assertFalse(any(r["round_trip_ok"] for r in rows))
        self.assertIn("**FAIL**", md)

    def test_all_binary_and_model_only_reports(self):
        rows, _, md = self.run_items(lambda b, m, s, r: corpus.mail_item(m, 2, s, r))
        self.assertTrue(all(r["v2_source"] == "binary" for r in rows))
        self.assertIn("v2 items from: Station binary `oceanmail-ocp enqueue`. ", md)
        rows, summary, md = summarize.items_report([1])
        self.assertTrue(all(r["v2_source"] == "model" for r in rows))
        self.assertEqual(summary["small"]["v2_modeled"], summary["small"]["items"])


class Cmp2Envelope(unittest.TestCase):
    """station #550 (ruling A): CMP-2 leaves the item's envelope lines out
    of the v2 side, keeps the magic line, and still reports the ratios with
    the envelope."""

    def test_envelope_is_the_from_and_rcpt_lines(self):
        m = corpus.workload("small", 1)[0]
        for version in (1, 2):
            item = corpus.mail_item(m, version, "a@b.example", ("c@d.example", "e@f.example"))
            self.assertEqual(summarize.envelope_bytes(item),
                             len("from a@b.example\nrcpt c@d.example\nrcpt e@f.example\n"))
        self.assertEqual(summarize.envelope_bytes(corpus.mail_item(m, 2, None, ("c@d.example",))),
                         len("from <>\nrcpt c@d.example\n"))

    def test_rows_and_summary_carry_both_ratios(self):
        rows, summary, md = summarize.items_report([1])
        env = len("from %s\n" % corpus.ITEM_SENDER) + sum(len("rcpt %s\n" % r) for r in corpus.ITEM_RCPTS)
        for r in rows:
            self.assertEqual(r["envelope_bytes"], env)
            self.assertAlmostEqual(r["v2_less_envelope_over_uuxcomp"],
                                   (r["v2_item_bytes"] - env) / r["uuxcomp_like_bytes"])
            self.assertAlmostEqual(r["v2_less_envelope_over_like_for_like"],
                                   (r["v2_item_bytes"] - env) / r["like_for_like_bytes"])
            self.assertLess(r["v2_less_envelope_over_uuxcomp"], r["v2_over_uuxcomp"])
        small = [r for r in rows if r["workload"] == "small"]
        s = summary["small"]
        self.assertEqual(s["max_v2_less_envelope_over_uuxcomp"],
                         max(r["v2_less_envelope_over_uuxcomp"] for r in small))
        self.assertEqual(s["max_v2_over_uuxcomp"], max(r["v2_over_uuxcomp"] for r in small))
        self.assertEqual(s["mean_envelope_bytes"], env)
        self.assertIn("| v2 - envelope / uuxcomp_like max | CMP-2 (<= 105%) |", md)
        self.assertIn("| with envelope: v2 / uuxcomp_like max | with envelope: v2 / like-for-like max |", md)
        self.assertIn("| of which envelope |", md)

    def test_the_bar_applies_without_the_envelope(self):
        # Items 1% over the baseline once their envelope is left out, and far
        # over it with the envelope: CMP-2 passes, the old ratio is reported.
        def rows(seeds, ocp_bin=None):
            out = []
            for i, w in enumerate(("small", "medium")):
                v2, env = 400, 80
                base = (v2 - env) / 1.01
                out.append({
                    "workload": w, "seed": 1, "index": i, "message_bytes": 900,
                    "v1_item_bytes": 1000, "v2_item_bytes": v2, "v2_source": "model",
                    "queued_item_bytes": v2, "queued_version": 2,
                    "uuxcomp_like_bytes": base, "v2_over_uuxcomp": v2 / base,
                    "like_for_like_bytes": base, "v2_over_like_for_like": v2 / base,
                    "envelope_bytes": env,
                    "v2_less_envelope_over_uuxcomp": (v2 - env) / base,
                    "v2_less_envelope_over_like_for_like": (v2 - env) / base,
                    "item_header_bytes": env + 18, "kept_headers_bytes": 0, "other_bytes": 0,
                    "xz_container_bytes": 60, "round_trip_ok": True})
            return out

        with mock.patch.object(summarize, "item_sizes", rows):
            _, summary, md = summarize.items_report([1])
        self.assertIn("| small | 1 | 1 | 1000.0 | 400.0 | 400.0 | 60.0% | pass | 1.010 | pass | 1.010 | pass "
                      "| 1.262 | 1.262 | pass |", md)
        self.assertNotIn("**MISS**", md)
        self.assertGreater(summary["small"]["max_v2_over_uuxcomp"], summarize.CMP2_BAR)


if __name__ == "__main__":
    unittest.main()
