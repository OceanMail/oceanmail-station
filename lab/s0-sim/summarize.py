#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Summarize S0 per-run JSON results into a CSV and Markdown tables.

  summarize.py RESULTS_DIR [--csv out.csv] [--md out.md]

All numbers are SIMULATOR results (evidence_level=SIMULATOR). The Markdown
says so in its first line.

A run whose simulator fell behind real time (`sim_final.late_blocks > 0`) is
discarded: it is left out of the CSV and every table, and the Markdown lists it
under "Discarded runs" (pre-RF gate SIM-5).

Arm results (schema oceanmail-s0-result-1) fill the CSV and the arm tables.
Calling and contention results (oceanmail-s0-calls-1, arm_calls.py) get
their own tables after those, under the same SIM-5 rule. A file with any
other schema is skipped, with one line on stderr naming it.
"""
import argparse
import csv
import glob
import json
import os
import statistics
import sys
from collections import defaultdict

RESULT_SCHEMA = "oceanmail-s0-result-1"
CALLS_SCHEMA = "oceanmail-s0-calls-1"


def pct(vals, q):
    vals = sorted(vals)
    if not vals:
        return None
    k = (len(vals) - 1) * q
    lo, hi = int(k), min(int(k) + 1, len(vals) - 1)
    return vals[lo] + (vals[hi] - vals[lo]) * (k - lo)


def fmt(x, d=1):
    return "–" if x is None else ("%.*f" % (d, x))


def late_blocks(r):
    """The run's `sim_final.late_blocks`, or None if the result has none."""
    return (r.get("sim_final") or {}).get("late_blocks")


def split_late(runs):
    """(kept, discarded): a run with late_blocks > 0 fell behind real time and
    is discarded (gate SIM-5). A result without late_blocks is kept."""
    kept, late = [], []
    for r in runs:
        (late if (late_blocks(r) or 0) > 0 else kept).append(r)
    return kept, late


def discarded_md(late):
    """Markdown lines naming the discarded runs, or [] when there are none."""
    if not late:
        return []
    out = ["", "Discarded runs: %d run(s) fell behind real time (late_blocks > 0) and are left out "
           "of every table and the CSV (gate SIM-5):" % len(late), "",
           "| Run | late_blocks | max_late_ms |", "|---|---|---|"]
    for r in sorted(late, key=lambda x: x["run_id"]):
        out.append("| %s | %d | %s |" % (r["run_id"], late_blocks(r),
                                         fmt((r.get("sim_final") or {}).get("max_late_ms"))))
    return out


