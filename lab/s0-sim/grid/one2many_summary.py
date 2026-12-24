#!/usr/bin/env python3
"""Summarise one2many_sweep.py results (SIMULATOR ONLY, issue #765).

Usage: one2many_summary.py RESULTS.jsonl [MORE.jsonl ...]

Keeps only runs with late_blocks == 0 (SIM-5). When one (method, profile,
seed[, busy]) has several clean runs, the last one wins. Prints a Markdown
table per method and profile: clean seeds, airtime of the sender, usable
bytes, and the share of listeners that got the whole message (B and D have
LISTEN ON, C has LISTEN OFF; shares are given for each).
"""
import json
import sys
from collections import defaultdict

PROFILE_ORDER = ["awgn-clean", "good", "moderate", "tier1", "poor", "tier01"]


def got(h):
    if isinstance(h, bool):
        return h
    if "rebuilt" in h:
        return h["rebuilt"]
    return h.get("got", False)


def scenario(r):
    """What makes two runs the same experiment: method, profile, SNR override,
    busy or not, bytes sent and, for addressed calls, the Stations called."""
    peers = "".join(c["peer"] for c in r["sent"].get("calls", []))
    return (r["method"], r["profile"], r.get("snr_db"), r.get("e_f_session") is not None,
            r["sent"].get("usable_bytes"), peers)


def load(paths):
    runs = {}
    for p in paths:
        for line in open(p):
            r = json.loads(line)
            if r["sim"]["late_blocks"]:
                continue
            runs[(scenario(r), r["seed"])] = r
    return runs


def rng(xs):
    if not xs:
        return "-"
    lo, hi = min(xs), max(xs)
    return f"{lo:g}" if lo == hi else f"{lo:g}-{hi:g}"


def main():
    runs = load(sys.argv[1:])
    groups = defaultdict(list)
    for (sc, _seed), r in runs.items():
        groups[sc].append(r)
    print("| method | profile | snr | busy | peers | clean seeds | usable bytes | A airtime s | B (LISTEN ON) | C (LISTEN OFF) | D (LISTEN+MONITOR) |")
    print("|---|---|---|---|---|---|---|---|---|---|---|")
    order = lambda k: (k[0], PROFILE_ORDER.index(k[1]) if k[1] in PROFILE_ORDER else 99, str(k[2]), k[3], k[4] or 0, k[5])
    for sc in sorted(groups, key=order):
        m, p, snr, busy, _nb, peers = sc
        rs = groups[sc]
        air = [r["airtime_A_s"] for r in rs]
        ub = rng([r["sent"].get("usable_bytes", 0) for r in rs])
        if m == "addr":
            cols = []
            for peer in "BCD":
                if peer not in peers:
                    cols.append("-")
                    continue
                ok = sum(1 for r in rs for c in r["sent"]["calls"] if c["peer"] == peer and c["delivered"])
                cols.append(f"{ok}/{len(rs)}")
        else:
            cols = []
            for peer in "BCD":
                hs = [r["heard"].get(peer, False) for r in rs]
                ok = sum(1 for h in hs if got(h))
                fr = [h["frames"] / h["of"] for h in hs if isinstance(h, dict) and h.get("of")]
                extra = f" ({100 * min(fr):.0f}-{100 * max(fr):.0f}% frames)" if fr else ""
                cols.append(f"{ok}/{len(rs)}{extra}")
        print(f"| {m} | {p} | {'-' if snr is None else snr} | {'yes' if busy else 'no'} | {peers or '-'} | {len(rs)} | {ub} | {rng(air)} | " + " | ".join(cols) + " |")


if __name__ == "__main__":
    main()
