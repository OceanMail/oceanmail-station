#!/usr/bin/env python3
"""Own TX time from Mercury's PTT lines against the simulator's airtime
(station #689 brief, OCP Q76; station #715). SIMULATOR evidence (S0), not
on-air evidence.

For every run result (``<stem>.json``) under the given directories, sums each
node's ``PTT ON`` -> ``PTT OFF`` intervals in its TNC control log
(``ctl-<stem>-tnc-<node>-ctl.log``, the lab's timestamped copy of the
control port) and puts the sum beside the sim's ``airtime_s`` for that node.
A ``PTT ON`` still open at the end of the log is closed at its last line.

    python3 lab/s0-sim/ptt_airtime.py DIR [DIR ...] [--json]
"""
import argparse
import glob
import json
import os
import re
import sys

_CTL_LINE = re.compile(r"^(\d+(?:\.\d+)?) (up|down) (.*)$")


def ptt_sum(path):
    """(seconds keyed, keydowns) from one control log."""
    keyed, total, keydowns, last = None, 0.0, 0, None
    with open(path, errors="replace") as f:
        for ln in f:
            m = _CTL_LINE.match(ln.rstrip("\n"))
            if not m:
                continue
            t, d, line = float(m.group(1)), m.group(2), m.group(3).strip()
            last = t
            if d != "down":
                continue
            if line == "PTT ON":
                keydowns += 1
                keyed = t
            elif line == "PTT OFF" and keyed is not None:
                total += t - keyed
                keyed = None
    if keyed is not None and last is not None:
        total += last - keyed
    return total, keydowns


def station_runs(dirs):
    """One row per (run, node): the PTT sum beside the sim's airtime."""
    rows = []
    for d in dirs:
        for res in sorted(glob.glob(os.path.join(d, "**", "*.json"), recursive=True)):
            stem = os.path.basename(res)[:-len(".json")]
            try:
                with open(res) as f:
                    r = json.load(f)
            except (OSError, ValueError):
                continue
            air = (r.get("total") or {}).get("airtime_s") if isinstance(r, dict) else None
            if not air:
                continue
            for node, sim in sorted(air.items()):
                ctl = os.path.join(os.path.dirname(res), "ctl-%s-tnc-%s-ctl.log" % (stem, node))
                if not os.path.exists(ctl):
                    continue
                ptt, keydowns = ptt_sum(ctl)
                err = ptt - sim
                rows.append({"run": stem, "node": node, "ptt_s": round(ptt, 2), "keydowns": keydowns,
                             "sim_airtime_s": sim, "diff_s": round(err, 2),
                             "diff_pct": round(100.0 * err / sim, 2) if sim else None})
    return rows


def summary(rows):
    abs_s = [abs(x["diff_s"]) for x in rows]
    pct = [abs(x["diff_pct"]) for x in rows if x["diff_pct"] is not None]
    return {"station_runs": len(rows), "runs": len({x["run"] for x in rows}),
            "mean_abs_err_s": round(sum(abs_s) / len(abs_s), 2) if abs_s else None,
            "max_abs_err_s": round(max(abs_s), 2) if abs_s else None,
            "mean_abs_err_pct": round(sum(pct) / len(pct), 2) if pct else None,
            "max_abs_err_pct": round(max(pct), 2) if pct else None,
            "keydowns_min": min((x["keydowns"] for x in rows), default=None),
            "keydowns_max": max((x["keydowns"] for x in rows), default=None)}


def main(argv=None):
    p = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    p.add_argument("dirs", nargs="+", help="directories holding run results and their ctl logs")
    p.add_argument("--json", action="store_true", help="print every row as JSON")
    a = p.parse_args(argv)
    rows = station_runs(a.dirs)
    if a.json:
        print(json.dumps({"rows": rows, "summary": summary(rows)}, indent=1))
        return 0
    for x in rows:
        print("%-48s %-3s ptt %9.2f s  sim %9.2f s  %+6.2f s %+6.2f %%  keydowns %d" % (
            x["run"], x["node"], x["ptt_s"], x["sim_airtime_s"], x["diff_s"], x["diff_pct"] or 0, x["keydowns"]))
    print(json.dumps(summary(rows)))
    return 0


if __name__ == "__main__":
    sys.exit(main())
