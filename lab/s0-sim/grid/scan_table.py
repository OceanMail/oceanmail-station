#!/usr/bin/env python3
"""Tables for SCAN.md from scan.py results (#873). SIMULATOR evidence only.

scan_table.py RESULTS.jsonl

Uses the summary, idle and busy rows with late_blocks 0 (SIM-5) and the
per-call rows of the same tags. The limit is 60 s on good and moderate and
120 s on poor and tier01. "keyups95" and "air95" are the key-ups and airtime
by which 95 % of the callers were heard; "-" when fewer than 95 % were heard."""
import json, math, sys

LIMIT = {"good": 60, "moderate": 60, "poor": 120, "tier01": 120}
SUMMARY = ("oceanmail-s0-scan-summary-1", "oceanmail-s0-scan-idle-1", "oceanmail-s0-scan-busy-1")


def load(path):
    """Each run writes its per-call rows, from call 0, then its summary
    row. A run that was repeated (late, or cut off and started again) has
    its own rows, so the per-call rows are taken from the attempt whose
    summary is kept, and an attempt with no summary is dropped. A later
    summary of the same tag replaces an earlier one."""
    rows, calls, pending = {}, {}, {}
    for line in open(path):
        d = json.loads(line)
        if d.get("schema") == "oceanmail-s0-scan-1":
            if d["call"] == 0:  # a new attempt: drop one that never finished
                pending[d["tag"]] = []
            pending.setdefault(d["tag"], []).append(d)
        elif d.get("schema") in SUMMARY:
            run = pending.pop(d["tag"], [])
            if d.get("late_blocks") == 0:
                rows[d["tag"]] = d
                calls[d["tag"]] = run
    return rows, calls


def pct(xs, q):
    """Nearest-rank percentile; inf when the rank falls on a miss."""
    if not xs:
        return math.inf
    xs = sorted(xs)
    return xs[max(0, math.ceil(q * len(xs)) - 1)]


def fmt(x):
    return "-" if x == math.inf else "%g" % round(x, 1)


def main():
    rows, calls = load(sys.argv[1])
    print("| tag | heard | within limit | median s | p95 s | never stopped | stopped, no decode | answered | keyups95 | air95 s |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for tag, d in sorted(rows.items()):
        if d["schema"] != SUMMARY[0]:
            continue
        cs = calls.get(tag, [])
        lim = LIMIT[d["profile"]]
        t = [c["time_to_heard_s"] if c["heard"] else math.inf for c in cs]
        k = [c["keyups_before_heard"] if c["heard"] else math.inf for c in cs]
        a = [c["airtime_before_heard_s"] if c["heard"] else math.inf for c in cs]
        within = sum(1 for x in t if x <= lim)
        print("| %s | %d/%d | %d %% | %s | %s | %s | %s | %s | %s | %s |" % (
            tag, d["heard"], d["calls"], round(100 * within / max(1, len(cs))),
            fmt(pct(t, 0.5)), fmt(pct(t, 0.95)), d["never_stopped"], d["stopped_no_decode"],
            "-" if d.get("answered") is None else d["answered"], fmt(pct(k, 0.95)), fmt(pct(a, 0.95))))
    print()
    print("| tag | false stops | share of scan time | on noise | on voice |")
    print("|---|---|---|---|---|")
    for tag, d in sorted(rows.items()):
        if d["schema"] == SUMMARY[1]:
            print("| %s | %d | %d %% | %d | %d |" % (tag, d["false_stops"], round(100 * d["false_stop_share"]),
                                                 d["stops_on_noise"], d["stops_on_voice"]))
    print()
    print("| tag | sessions | stops on busy | held s | max hold s | heard a CALL | heard a frame | stops elsewhere | scanner keyed s |")
    print("|---|---|---|---|---|---|---|---|---|")
    for tag, d in sorted(rows.items()):
        if d["schema"] == SUMMARY[2]:
            print("| %s | %d | %d | %g | %g | %d | %d | %d | %g |" % (
                tag, d["sessions"], d["stops_on_busy"], d["held_on_busy_s"], d["max_hold_s"],
                d["stops_heard_a_call"], d["stops_heard_a_frame"], d["stops_elsewhere"], d["scanner_keyed_s"]))


if __name__ == "__main__":
    main()
