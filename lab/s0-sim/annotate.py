#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Print S0 per-run results as GitHub Actions notice annotations.

  annotate.py RESULTS_DIR --job NAME [--max 10]

One `::notice` per result row, titled by job, scenario and seed, with the
row's completion, airtime or delivered rate, and late_blocks (station #357).
Annotations can be read from the check run (`check-runs/<id>/annotations`)
without the job log or the artifacts.

GitHub keeps only a few annotations per step, so at most `--max` are
printed: past that, the last one is a summary of the rows left over
(count, completion range, late_blocks total and their run ids), so no row
is lost without a word. Each message is kept under MESSAGE_MAX characters.

Reads the same files as summarize.py: `*.json` in RESULTS_DIR with schema
oceanmail-s0-result-1 (arms) or oceanmail-s0-calls-1 (call-cost and
contention), and oceanmail-s0-preempt-1 (arm_preempt.py, station #690).
Other files are skipped. With no rows at all it says so in one
notice. All numbers are SIMULATOR results. Always exits 0: annotations
report, they never fail a job.
"""
import argparse
import glob
import json
import os
import sys

RESULT_SCHEMA = "oceanmail-s0-result-1"
CALLS_SCHEMA = "oceanmail-s0-calls-1"
PREEMPT_SCHEMA = "oceanmail-s0-preempt-1"
MESSAGE_MAX = 900
TITLE_MAX = 120


def esc_data(s):
    return s.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A")


def esc_prop(s):
    return esc_data(s).replace(":", "%3A").replace(",", "%2C")


def clip(s, n):
    return s if len(s) <= n else s[:n - 1] + "…"


def num(x, d=1):
    return "–" if x is None else "%.*f" % (d, x)


def pct(x):
    return "–" if x is None else "%.0f%%" % (100 * x)


def late_blocks(r):
    if r.get("schema") in (CALLS_SCHEMA, PREEMPT_SCHEMA) and r.get("late_blocks") is not None:
        return r["late_blocks"]
    return (r.get("sim_final") or {}).get("late_blocks")


def scenario(r):
    if r.get("schema") == PREEMPT_SCHEMA:
        return "preempt %s v%s" % (r.get("profile", "?"), r.get("max_version", "?"))
    if r.get("schema") == CALLS_SCHEMA:
        if r.get("scenario") == "contention":
            return "contention b%s %s bo%s" % (
                r.get("boats", "?"), "hidden" if r.get("hidden_boats") else "audible",
                num(r.get("backoff_s"), 0))
        snr = (r.get("profile_def") or {}).get("target_inburst_snr3k_db")
        return "%s %s snr%s" % (r.get("scenario", "calls"), r.get("profile", "?"), num(snr, 0))
    s = "%s %s/%s" % (r.get("arm", "?"), r.get("profile", "?"), r.get("workload", "?"))
    if r.get("return_workload"):
        s += "+ret-" + r["return_workload"]
    if r.get("hops") not in (None, 1):
        s += " h%s" % r["hops"]
    if r.get("drop_at"):
        s += " drop%d%%" % int(r["drop_at"] * 100)
        if r.get("blackout_s") not in (None, 240):
            s += " bo%s" % r["blackout_s"]
    return s


def row_message(r):
    lb = late_blocks(r)
    late = "late_blocks %s" % ("–" if lb is None else lb)
    if lb:
        late += " (discarded, SIM-5)"
    if r.get("schema") == PREEMPT_SCHEMA:
        parts = ["end %s in %s" % (r.get("end", "–"), r.get("phase") or "–"),
                 "claim to DISCONNECTED %s s" % num(r.get("claim_to_disconnected_s")),
                 "Mercury buffer at claim %s B" % r.get("mercury_buffer_at_claim", "–"),
                 "resume: %s" % r.get("resume", "–"),
                 "deliveries %s" % r.get("deliveries", "–")]
    elif r.get("schema") == CALLS_SCHEMA:
        if r.get("scenario") == "contention":
            parts = ["completed %s of %s in window" % (r.get("completed_sessions_in_window", "–"), r.get("boats", "–")),
                     "airtime %s s" % num(r.get("airtime_total_s")),
                     "wasted %s s" % num(r.get("wasted_airtime_s")),
                     "first connect %s s" % num(r.get("time_to_first_connect_s"))]
        else:
            parts = ["connected %s of %s" % (r.get("calls_connected", "–"), r.get("calls_made", "–")),
                     "miss %s" % pct(r.get("miss_rate")),
                     "connect median %s s" % num(r.get("connect_s_median")),
                     "airtime/connected call %s s" % num(r.get("caller_airtime_s_per_connected_call_median"))]
    else:
        parts = ["completion %s" % pct(r.get("completion"))]
        if r.get("return_workload"):
            parts.append("return %s" % pct(r.get("return_completion")))
        parts += ["airtime %s s" % num((r.get("total") or {}).get("airtime_total_s")),
                  "%s s/delivered KB" % num(r.get("airtime_s_per_delivered_kb"), 2)]
        attempts = None
        if r.get("hop_results"):
            attempts = len((r["hop_results"][0] or {}).get("attempts") or [])
        if attempts:
            parts.append("sessions %d" % attempts)
    return "; ".join(parts + [late, "run %s" % r.get("run_id", "?")])


def load_rows(results_dir):
    rows = []
    for path in sorted(glob.glob(os.path.join(results_dir, "*.json"))):
        try:
            with open(path) as fh:
                r = json.load(fh)
        except (OSError, ValueError) as e:
            print("annotate: skipping %s: %s" % (path, e), file=sys.stderr)
            continue
        if not isinstance(r, dict) or r.get("schema") not in (RESULT_SCHEMA, CALLS_SCHEMA, PREEMPT_SCHEMA):
            continue
        rows.append(r)
    rows.sort(key=lambda r: (scenario(r), r.get("seed") or 0, r.get("run_id") or ""))
    return rows


def summary_message(rest):
    comps = [r["completion"] for r in rest if r.get("schema") == RESULT_SCHEMA and r.get("completion") is not None]
    lbs = [late_blocks(r) or 0 for r in rest]
    parts = ["%d more rows not annotated (per-step cap)" % len(rest)]
    if comps:
        parts.append("completion %s to %s" % (pct(min(comps)), pct(max(comps))))
    parts.append("late_blocks total %d in %d runs" % (sum(lbs), sum(1 for x in lbs if x)))
    head = "; ".join(parts) + "; runs: "
    ids, room = [], MESSAGE_MAX - len(head)
    for i, r in enumerate(rest):
        rid = str(r.get("run_id", "?"))
        tail = ", +%d more (see summarize.py output)" % (len(rest) - i)
        if len(", ".join(ids + [rid])) + len(tail) > room:
            ids.append(tail.lstrip(", "))
            break
        ids.append(rid)
    return head + ", ".join(ids)


def annotations(rows, job, cap):
    """The (title, message) pairs to print, at most `cap` of them."""
    if not rows:
        return [("s0 %s" % job, "no S0 result rows found (the run wrote no result file)")]
    shown = rows if len(rows) <= cap else rows[:cap - 1]
    out = [("s0 %s %s s%s" % (job, scenario(r), r.get("seed", "?")), row_message(r)) for r in shown]
    if len(rows) > len(shown):
        out.append(("s0 %s summary" % job, summary_message(rows[len(shown):])))
    return out


def main():
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("results_dir")
    p.add_argument("--job", required=True, help="job name for the titles, e.g. matrix-good-0")
    p.add_argument("--max", type=int, default=10, help="annotations at most (GitHub's per-step cap)")
    a = p.parse_args()
    cap = max(1, a.max)
    for title, msg in annotations(load_rows(a.results_dir), a.job, cap):
        print("::notice title=%s::%s" % (esc_prop(clip(title, TITLE_MAX)), esc_data(clip(msg, MESSAGE_MAX))))
    return 0


if __name__ == "__main__":
    sys.exit(main())