def calls_tables(calls):
    """Markdown lines for call-cost and contention results (arm_calls.py,
    schema oceanmail-s0-calls-1); none when there are none."""
    out = []
    cost = sorted((r for r in calls if r.get("scenario") == "call-cost"),
                  key=lambda r: (r["profile"], -(r["profile_def"]["target_inburst_snr3k_db"]), r["seed"]))
    if cost:
        out += ["", "Connect-call cost (Mercury CONNECT, no mail; connect time in virtual seconds):", "",
                "| Profile | In-burst SNR3k dB | Seed | Calls | Connected | Miss rate | Connect s median | p90 | "
                "Caller airtime s / connected call | Shore airtime s / connected call | "
                "Caller airtime s / missed call | Half-open | Late blocks |",
                "|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for r in cost:
            snr = r["profile_def"]["target_inburst_snr3k_db"]
            out.append("| %s | %s%s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |" % (
                r["profile"], fmt(snr), " (set)" if r["profile_def"].get("snr_overridden") else "", r["seed"],
                r.get("calls_made", "–"), r.get("calls_connected", "–"),
                "–" if r.get("miss_rate") is None else "%.0f%%" % (100 * r["miss_rate"]),
                fmt(r.get("connect_s_median")), fmt(r.get("connect_s_p90")),
                fmt(r.get("caller_airtime_s_per_connected_call_median")),
                fmt(r.get("shore_airtime_s_per_connected_call_median")),
                fmt(r.get("caller_airtime_s_per_missed_call_median")),
                r.get("half_open_calls", "–"), r.get("late_blocks", "–")))
    cont = sorted((r for r in calls if r.get("scenario") == "contention"),
                  key=lambda r: (r["profile"], r["boats"], r["hidden_boats"], r["backoff_s"], r["seed"]))
    if cont:
        out += ["", "Window contention (N boats, one small mail each, one shore Station, one window):", "",
                "| Profile | Boats | Boats hear each other | Backoff s | Window s | Seed | Completed in window | "
                "After window | First connect s | All completed s | Call attempts | Airtime s | "
                "Wasted airtime s | Late blocks |",
                "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for r in cont:
            out.append("| %s | %s | %s | %s | %s | %s | %s of %s | %s | %s | %s | %s | %s | %s | %s |" % (
                r["profile"], r["boats"], "no" if r["hidden_boats"] else "yes", fmt(r["backoff_s"], 0),
                fmt(r["window_s"], 0), r["seed"], r.get("completed_sessions_in_window", "–"), r["boats"],
                r.get("sessions_completed_after_window", "–"), fmt(r.get("time_to_first_connect_s")),
                fmt(r.get("time_to_all_completed_s")), r.get("call_attempts_total", "–"),
                fmt(r.get("airtime_total_s")), fmt(r.get("wasted_airtime_s")), r.get("late_blocks", "–")))
    return out


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dir")
    p.add_argument("--csv")
    p.add_argument("--md")
    a = p.parse_args()
    runs, calls = [], []
    for f in sorted(glob.glob(os.path.join(a.dir, "*.json"))):
        with open(f) as fh:
            r = json.load(fh)
        schema = r.get("schema") if isinstance(r, dict) else None
        if schema not in (RESULT_SCHEMA, CALLS_SCHEMA):
            print("summarize.py: skipped %s (schema %r)" % (f, schema), file=sys.stderr)
            continue
        assert r.get("evidence_level") == "SIMULATOR"
        (runs if schema == RESULT_SCHEMA else calls).append(r)
    runs, late = split_late(runs)
    # arm_calls.py records sim_final.late_blocks too: same SIM-5 rule
    calls, late_calls = split_late(calls)
    late += late_calls
    rows = []
    for r in runs:
        rows.append({
            "run_id": r["run_id"], "arm": r["arm"], "profile": r["profile"], "workload": r["workload"],
            "seed": r["seed"], "drop_at": r.get("drop_at"), "mails": r["mail_count"],
            "payload_bytes": r["payload_bytes"], "object_bytes": r["object_bytes"],
            "completion": r.get("completion"), "duplicates": r.get("duplicates"),
            "airtime_total_s": (r.get("total") or {}).get("airtime_total_s"),
            "occupancy_s": r.get("occupancy_s"),
            "airtime_s_per_kb": r.get("airtime_s_per_delivered_kb"),
            "occupancy_s_per_kb": r.get("occupancy_s_per_delivered_kb"),
            "tnc_up_per_object": r.get("tnc_up_per_object"),
            "tnc_up_total": r.get("tnc_bytes_up_total"),
            # absent in results written before station #114: shown as "–"
            "resent_item_bytes_received": r.get("resent_item_bytes_received"),
            "attempts": len((r.get("hop_results") or [{}])[0].get("attempts", [])) if r.get("hop_results") else None,
            "late_blocks": late_blocks(r),
        })
    if a.csv and rows:
        with open(a.csv, "w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
            w.writeheader()
            w.writerows(rows)
    groups = defaultdict(list)
    for r in rows:
        if r["drop_at"]:
            continue
        groups[(r["arm"], r["profile"], r["workload"])].append(r)
    out = ["**SIMULATOR RESULTS (S0, no radio). Not on-air evidence.**", "",
           "| Arm | Profile | Workload | n | Completion | Airtime s/KB median | p90 | Channel-occupancy s/KB median | TNC bytes / object bytes |",
           "|---|---|---|---|---|---|---|---|---|"]
    order = {"good": 0, "moderate": 1, "poor": 2, "awgn-clean": -1}
    for (arm, prof, wl), rs in sorted(groups.items(), key=lambda kv: (kv[0][0], order.get(kv[0][1], 9), kv[0][2])):
        comp = sum(x["completion"] or 0 for x in rs) / len(rs)
        air = [x["airtime_s_per_kb"] for x in rs if x["airtime_s_per_kb"] is not None]
        occ = [x["occupancy_s_per_kb"] for x in rs if x["occupancy_s_per_kb"] is not None]
        ovh = [x["tnc_up_per_object"] for x in rs if x["tnc_up_per_object"] is not None]
        out.append("| %s | %s | %s | %d | %.0f%% | %s | %s | %s | %s |" % (
            arm, prof, wl, len(rs), 100 * comp, fmt(pct(air, .5)), fmt(pct(air, .9)), fmt(pct(occ, .5)),
            fmt(pct(ovh, .5), 3) if ovh else "–"))
    # mixed workload: per (arm, profile, seed) sum airtime / sum delivered KB over all four workloads
    mixed = defaultdict(lambda: defaultdict(lambda: [0.0, 0.0, 0]))
    for r in runs:
        if r.get("drop_at") or r.get("completion") is None:
            continue
        key = (r["arm"], r["profile"])
        m = mixed[key][r["seed"]]
        air = (r.get("total") or {}).get("airtime_total_s")
        if air is None:
            continue
        m[0] += air
        m[1] += (r.get("delivered_payload_bytes") or (r["payload_bytes"] if r.get("completion") == 1.0 else 0)) / 1024.0
        m[2] += 1
    out += ["", "Mixed workload (small + medium + attach + burst20 per seed; airtime summed over all four, divided by delivered KB):", "",
            "| Arm | Profile | seeds with all 4 workloads | Mixed airtime s/KB median | min | max |", "|---|---|---|---|---|---|"]
    for (arm, prof), seeds in sorted(mixed.items(), key=lambda kv: (kv[0][0], order.get(kv[0][1], 9))):
        vals = [v[0] / v[1] for v in seeds.values() if v[2] == 4 and v[1] > 0]
        out.append("| %s | %s | %d | %s | %s | %s |" % (arm, prof, len(vals), fmt(pct(vals, .5), 2),
                                                        fmt(min(vals), 2) if vals else "–",
                                                        fmt(max(vals), 2) if vals else "–"))
    drops = [r for r in rows if r["drop_at"]]
    for r in drops:
        base = [x["tnc_up_total"] for x in rows if not x["drop_at"] and x["arm"] == r["arm"]
                and x["profile"] == r["profile"] and x["workload"] == r["workload"] and x["completion"] == 1.0
                and x["tnc_up_total"]]
        # TNC writes, not air: includes bytes Mercury discarded on link loss
        r["tnc_write_excess_bytes"] = (r["tnc_up_total"] - statistics.median(base)) if base and r["tnc_up_total"] else None
        r["baseline_n"] = len(base)
    if drops:
        out += ["", "Forced drop during the 100 KB attachment (channel blacked out until the session dropped):", "",
                "| Arm | Profile | Drop at | Seed | Completion | Extra TNC bytes written vs no-drop median | "
                "Item bytes the receiver got twice | Attempts | Duplicates |",
                "|---|---|---|---|---|---|---|---|---|"]
        for r in sorted(drops, key=lambda x: (x["arm"], x["drop_at"], x["seed"])):
            out.append("| %s | %s | %d%% | %d | %.0f%% | %s | %s | %s | %s |" % (
                r["arm"], r["profile"], int(r["drop_at"] * 100), r["seed"], 100 * (r["completion"] or 0),
                r["tnc_write_excess_bytes"],
                "–" if r["resent_item_bytes_received"] is None else r["resent_item_bytes_received"],
                r["attempts"], r["duplicates"]))
    out += calls_tables(calls)
    out += discarded_md(late)
    md = "\n".join(out) + "\n"
    if a.md:
        with open(a.md, "w") as f:
            f.write(md)
    print(md)


if __name__ == "__main__":
    main()
