#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Summarize S0 per-run JSON results into a CSV and Markdown tables.

  summarize.py RESULTS_DIR [--csv out.csv] [--md out.md] [--gate-ocp3]
  summarize.py --items [--ocp-bin PATH] [--seeds 1-5] [--json out.json] [--md out.md]

--items reports mean OCP mail-item bytes, v1 (raw) against v2 (xz), over
s0-corpus-1 (pre-RF gate CMP-7, with the CMP-1 round trip and CMP-2 size
checks). CMP-2 is also reported like-for-like (v2 against the same xz on the
full message, headers kept), with a table that splits each v2 item into item
header, xz container and LZMA2 data (station #264). CMP-2 leaves the item's
envelope lines (`from`, `rcpt`) out of the v2 side, since a UUCP job carries
its envelope outside the compressed body too; the magic line and the empty
line stay. The ratios with the envelope are still reported (station #550).
Item bytes depend on the corpus and the encoder only, not on the channel
profile.

All numbers are SIMULATOR results (evidence_level=SIMULATOR). The Markdown
says so in its first line.

A run whose simulator fell behind real time (`sim_final.late_blocks > 0`) is
discarded: it is left out of the CSV and every table, and the Markdown lists it
under "Discarded runs" (pre-RF gate SIM-5).

Arm results (schema oceanmail-s0-result-1) fill the CSV and the arm tables.
Runs whose Rust sides logged PROGRESS counts also get a per-run PROGRESS
cost table (station #329).
Runs with a `profile_schedule` (`arm_c4.py --profile-change`, gate SIM-4,
station #216) are kept out of the clean-run tables and get their own table.
Runs with an added one-way delay (`arm_c4.py --one-way-delay-s`, gate
OCP-5, station #326) are kept out of the clean-run tables and get their own
table: completion, guard timeouts, PROGRESS sent and re-sent bytes per run.
Runs with a `turnarounds` block get a per-session radio turnaround table
with one line against five (gate OCP-5, station #331): PASS only when every
checked session's count is established and none is over five (station #139).
Runs in the OCP-3 (a) scenario (`poor`, `attach`, two seeded blackouts)
get a per-seed table with a PASS/FAIL/INSUFFICIENT line (station #328),
and so do runs in the OCP-3 (b) scenario (`attach`, no blackout, profile
`good` -> `poor` -> `good` by `--profile-change`; station #275).
With `--gate-ocp3` the exit status is 1 when either OCP-3 line reads FAIL,
and the OCP-3 tables go to stderr as the gate report (station #623).
INSUFFICIENT, PASS and no run in either scenario exit 0: a missing seed is
not a failure of the code under test.
Runs with a `resume_wait` block get the wait before each mid-item resume's
first ITEM turn, per run and per profile (ocp-draft 7.5, station #330).
Runs with a `tx_check` block get each node's own TX as its Rust sessions
reported it (from Mercury's PTT lines, OCP Q81) beside the simulator's
airtime for that node, flagged over 2 % with the run directory (station
#715). `--tx-annotations` prints only those flags, as check-run annotations.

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


CMP7_WORKLOADS = ("small", "medium")
CMP7_BAR = 0.30   # gate CMP-7: mean item bytes drop >= 30%
CMP2_BAR = 1.05   # gate CMP-2: v2 item, envelope lines left out, within 105% of uuxcomp_like()


def envelope_bytes(item):
    """Bytes of the item's envelope lines (`from` and each `rcpt`, with
    their newlines): the header minus the magic line and the empty line
    that ends it. CMP-2 leaves them out of the v2 side (station #550)."""
    head_len = item.index(b"\n\n") + 2
    return head_len - (item.index(b"\n") + 1) - 1


def _seeds(spec):
    lo, _, hi = spec.partition("-")
    return list(range(int(lo), int(hi or lo) + 1))


def ocp_enqueue_item(ocp_bin, msg, sender, rcpts):
    """The item the Station binary itself queues for `msg`
    (`oceanmail-ocp enqueue SPOOL PEER SENDER RCPT...`)."""
    import subprocess
    import tempfile
    with tempfile.TemporaryDirectory() as spool:
        out = os.path.join(spool, "out", "s0peer")
        os.makedirs(out)
        subprocess.run([ocp_bin, "enqueue", spool, "s0peer", sender] + list(rcpts),
                       input=msg, check=True, capture_output=True)
        names = [n for n in os.listdir(out) if not n.startswith(".") and "." not in n]
        if len(names) != 1:
            raise RuntimeError("expected one queued item, found %r" % sorted(os.listdir(out)))
        with open(os.path.join(out, names[0]), "rb") as fh:
            return fh.read()


def item_sizes(seeds, ocp_bin=None):
    """One row per mail of s0-corpus-1: v1, v2 and queued item bytes, the
    uuxcomp_like() size and the CMP-1/CMP-2 checks.

    `v2_source` says where the row's v2 bytes come from: "binary" when
    `ocp_bin` queued a v2 item, else "model" (the Python model; with
    `ocp_bin`, the binary kept v1 because v2 was not smaller). The CMP-1
    round trip parses v1, v2 and the queued item (station #128)."""
    import corpus
    rows = []
    for w, seed, i, m in corpus.all_messages(seeds):
        v1 = corpus.mail_item(m, 1)
        v2 = corpus.mail_item(m, 2)
        source = "model"
        if ocp_bin:
            queued = ocp_enqueue_item(ocp_bin, m, corpus.ITEM_SENDER, corpus.ITEM_RCPTS)
            if queued.startswith(b"OCEANMAIL-MAIL 2\n"):
                v2, source = queued, "binary"    # the Station's own v2 bytes
        else:
            queued = corpus.station_item(m)
        ux = len(corpus.uuxcomp_like(m))
        like = len(corpus.uuxcomp_like(m, strip_headers=False))
        head_len = v2.index(b"\n\n") + 2
        env = envelope_bytes(v2)
        rows.append({
            "workload": w, "seed": seed, "index": i, "message_bytes": len(m),
            "v1_item_bytes": len(v1), "v2_item_bytes": len(v2), "v2_source": source,
            "queued_item_bytes": len(queued), "queued_version": _version(queued),
            "uuxcomp_like_bytes": ux, "v2_over_uuxcomp": len(v2) / ux,
            # Like-for-like (station #264): the same xz settings on the same
            # full message, headers kept. The v2 item minus that baseline is
            # the item header plus `other`: the Station's encoder against the
            # host liblzma (--ocp-bin) and uuxcomp_like's trailing-space trim.
            "like_for_like_bytes": like, "v2_over_like_for_like": len(v2) / like,
            # CMP-2 as ruled on #550: the envelope lines are left out of the
            # v2 side, as uuxcomp_like leaves them out of the UUCP job.
            "envelope_bytes": env,
            "v2_less_envelope_over_uuxcomp": (len(v2) - env) / ux,
            "v2_less_envelope_over_like_for_like": (len(v2) - env) / like,
            "item_header_bytes": head_len,
            "kept_headers_bytes": like - ux,
            "other_bytes": len(v2) - head_len - like,
            "xz_container_bytes": corpus.xz_container_bytes(v2[head_len:]),
            "round_trip_ok": all(_round_trips(x, v, m) for v, x in
                                 ((1, v1), (2, v2), (_version(queued), queued))),
        })
    return rows


def _version(item):
    """The item's version, or None when it does not parse."""
    import corpus
    import lzma
    try:
        return corpus.parse_item(item)[0]
    except (ValueError, lzma.LZMAError):
        return None


def _round_trips(item, version, msg):
    import corpus
    import lzma
    try:
        return corpus.parse_item(item) == (version, corpus.ITEM_SENDER, corpus.ITEM_RCPTS, msg)
    except (ValueError, lzma.LZMAError):
        return False


def items_report(seeds, ocp_bin=None):
    import corpus
    rows = item_sizes(seeds, ocp_bin)
    model = "Python model of `oceanmail-ocp enqueue` (host liblzma %s)" % _lzma_version()
    modeled = sum(r["v2_source"] == "model" for r in rows)
    if not ocp_bin:
        src = model
    elif not modeled:
        src = "Station binary `%s enqueue`" % os.path.basename(ocp_bin)
    else:
        src = ("Station binary `%s enqueue`, except %d of %d items, which the binary queued "
               "as v1: their v2 bytes are from the %s (column \"v2 modeled\")" % (
                   os.path.basename(ocp_bin), modeled, len(rows), model))
    out = ["**SIMULATOR RESULTS (S0, no radio). Not on-air evidence.**", "",
           "OCP mail-item bytes over `%s`, seeds %s. v2 items from: %s. "
           "Queued = what `enqueue` writes (v2 only when smaller than v1). "
           "The CMP-1 round trip parses the v1, v2 and queued items." % (
               corpus.CORPUS_VERSION, ",".join(map(str, seeds)), src), "",
           "| Workload | items | v2 modeled | mean v1 bytes | mean v2 bytes | mean queued bytes | "
           "drop v1 to queued | CMP-7 (>= 30%) | v2 - envelope / uuxcomp_like max | CMP-2 (<= 105%) | "
           "v2 - envelope / like-for-like max | like-for-like (<= 105%) | "
           "with envelope: v2 / uuxcomp_like max | with envelope: v2 / like-for-like max | CMP-1 round trip |",
           "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
    parts = ["", "Where the v2 bytes go (means per item). v2 item = item header + xz container "
             "+ LZMA2 data. v2 item - uuxcomp_like = item header + kept headers + other. "
             "Kept headers = like-for-like - uuxcomp_like: what the headers uuxcomp "
             "strips cost after xz. Other = encoder difference (with `--ocp-bin`) and "
             "uuxcomp_like's trim of trailing whitespace. The xz container is in both.", "",
             "| Workload | items | v2 item | uuxcomp_like | like-for-like | item header | "
             "of which envelope | kept headers (xz) | other | xz container | LZMA2 data |",
             "|---|---|---|---|---|---|---|---|---|---|---|"]
    summary = {}

    def line(label, rs, gate):
        v1 = statistics.mean(r["v1_item_bytes"] for r in rs)
        v2 = statistics.mean(r["v2_item_bytes"] for r in rs)
        q = statistics.mean(r["queued_item_bytes"] for r in rs)
        drop = 1 - q / v1
        worst = max(r["v2_less_envelope_over_uuxcomp"] for r in rs)
        worst_like = max(r["v2_less_envelope_over_like_for_like"] for r in rs)
        worst_env = max(r["v2_over_uuxcomp"] for r in rs)
        worst_like_env = max(r["v2_over_like_for_like"] for r in rs)
        rt = all(r["round_trip_ok"] for r in rs)
        mod = sum(r["v2_source"] == "model" for r in rs)

        def mean(k):
            return statistics.mean(r[k] for r in rs)
        split = {k: mean(k) for k in ("uuxcomp_like_bytes", "like_for_like_bytes", "item_header_bytes",
                                      "envelope_bytes", "kept_headers_bytes", "other_bytes",
                                      "xz_container_bytes")}
        summary[label] = {"items": len(rs), "v2_modeled": mod, "mean_v1": v1, "mean_v2": v2,
                          "mean_queued": q, "drop": drop,
                          "max_v2_less_envelope_over_uuxcomp": worst,
                          "max_v2_less_envelope_over_like_for_like": worst_like,
                          "max_v2_over_uuxcomp": worst_env,
                          "max_v2_over_like_for_like": worst_like_env, "round_trip_ok": rt,
                          **{"mean_" + k: x for k, x in split.items()}}
        out.append("| %s | %d | %d | %.1f | %.1f | %.1f | %.1f%% | %s | %.3f | %s | %.3f | %s | %.3f | %.3f | %s |" % (
            label, len(rs), mod, v1, v2, q, 100 * drop,
            ("pass" if drop >= CMP7_BAR else "**MISS**") if gate else "–",
            worst, "pass" if worst <= CMP2_BAR else "**MISS**",
            worst_like, "pass" if worst_like <= CMP2_BAR else "**MISS**",
            worst_env, worst_like_env, "pass" if rt else "**FAIL**"))
        parts.append("| %s | %d | %.1f | %.1f | %.1f | %.1f | %.1f | %.1f | %.1f | %.1f | %.1f |" % (
            label, len(rs), v2, split["uuxcomp_like_bytes"], split["like_for_like_bytes"],
            split["item_header_bytes"], split["envelope_bytes"], split["kept_headers_bytes"], split["other_bytes"],
            split["xz_container_bytes"],
            v2 - split["item_header_bytes"] - split["xz_container_bytes"]))

    by = defaultdict(list)
    for r in rows:
        by[r["workload"]].append(r)
    for w in CMP7_WORKLOADS:
        line(w, by[w], True)
    line("small + medium", by["small"] + by["medium"], True)
    for w in sorted(by):
        if w not in CMP7_WORKLOADS:
            line(w + " (not in CMP-7)", by[w], False)
    out += ["", "Drop = 1 - mean queued item bytes / mean v1 item bytes. CMP-7 is judged on "
            "small and medium only. CMP-2 compares each v2 item, less its envelope lines "
            "(`from` and `rcpt`; the magic line and the empty line stay), with "
            "`corpus.uuxcomp_like()` of the same mail, which strips headers first. A UUCP job "
            "carries its envelope outside the compressed body too, so the envelope is left out "
            "of both sides (station #550). Like-for-like compares the same v2 bytes with "
            "`corpus.uuxcomp_like(strip_headers=False)`: the same xz settings on the same "
            "full message (station #264). Both use the 105% bar. The two \"with envelope\" "
            "columns are the same ratios with the whole v2 item, as reported before #550; "
            "no bar applies to them."] + parts
    return rows, summary, "\n".join(out) + "\n"


def _lzma_version():
    """The host liblzma version Python's lzma most likely links, or "unknown"."""
    try:
        import ctypes
        import ctypes.util
        lib = ctypes.CDLL(ctypes.util.find_library("lzma"))
        lib.lzma_version_string.restype = ctypes.c_char_p
        return lib.lzma_version_string().decode()
    except Exception:
        return "unknown"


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


def sim5_refusals(runs):
    """Station #719: the CI CMP-4 check passes or fails on two runs of one
    seed, and SIM-5 discards a run that fell behind real time, so the check
    must not pass on one. `runs` is [(label, result or None)], None for a
    result that could not be read. Returns (late, unknown): one message for
    each run with late_blocks > 0, and one for each run whose late_blocks is
    missing (as split_late, such a run is not discarded)."""
    late, unknown = [], []
    for label, r in runs:
        n = late_blocks(r) if isinstance(r, dict) else None
        if n is None:
            unknown.append("%s: late_blocks unknown (%s)" % (
                label, "no sim_final.late_blocks" if isinstance(r, dict) else "no readable result"))
        elif n > 0:
            late.append("%s: late_blocks %d, discarded under SIM-5, run it again" % (label, n))
    return late, unknown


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


# Every per-run PROGRESS figure the README promises in the CSV (station #392).
# `parse_errors` stays out: it only explains a null frames/bytes figure.
PROGRESS_FIELDS = ("caller_sent", "caller_received", "caller_sessions",
                   "responder_sent", "responder_received", "responder_sessions",
                   "frames_on_link", "bytes_on_link", "extra_reverse_turns_max")


def blackout_plan(r):
    """A run's planned seeded blackouts as text ("27% 900s, 81% 900s"), or
    "" for a run without a schedule (station #215)."""
    return ", ".join("%d%% %ds" % (round(100 * b["at"]), b["blackout_s"]) for b in r.get("blackout_schedule") or [])


def blackout_table(runs):
    """Runs with a seeded blackout schedule (station #215, gate SIM-3), kept
    out of the clean-run tables above and shown here, one row per run."""
    rs = [r for r in runs if r.get("blackout_schedule")]
    if not rs:
        return []
    out = ["", "Seeded blackout schedule (`arm_c4.py --blackouts`; at = share of the receiver's bytes):", "",
           "| Run | Profile | Workload | Seed | Planned (at, s) | Fired | Completion | "
           "Item bytes the receiver got twice | Attempts |",
           "|---|---|---|---|---|---|---|---|---|"]
    for r in sorted(rs, key=lambda x: (x["arm"], x["profile"], x["workload"], x["seed"])):
        plan = blackout_plan(r)
        hops = r.get("hop_results") or []
        out.append("| %s | %s | %s | %d | %s | %d | %s | %s | %s |" % (
            r["run_id"], r["profile"], r["workload"], r["seed"], plan,
            len((r.get("drop") or {}).get("blackouts") or []),
            "–" if r.get("completion") is None else "%.0f%%" % (100 * r["completion"]),
            "–" if r.get("resent_item_bytes_received") is None else r["resent_item_bytes_received"],
            len(hops[0].get("attempts", [])) if hops else "–"))
    return out


def profile_plan(r):
    """A run's planned profile changes as text ("good, poor at 30%, good at
    70%"), or "" for a run on one profile (station #216). Shares keep every
    decimal arm_c4 accepts (30.15%), since the peer-auth pairing keys on
    this text (#517 review)."""
    pl = r.get("profile_schedule") or []
    if not pl:
        return ""
    return ", ".join([r["profile"]] + ["%s at %g%%" % (c["profile"], round(100 * c["at"], 2)) for c in pl])


def profile_change_table(runs):
    """Runs whose profile changed part-way (station #216, gate SIM-4), kept
    out of the clean-run tables and shown here, one row per run. A change
    that did not fire (the run ended first) shows in Fired."""
    rs = [r for r in runs if r.get("profile_schedule")]
    if not rs:
        return []
    out = ["", "Profile change during the run (`arm_c4.py --profile-change`; at = share of the receiver's bytes):",
           "", "| Run | Profiles | Workload | Seed | Fired | Completion | Item bytes the receiver got twice | "
           "Attempts |", "|---|---|---|---|---|---|---|---|"]
    for r in sorted(rs, key=lambda x: (x["arm"], profile_plan(x), x["workload"], x["seed"])):
        hops = r.get("hop_results") or []
        out.append("| %s | %s | %s | %d | %d of %d | %s | %s | %s |" % (
            r["run_id"], profile_plan(r), r["workload"], r["seed"], len(r.get("profile_changes") or []),
            len(r["profile_schedule"]),
            "–" if r.get("completion") is None else "%.0f%%" % (100 * r["completion"]),
            "–" if r.get("resent_item_bytes_received") is None else r["resent_item_bytes_received"],
            len(hops[0].get("attempts", [])) if hops else "–"))
    return out


CMP7_FORMATS = ("mail-v1", "mail-v2")
CMP7_MIN_DROP = 0.30
MIXED_WORKLOADS = ["attach", "burst20", "medium", "small"]


def arm_label(arm, item_format):
    """The arm as the clean-run and mixed-workload tables show it: mail-item
    runs (arm_c4 --item-format mail-v1/mail-v2) apart from the size-model
    runs, so the two are never averaged or summed together (station #567)."""
    return arm + (" " + item_format if item_format in CMP7_FORMATS else "")


def delivered_items(r):
    """How many items a run delivered and their bytes, from its per-item
    check (cmp4_check, station #567); both None in a run without one."""
    check = r.get("cmp4_check")
    if not check:
        return {"delivered_items": None, "delivered_item_bytes": None}
    got = [x["object_bytes"] for x in check.get("items") or [] if x.get("delivered")]
    return {"delivered_items": len(got), "delivered_item_bytes": sum(got)}


def cmp7_table(rows):
    """CMP-7 (station #567): mean ITEM bytes delivered, `OCEANMAIL-MAIL 2`
    against `OCEANMAIL-MAIL 1` (arm_c4 --item-format mail-v1 / mail-v2),
    per arm, profile and workload, over clean runs only (no drop,
    blackouts, profile change or delay). PASS when v2 is at least 30% smaller. The mean is
    over every delivered item of every run, so a run that delivered fewer
    items counts for less; completion shows that."""
    rs = [r for r in rows if r["item_format"] in CMP7_FORMATS and not r["drop_at"]
          and not r["blackouts"] and not r["profile_plan"] and not r["one_way_delay_s"]]
    if not rs:
        return []
    out = ["", "CMP-7 mean item bytes delivered, v2 against v1 (clean runs; PASS when v2 is at least "
           "%d%% smaller; SIMULATOR evidence only):" % round(100 * CMP7_MIN_DROP), "",
           "| Arm | Profile | Workload | v1 runs | v1 completion | v1 mean item bytes | v2 runs | "
           "v2 completion | v2 mean item bytes | drop | CMP-7 |",
           "|---|---|---|---|---|---|---|---|---|---|---|"]
    groups = defaultdict(lambda: {f: [] for f in CMP7_FORMATS})
    for r in rs:
        groups[(r["arm"], r["profile"], r["workload"])][r["item_format"]].append(r)
    order = {"good": 0, "moderate": 1, "poor": 2}
    partial = []
    for (arm, prof, wl), by in sorted(groups.items(), key=lambda kv: (kv[0][0], order.get(kv[0][1], 9), kv[0][2])):
        cells, means = [], {}
        for f in CMP7_FORMATS:
            runs = by[f]
            # every delivered item weighs the same, whichever run it is in
            count = sum(r["delivered_items"] or 0 for r in runs)
            means[f] = sum(r["delivered_item_bytes"] or 0 for r in runs) / count if count else None
            comp = sum(r["completion"] or 0 for r in runs) / len(runs) if runs else None
            cells += [str(len(runs)), "–" if comp is None else "%.0f%%" % (100 * comp),
                      "–" if means[f] is None else "%.0f" % means[f]]
            if comp is not None and comp < 1:
                partial.append("%s %s %s %s" % (arm, prof, wl, f))
        v1, v2 = means["mail-v1"], means["mail-v2"]
        drop = 1 - v2 / v1 if v1 and v2 is not None else None
        out.append("| %s | %s | %s | %s | %s | %s |" % (
            arm, prof, wl, " | ".join(cells), "–" if drop is None else "%.1f%%" % (100 * drop),
            "–" if drop is None else ("PASS" if drop >= CMP7_MIN_DROP else "FAIL")))
    if partial:
        out += ["", "Completion below 100%%: %s. Those means cover only the items delivered, so a "
                "format that lost its larger items reads smaller than it is." % "; ".join(partial)]
    return out


def delay_table(rows):
    """Runs with an added one-way delay (station #326, gate OCP-5), one row
    per run, kept out of the clean-run tables: completion both ways, the
    sessions that ended on the idle guard, PROGRESS sent and the item bytes
    a receiver got twice, next to the 0 s runs of the same scenario. A run
    with re-sent bytes is named below the table, for its log to be read."""
    rs = [r for r in rows if r.get("one_way_delay_s")]
    if not rs:
        return []

    def v(x):
        return "–" if x in (None, "") else str(x)

    def pc(x):
        return "–" if x is None else "%.0f%%" % (100 * x)
    out = ["", "Added one-way delay (`arm_c4.py --one-way-delay-s`, gate OCP-5; guard = sessions ended on the "
           "idle guard):", "",
           "| Run | Profile | Workload | Return | Seed | Delay s | Completion | Return completion | "
           "Guard caller / responder | PROGRESS sent caller / responder | Item bytes the receiver got twice |",
           "|---|---|---|---|---|---|---|---|---|---|---|"]
    resent = []
    # the 0 s baseline of the same scenario sits next to them (it stays in
    # the clean tables too)
    keys = {(r["arm"], r["profile"], r["workload"], r.get("return_workload"), r.get("hops")) for r in rs}
    rs += [r for r in rows if not r.get("one_way_delay_s") and not r["drop_at"] and not r["blackouts"]
           and not r["profile_plan"]
           and (r["arm"], r["profile"], r["workload"], r.get("return_workload"), r.get("hops")) in keys]
    for r in sorted(rs, key=lambda x: (x["profile"], x["workload"], x["one_way_delay_s"], x["seed"])):
        out.append("| %s | %s | %s | %s | %d | %g | %s | %s | %s / %s | %s / %s | %s |" % (
            r["run_id"], r["profile"], r["workload"], v(r.get("return_workload")), r["seed"],
            r["one_way_delay_s"], pc(r["completion"]), pc(r.get("return_completion")),
            v(r.get("guard_timeouts_caller")), v(r.get("guard_timeouts_responder")),
            v(r.get("progress_caller_sent")), v(r.get("progress_responder_sent")),
            v(r.get("resent_item_bytes_received"))))
        if r.get("resent_item_bytes_received"):
            resent.append(r["run_id"])
    if resent:
        out += ["", "Re-sent item bytes, to be explained from the run's logs: %s." % ", ".join(resent)]
    return out


def progress_table(rows):
    """Markdown lines for the OCP 0.2 PROGRESS cost per run (station #329,
    spec §7.3), for runs where a side logged PROGRESS counts (Rust OCP); none
    when there are none."""
    rs = [r for r in rows if r.get("progress_caller_sent") is not None
          or r.get("progress_responder_sent") is not None]
    if not rs:
        return []

    def v(x):
        return "–" if x is None else str(x)
    out = ["", "PROGRESS cost per run (OCP 0.2, Rust sides only; extra reverse turns is an upper bound, "
           "one per PROGRESS sent):", "",
           "| Run | Profile | Workload | Seed | Drop at | PROGRESS sent by caller | by responder | "
           "PROGRESS frames on link | PROGRESS bytes on link | Extra reverse turns (max) |",
           "|---|---|---|---|---|---|---|---|---|---|"]
    for r in sorted(rs, key=lambda x: x["run_id"]):
        out.append("| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |" % (
            r["run_id"], r["profile"], r["workload"], r["seed"],
            "–" if not r["drop_at"] else "%d%%" % int(r["drop_at"] * 100),
            v(r["progress_caller_sent"]), v(r["progress_responder_sent"]), v(r["progress_frames_on_link"]),
            v(r["progress_bytes_on_link"]),
            "unknown (%s)" % r["progress_missing_summaries"] if r.get("progress_missing_summaries")
            else v(r["progress_extra_reverse_turns_max"])))
    return out


TURNAROUND_LIMIT = 5   # gate OCP-5: a whole two-way session in five radio turnarounds


def turnaround_sessions(r):
    """[(hop, session number, session)] from a result's `turnarounds`
    block (station #331); [] for results written before it."""
    out = []
    for hop, t in sorted((r.get("turnarounds") or {}).items()):
        for i, s in enumerate(t.get("sessions") or [], 1):
            out.append((hop, i, s))
    return out


def turnaround_fields(r):
    """Flat per-run turnaround columns (station #331, gate OCP-5): sessions
    checked (OCP 0.2 or later, ended complete), how many failed, how many
    the transcripts could not decide (station #139), and the most
    turnarounds in a decided one. All None for results without the block."""
    if r.get("turnarounds") is None:
        return {"checked": None, "failed": None, "insufficient": None, "max": None}
    checked = [s for _, _, s in turnaround_sessions(r) if s.get("check")]
    decided = [s for s in checked if s["check"] in ("PASS", "FAIL")]
    return {"checked": len(checked),
            "failed": sum(1 for s in checked if s["check"] == "FAIL"),
            "insufficient": len(checked) - len(decided),
            "max": max((_gated(s) for s in decided), default=None)}


def _gated(s):
    """The turnarounds OCP-5 counts: without PROGRESS-only turns (station
    #646), or all of them in results written before that."""
    x = s.get("turnarounds_without_progress")
    return s["turnarounds"] if x is None else x


def turnaround_verdict(n_checked, n_failed, n_insufficient):
    """The OCP-5 line's verdict: FAIL on any session over five, PASS only
    when every checked session was decided and none failed (station #139)."""
    if not n_checked:
        return "no sessions checked"
    if n_failed:
        return "FAIL"
    return "INSUFFICIENT EVIDENCE" if n_insufficient else "PASS"


def _turns_cell(s):
    """The turnaround count, with the count without PROGRESS-only turns
    (station #646) and the count with BUFFER blips (station #676) next to
    it when they differ."""
    n, x = s.get("turnarounds"), s.get("turnarounds_without_progress")
    if n is None:
        return "–"
    out = str(n) if x is None or x == n else "%d (%d without PROGRESS-only turns)" % (n, x)
    raw = s.get("turnarounds_raw")
    if raw is not None and raw != n:
        # station #676: Mercury's BUFFER blips are not turns
        out += "; %d with %d BUFFER blip(s)" % (raw, s.get("blips") or 0)
    return out


def turnaround_table(runs):
    """Markdown lines for gate OCP-5: radio turnarounds per session from the
    TNC control transcripts, PASS/FAIL against five for whole OCP 0.2+
    sessions (no drop), INSUFFICIENT with the reason when the transcripts
    cannot establish the count (station #139); none when no result has the
    block."""
    rs = [r for r in runs if r.get("turnarounds") is not None]
    if not rs:
        return []

    def v(x):
        return "–" if x is None else str(x)
    out = ["", "Radio turnarounds per session (gate OCP-5, station #331; from the TNC control transcripts; "
           "checked: OCP 0.2 or later, ended complete; limit %d):" % TURNAROUND_LIMIT,
           "", "| Run | Hop | Session | Version | End | Turnarounds | PROGRESS frames | Check | Why not decided |",
           "|---|---|---|---|---|---|---|---|---|"]
    n_checked = n_failed = n_insufficient = 0
    for r in sorted(rs, key=lambda x: x["run_id"]):
        for hop, i, s in turnaround_sessions(r):
            out.append("| %s | %s | %d | %s | %s | %s | %s | %s | %s |" % (
                r["run_id"], hop, i, v(s.get("version")), v(s.get("end")), _turns_cell(s),
                v(s.get("progress")), s.get("check") or "not checked", v(s.get("reason"))))
            if s.get("check"):
                n_checked += 1
                n_failed += s["check"] == "FAIL"
                n_insufficient += s["check"] not in ("PASS", "FAIL")
    out += ["", "OCP-5 in S0: %d checked session(s), %d over %d turnarounds, %d not decided: **%s**." % (
        n_checked, n_failed, TURNAROUND_LIMIT, n_insufficient,
        turnaround_verdict(n_checked, n_failed, n_insufficient))]
    return out


# Gate OCP-3 (a) (station #328): S0 `poor`, `attach`, 2 seeded blackouts per
# run, 10 seeds. Every item reaches CUSTODY 0 within 3 sessions, its
# fingerprint unchanged, with 0 re-sent bytes. Each item must also have
# resumed mid-item at least once: a run whose blackouts did not end a
# session (240 s ones, which Mercury's ARQ rides out) tests no resume.
OCP3A_PROFILE, OCP3A_WORKLOAD, OCP3A_BLACKOUTS = "poor", "attach", 2
OCP3A_SEEDS, OCP3A_MAX_SESSIONS = 10, 3
# Gate OCP-3 (b) (station #275): the same workload and thresholds, with the
# profile changing `good` -> `poor` -> `good` in each run (`--profile-change
# poor@0.3,good@0.7`, SIM-4), 5 seeds, and no session ended on the idle
# guard. The run has no blackout, so nothing has to resume; a session the
# profile change did end must resume without re-sending.
OCP3B_PROFILES, OCP3B_SEEDS = ("good", "poor", "good"), 5
# The sides whose guard timeouts arm_c4 counts: only the Rust session
# summary logs one (`guard_timeouts`); a Python side's count is 0 whatever
# happened, so it is unknown here (#619 review).
OCP3B_RUST_SIDES = {"rust-station": (True, True), "rust-caller+python-responder": (True, False),
                    "python-caller+rust-responder": (False, True)}


def ocp3a_scenario(r):
    """True for a one-hop OCP run in the OCP-3 (a) scenario."""
    return (r.get("arm", "").startswith("C4-OCP") and r.get("profile") == OCP3A_PROFILE
            and r.get("workload") == OCP3A_WORKLOAD and r.get("hops", 1) == 1
            and len(r.get("blackout_schedule") or []) == OCP3A_BLACKOUTS)


def ocp3b_scenario(r):
    """True for a one-hop OCP run in the OCP-3 (b) scenario: `attach`, no
    blackout, starting on `good` and planned to change to `poor` and back."""
    plan = (r.get("profile"),) + tuple(c.get("profile") for c in r.get("profile_schedule") or [])
    return (r.get("arm", "").startswith("C4-OCP") and r.get("workload") == OCP3A_WORKLOAD
            and r.get("hops", 1) == 1 and not r.get("blackout_schedule") and not r.get("drop_at")
            and plan == OCP3B_PROFILES)


def ocp3_numbers(r):
    """The numbers both OCP-3 checks read from one run: `sessions` (sessions
    until nothing was left to send, None if the item never got through),
    `custody` (CUSTODY 0 records per item), `fingerprint_ok` (every item in
    the final store under its own fingerprint, and the decoded message the
    same for mail-v2 items), `resumed` (every item resumed mid-item in a
    later session) and `resent` (item bytes the receiver got twice, None if
    a capture did not parse)."""
    hops = r.get("hop_results") or []
    attempts = hops[0].get("attempts", []) if hops else []
    items = (r.get("cmp4_check") or {}).get("items") or []
    return {"sessions": next((i for i, a in enumerate(attempts, 1) if a.get("items_left") == 0), None),
            "custody": [x.get("custody_records") for x in items],
            "fingerprint_ok": bool(items) and all(x.get("delivered") and x.get("message_matches") is not False
                                                  for x in items),
            "resumed": bool(items) and all(x.get("mid_item_resumed") for x in items),
            "resent": r.get("resent_item_bytes_received")}


def ocp3_through_fails(r, c):
    """The OCP-3 reasons common to (a) and (b) that come before the
    scenario's own: completion, sessions, custody and fingerprint."""
    fails = []
    if r.get("completion") != 1.0:
        fails.append("completion %s" % fmt(None if r.get("completion") is None else 100 * r["completion"], 0) + "%")
    if c["sessions"] is None or c["sessions"] > OCP3A_MAX_SESSIONS:
        fails.append("not through within %d sessions" % OCP3A_MAX_SESSIONS)
    if not c["custody"] or any(n != 1 for n in c["custody"]):
        fails.append("CUSTODY 0 records %s, not one per item" % c["custody"])
    if not c["fingerprint_ok"]:
        fails.append("fingerprint or message changed")
    return fails


def ocp3_resent_fails(c):
    """The OCP-3 re-sent byte reason, common to (a) and (b)."""
    if c["resent"] is None:
        return ["re-sent bytes unknown (capture did not parse)"]
    return ["%d bytes re-sent" % c["resent"]] if c["resent"] else []


def ocp3a_check(r):
    """One run's OCP-3 (a) numbers ([`ocp3_numbers`]), `fired` (blackouts
    that fired; both planned ones must, the schedule alone is not enough)
    and `fails`, the reasons it fails (empty for a pass)."""
    c = ocp3_numbers(r)
    c["fired"] = len((r.get("drop") or {}).get("blackouts") or [])
    fails = ocp3_through_fails(r, c)
    if c["fired"] < OCP3A_BLACKOUTS:
        fails.append("%d of %d blackouts fired" % (c["fired"], OCP3A_BLACKOUTS))
    if not c["resumed"] and c["sessions"] is not None:
        # (a run that never got through already fails above)
        fails.append("no mid-item resume (no blackout ended a session: use --blackout-s 900)")
    c["fails"] = fails + ocp3_resent_fails(c)
    return c


def ocp3b_check(r):
    """One run's OCP-3 (b) numbers ([`ocp3_numbers`]), `fired` (profile
    changes that fired; both planned ones must, since the watcher stops
    once the call is over), `guard` (sessions that ended on the idle guard,
    caller and responder; None for a side whose logs were not read or that
    is not the Rust implementation, whose count would be 0 regardless) and
    `fails`. Any guard timeout fails: with no blackout planned, frames
    never stop for the whole guard unless the link broke."""
    c = ocp3_numbers(r)
    c["fired"] = len(r.get("profile_changes") or [])
    g = r.get("guard_timeouts") or {}
    rust = OCP3B_RUST_SIDES.get(r.get("implementation"), (False, False))
    c["guard"] = tuple(g.get(side) if is_rust else None
                       for side, is_rust in zip(("caller", "responder"), rust))
    fails = ocp3_through_fails(r, c)
    planned = len(r.get("profile_schedule") or [])
    if c["fired"] < planned:
        fails.append("%d of %d profile changes fired" % (c["fired"], planned))
    if None in c["guard"]:
        fails.append("guard timeouts unknown (a side is not Rust, or its log was not read)")
    elif any(c["guard"]):
        fails.append("%d session(s) ended on the idle guard" % sum(c["guard"]))
    c["fails"] = fails + ocp3_resent_fails(c)
    return c


def ocp3_verdict(label, seeds, rs, dropped, check):
    """The rows' verdicts and the closing lines shared by both OCP-3 tables:
    returns ({run_id: check}, lines, verdict), where verdict is "PASS",
    "FAIL" or "INSUFFICIENT: ...". A failing run is listed with its run
    directory (where its logs are), and a discarded (SIM-5) run in the
    scenario is named: the gate cannot pass without a kept, passing run for
    each of its seeds."""
    checks, passed, failed, out = {}, set(), [], []
    for r in rs:
        c = checks[r["run_id"]] = check(r)
        (passed.add(r["seed"]) if not c["fails"] else failed.append(r))
    for r in failed:
        out.append("")
        out.append("Failed: seed %d, logs in `/tmp/s0runs/%s/` (OCP logs under `ocp-N*/`, TNC "
                   "transcripts `tnc-*-ctl.log`)." % (r["seed"], r["run_id"]))
    for r in sorted(dropped, key=lambda x: x["run_id"]):
        out.append("")
        out.append("Discarded (SIM-5, late_blocks %d): seed %d, `%s`. Run it again." % (
            late_blocks(r), r["seed"], r["run_id"]))
    missing = sorted(set(range(1, seeds + 1)) - passed - {r["seed"] for r in failed})
    if failed:
        verdict = "FAIL"
    elif missing:
        verdict = "INSUFFICIENT: no kept run for seed(s) %s" % ", ".join(map(str, missing))
    else:
        verdict = "PASS"
    out += ["", "%s in S0: %d seed(s) pass, %d fail: **%s**." % (label, len(passed), len(failed), verdict)]
    return checks, out, verdict


def ocp3_cells(c):
    """Sessions, CUSTODY, fingerprint, re-sent and check cells, as both
    OCP-3 tables show them."""
    return ("–" if c["sessions"] is None else c["sessions"], ", ".join(map(str, c["custody"])) or "–",
            "unchanged" if c["fingerprint_ok"] else "**changed or missing**",
            "–" if c["resent"] is None else c["resent"],
            "PASS" if not c["fails"] else "**FAIL**: " + "; ".join(c["fails"]))


def ocp3a_table(runs, late, verdicts=None):
    """Markdown lines for gate OCP-3 (a), one row per seed with the numbers
    behind it and a PASS/FAIL line, or [] when no run is in the scenario.
    With `verdicts` (a dict), the verdict and these lines are also stored
    there under "OCP-3 (a)" (see [`ocp3_gate`])."""
    rs = sorted([r for r in runs if ocp3a_scenario(r)], key=lambda x: (x["seed"], x["run_id"]))
    dropped = [r for r in late if ocp3a_scenario(r)]
    if not rs and not dropped:
        return []
    out = ["", "Gate OCP-3 (a) (station #328): `%s`, `%s`, %d seeded blackouts, %d seeds; every item at "
           "CUSTODY 0 within %d sessions, resumed mid-item, fingerprint unchanged, 0 re-sent bytes:" % (
               OCP3A_PROFILE, OCP3A_WORKLOAD, OCP3A_BLACKOUTS, OCP3A_SEEDS, OCP3A_MAX_SESSIONS), "",
           "| Seed | Run | Blackouts (planned; fired) | Sessions | Resumed mid-item | CUSTODY 0 per item | "
           "Fingerprint | Re-sent bytes | Check |", "|---|---|---|---|---|---|---|---|---|"]
    checks, tail, gate_verdict = ocp3_verdict("OCP-3 (a)", OCP3A_SEEDS, rs, dropped, ocp3a_check)
    for r in rs:
        c = checks[r["run_id"]]
        sessions, custody, fp, resent, verdict = ocp3_cells(c)
        out.append("| %d | %s | %s; %d | %s | %s | %s | %s | %s | %s |" % (
            r["seed"], r["run_id"], blackout_plan(r), c["fired"], sessions,
            "yes" if c["resumed"] else "**no**", custody, fp, resent, verdict))
    out += tail
    if verdicts is not None:
        verdicts["OCP-3 (a)"] = (gate_verdict, out)
    return out


def ocp3b_table(runs, late, verdicts=None):
    """Markdown lines for gate OCP-3 (b), one row per seed with the numbers
    behind it and a PASS/FAIL line, or [] when no run is in the scenario.
    With `verdicts` (a dict), the verdict and these lines are also stored
    there under "OCP-3 (b)" (see [`ocp3_gate`])."""
    rs = sorted([r for r in runs if ocp3b_scenario(r)], key=lambda x: (x["seed"], x["run_id"]))
    dropped = [r for r in late if ocp3b_scenario(r)]
    if not rs and not dropped:
        return []
    out = ["", "Gate OCP-3 (b) (station #275): `%s`, profile %s during each run, %d seeds; every item at "
           "CUSTODY 0 within %d sessions, fingerprint unchanged, 0 re-sent bytes, no session ended on the "
           "idle guard:" % (OCP3A_WORKLOAD, " → ".join("`%s`" % p for p in OCP3B_PROFILES), OCP3B_SEEDS,
                            OCP3A_MAX_SESSIONS), "",
           "| Seed | Run | Profiles (planned; fired) | Sessions | Guard timeouts (caller, responder) | "
           "CUSTODY 0 per item | Fingerprint | Re-sent bytes | Check |", "|---|---|---|---|---|---|---|---|---|"]
    checks, tail, gate_verdict = ocp3_verdict("OCP-3 (b)", OCP3B_SEEDS, rs, dropped, ocp3b_check)
    for r in rs:
        c = checks[r["run_id"]]
        sessions, custody, fp, resent, verdict = ocp3_cells(c)
        out.append("| %d | %s | %s; %d | %s | %s | %s | %s | %s | %s |" % (
            r["seed"], r["run_id"], profile_plan(r), c["fired"], sessions,
            ", ".join("–" if g is None else str(g) for g in c["guard"]), custody, fp, resent, verdict))
    out += tail
    if verdicts is not None:
        verdicts["OCP-3 (b)"] = (gate_verdict, out)
    return out


def ocp3_gate(verdicts):
    """The OCP-3 gate's exit status and report (station #623): 1 when an
    OCP-3 line reads FAIL, else 0, with the report lines (the OCP-3 tables,
    which name each failing seed and its run directory, and one closing
    line). INSUFFICIENT and no run in the scenario are not failures: a
    missing seed is not a failure of the code under test."""
    failed = [label for label, (verdict, _) in sorted(verdicts.items()) if verdict == "FAIL"]
    out = ["## Gate OCP-3 (SIMULATOR)"]
    for _, (_, lines) in sorted(verdicts.items()):
        out += lines
    if failed:
        out += ["", "Gate OCP-3: **FAIL** (%s). The job fails." % ", ".join(failed)]
    elif verdicts:
        out += ["", "Gate OCP-3: no FAIL (%s)." % "; ".join(
            "%s %s" % (label, verdict) for label, (verdict, _) in sorted(verdicts.items()))]
    else:
        out += ["", "Gate OCP-3: no run in the OCP-3 (a) or (b) scenario."]
    return (1 if failed else 0), out


def resume_wait_table(runs):
    """Markdown lines for ocp-draft 7.5 (speculative resume, station #330):
    per mid-item resume, seconds from CONNECTED to the caller's ITEM turn,
    the turnarounds before it, and the most a speculative resume could save;
    then the same per profile (median and max). None when no result has
    the block. Runs whose calls and captures did not match are named, and so
    are resumes whose ITEM turn could not be told (shown as –)."""
    rs = [r for r in runs if r.get("resume_wait") is not None]
    if not rs:
        return []

    def v(x, d=1):
        return "–" if x is None else fmt(x, d)
    out = ["", "Wait before the resumed ITEM (ocp-draft 7.5, station #330; the hop the drop plan watched; times from the TNC "
           "transmit-buffer reports, so when the caller started the ITEM turn; SIMULATOR):", "",
           "| Run | Profile | Seed | Session | Resume offset / size | CONNECTED to ITEM turn s | "
           "Turnarounds before it | Speculative resume saves at most s |", "|---|---|---|---|---|---|---|---|"]
    per = defaultdict(list)
    unmatched, unknown = [], []
    for r in sorted(rs, key=lambda x: x["run_id"]):
        w = r["resume_wait"]
        if not w.get("matched"):
            unmatched.append(r["run_id"])
            continue
        for x in w.get("sessions") or []:
            out.append("| %s | %s | %s | %d | %d / %d | %s | %s | %s |" % (
                r["run_id"], r["profile"], r["seed"], x["session"], x["offset"], x["size"],
                v(x["connect_to_item_s"]), "–" if x["turnarounds_before_item"] is None
                else x["turnarounds_before_item"], v(x["saving_max_s"])))
            per[r["profile"]].append(x)
            if x["connect_to_item_s"] is None:
                unknown.append("%s session %d" % (r["run_id"], x["session"]))
    if per:
        out += ["", "| Profile | Resumes | CONNECTED to ITEM turn s median / max | Turnarounds before it | "
                "Saves at most s median / max |", "|---|---|---|---|---|"]
        order = {"good": 0, "moderate": 1, "poor": 2, "tier01": 3}
        for prof, xs in sorted(per.items(), key=lambda kv: (order.get(kv[0], 9), kv[0])):
            c = [x["connect_to_item_s"] for x in xs if x["connect_to_item_s"] is not None]
            sv = [x["saving_max_s"] for x in xs if x["saving_max_s"] is not None]
            tb = sorted({x["turnarounds_before_item"] for x in xs if x["turnarounds_before_item"] is not None})
            out.append("| %s | %d | %s / %s | %s | %s / %s |" % (
                prof, len(xs), v(pct(c, .5)), v(max(c) if c else None), ", ".join(map(str, tb)) or "–",
                v(pct(sv, .5)), v(max(sv) if sv else None)))
    if unmatched:
        out += ["", "Calls and capture sessions did not match, so no wait is given for: %s." % ", ".join(unmatched)]
    if unknown:
        out += ["", "The ITEM turn could not be told (the call dropped first, or a turn went "
                "unrecorded), so no wait is given for: %s." % ", ".join(unknown)]
    return out


TX_ANNOTATIONS_MAX = 10


def tx_check_rows(runs):
    """(run, node, block) per node of every run with a `tx_check` block
    (station #715), by run id and node."""
    out = []
    for r in sorted(runs, key=lambda x: x["run_id"]):
        tc = r.get("tx_check")
        for n, x in sorted(((tc or {}).get("nodes") or {}).items()):
            out.append((r, n, x))
    return out


def _tx_flag(x, limit):
    if x.get("reported_tx_s") is None or x.get("sessions_without_ptt"):
        return "no PTT figure (%d of %d sessions)" % (x.get("sessions_without_ptt") or 0, x.get("sessions") or 0)
    if x.get("flagged"):
        return "over %g %%" % limit
    return ""


def tx_check_table(runs):
    """Markdown lines (station #715): per node, the own TX its Rust sessions
    reported beside the sim's airtime_s, and the flags with their run
    directories. None when no result has the block."""
    rows = tx_check_rows(runs)
    if not rows:
        return []
    limit = rows[0][0]["tx_check"].get("limit_pct", 2.0)
    out = ["", "Reported own TX vs the simulator's airtime per node (station #715; the Rust sides' tx_ms from "
           "Mercury's PTT lines, summed over each node's sessions; flagged over %g %%; SIMULATOR, no RF claim):" % limit,
           "", "| Run | Node | Sessions | Reported TX s | PTT keydowns | Sim airtime s | Difference s | Difference % | Flag |",
           "|---|---|---|---|---|---|---|---|---|"]
    flagged, pcts = [], []
    for r, n, x in rows:
        flag = _tx_flag(x, limit)
        out.append("| %s | %s | %d | %s | %d | %s | %s | %s | %s |" % (
            r["run_id"], n, x.get("sessions") or 0, "–" if x.get("reported_tx_s") is None else fmt(x["reported_tx_s"], 2),
            x.get("ptt_keydowns") or 0, "–" if x.get("sim_airtime_s") is None else fmt(x["sim_airtime_s"], 2),
            "–" if x.get("diff_s") is None else "%+.2f" % x["diff_s"],
            "–" if x.get("diff_pct") is None else "%+.2f" % x["diff_pct"], "**%s**" % flag if flag else ""))
        if x.get("diff_pct") is not None:
            pcts.append(abs(x["diff_pct"]))
        if flag:
            flagged.append("%s %s (%s; run dir `%s`)" % (r["run_id"], n, flag, r["tx_check"].get("run_dir")))
    out += ["", "%d nodes in %d runs; |difference| mean %s %%, max %s %%." % (
        len(rows), len({r["run_id"] for r, _, _ in rows}),
        fmt(sum(pcts) / len(pcts), 2) if pcts else "–", fmt(max(pcts), 2) if pcts else "–")]
    out += ["", "Flagged: %s." % "; ".join(flagged) if flagged else "No node flagged."]
    return out


def tx_check_annotations(runs, cap=TX_ANNOTATIONS_MAX):
    """GitHub Actions annotation lines for the tx_check flags (station #715):
    a `::warning` per flagged node, at most `cap` (past that, the last one
    names the rest), or one `::notice` when none is flagged. Nothing when
    no result has the block."""
    rows = tx_check_rows(runs)
    if not rows:
        return []
    limit = rows[0][0]["tx_check"].get("limit_pct", 2.0)
    bad = []
    for r, n, x in rows:
        flag = _tx_flag(x, limit)
        if flag:
            bad.append(("s0 tx check %s %s" % (r["run_id"], n),
                        "%s: reported own TX %s s vs sim airtime %s s (%s %%), %s; %d sessions, %d PTT keydowns; "
                        "run dir %s. SIMULATOR." % (
                            r["run_id"] + " " + n, "–" if x.get("reported_tx_s") is None else fmt(x["reported_tx_s"], 2),
                            "–" if x.get("sim_airtime_s") is None else fmt(x["sim_airtime_s"], 2),
                            "–" if x.get("diff_pct") is None else "%+.2f" % x["diff_pct"], flag,
                            x.get("sessions") or 0, x.get("ptt_keydowns") or 0, r["tx_check"].get("run_dir"))))
    if not bad:
        pcts = [abs(x["diff_pct"]) for _, _, x in rows if x.get("diff_pct") is not None]
        return ["::notice title=s0 tx check::%d nodes in %d runs within %g %% of the sim's airtime "
                "(max |difference| %s %%). SIMULATOR." % (
                    len(rows), len({r["run_id"] for r, _, _ in rows}), limit,
                    fmt(max(pcts), 2) if pcts else "–")]
    shown = bad if len(bad) <= cap else bad[:cap - 1]
    out = ["::warning title=%s::%s" % (t, m.replace("\n", " ")) for t, m in shown]
    if len(bad) > len(shown):
        out.append("::warning title=s0 tx check summary::%d more flagged nodes not annotated (per-step cap): %s" % (
            len(bad) - len(shown), ", ".join(t[len("s0 tx check "):] for t, _ in bad[len(shown):])))
    return out


PEER_AUTH_FIELDS = ("caller_sessions_03", "responder_sessions_03", "caller_handshake_bytes_per_session",
                    "responder_handshake_bytes_per_session", "caller_tags", "responder_tags",
                    "caller_tag_bytes", "responder_tag_bytes", "caller_item_tag_overhead_pct",
                    "responder_item_tag_overhead_pct", "caller_auth_pct_of_link", "responder_auth_pct_of_link",
                    "parse_errors")


def peer_auth_fields(r):
    """Flat per-run peer-auth columns (station #312) from a result's
    peer_auth block; all None for runs without one."""
    pa = r.get("peer_auth") or {}
    sides = pa.get("sides") or {}
    out = {}
    for k in PEER_AUTH_FIELDS:
        if k == "parse_errors":
            out[k] = pa.get("parse_errors")
            continue
        side, field = k.split("_", 1)
        out[k] = (sides.get(side) or {}).get(field)
    return out


# Station #576: the run inputs that must be identical for an off and a
# require run to be compared. Everything arm_c4 records about the scenario,
# not the outcome; the arm is compared without its "-auth-<policy>" suffix.
PAIR_SETTINGS = ("implementation", "profile", "profile_def", "workload", "corpus", "compression", "hops",
                 "seed", "drop_at", "drop_hop", "start_jitter_s", "blackout_s", "blackout_schedule",
                 "profile_schedule", "one_way_delay_s", "return_workload")


def pair_settings(r):
    """The settings an off / require pair must share (station #576), as a
    hashable key built from a run result."""
    arm = r.get("arm") or ""
    policy = r.get("peer_auth_policy")
    if policy and arm.endswith("-auth-" + policy):
        arm = arm[:-len("-auth-" + policy)]
    return json.dumps([arm] + [r.get(k) for k in PAIR_SETTINGS], sort_keys=True)


def peer_auth_tables(rows, settings=None):
    """Markdown lines for OCP 0.3 peer authentication (station #312): the
    cost per run, then off against require on identical scenario settings.
    `settings` maps run id to `pair_settings` (station #576): runs pair only
    when those match, and a run with no single counterpart is listed as
    unpaired. None when no run set a peer-auth policy."""
    rs = [r for r in rows if r.get("peer_auth")]
    if not rs:
        return []
    settings = settings or {}

    def v(x, d=None):
        return "–" if x is None else (fmt(x, d) if d is not None else str(x))

    def scen(r):
        return "%s/%s%s h%s%s%s%s%s%s%s" % (r["profile"], r["workload"],
                                  "+ret-" + r["return_workload"] if r.get("return_workload") else "",
                                  r.get("hops", "–"),
                                  " drop%d%%" % int(r["drop_at"] * 100) if r["drop_at"] else "",
                                  # station #576: a forced drop's blackout and hop
                                  " bo%gs" % r["blackout_s"] if r["drop_at"] and r.get("blackout_s") else "",
                                  " dh%d" % r["drop_hop"] if r.get("drop_hop") else "",
                                  " blackouts " + r["blackout_plan"] if r.get("blackout_plan") else "",
                                  " profiles " + r["profile_plan"] if r.get("profile_plan") else "",
                                  " delay %gs" % r["one_way_delay_s"] if r.get("one_way_delay_s") else "")
    out = ["", "Peer authentication cost per run (OCP 0.3, ADR-026; Rust to Rust; handshake = HELLO "
           "handshake fields + the 0.3 version entry; ADR-026 estimated ~50 B per side and 16 B per message):", "",
           "| Run | Policy | Scenario | Seed | 0.3 sessions caller / responder | Handshake B per session caller / "
           "responder | Tags caller / responder | Tag bytes caller / responder | ITEM tag overhead % caller / "
           "responder | Auth % of link caller / responder | Parse errors |",
           "|---|---|---|---|---|---|---|---|---|---|---|"]
    for r in sorted(rs, key=lambda x: x["run_id"]):
        out.append("| %s | %s | %s | %s | %s / %s | %s / %s | %s / %s | %s / %s | %s / %s | %s / %s | %s |" % (
            r["run_id"], r["peer_auth"], scen(r), r["seed"],
            v(r["pa_caller_sessions_03"]), v(r["pa_responder_sessions_03"]),
            v(r["pa_caller_handshake_bytes_per_session"]), v(r["pa_responder_handshake_bytes_per_session"]),
            v(r["pa_caller_tags"]), v(r["pa_responder_tags"]),
            v(r["pa_caller_tag_bytes"]), v(r["pa_responder_tag_bytes"]),
            v(r["pa_caller_item_tag_overhead_pct"], 2), v(r["pa_responder_item_tag_overhead_pct"], 2),
            v(r["pa_caller_auth_pct_of_link"], 2), v(r["pa_responder_auth_pct_of_link"], 2),
            v(r["pa_parse_errors"])))
    # station #576: pair only on identical settings, one run per policy
    groups = defaultdict(lambda: defaultdict(list))
    for r in rs:
        groups[settings.get(r["run_id"], r["run_id"])][r["peer_auth"]].append(r)
    both, unpaired = [], []
    for p in groups.values():
        if len(p.get("off", [])) == 1 and len(p.get("require", [])) == 1:
            o, q = p["off"][0], p["require"][0]
            both.append(((scen(o), o["seed"]), {"off": o, "require": q}))
        else:
            unpaired += [x for xs in p.values() for x in xs]
    both.sort(key=lambda kp: (kp[0][0], kp[0][1], kp[1]["off"]["run_id"]))
    if both:
        out += ["", "Peer authentication off vs require, same scenario and seed (completion and resumes should "
                "match; airtime is the cost):", "",
                "| Scenario | Seed | Completion off / require | Return completion off / require | "
                "Airtime s off / require | Airtime change | Mid-item resumes off / require | Attempts off / require |",
                "|---|---|---|---|---|---|---|---|"]
        for (sc, seed), p in both:
            o, q = p["off"], p["require"]

            def c(x):
                return "–" if x is None else "%.0f%%" % (100 * x)
            ch = ("%+.1f%%" % (100.0 * (q["airtime_total_s"] - o["airtime_total_s"]) / o["airtime_total_s"])
                  if o["airtime_total_s"] and q["airtime_total_s"] is not None else "–")
            out.append("| %s | %s | %s / %s | %s / %s | %s / %s | %s | %s / %s | %s / %s |" % (
                sc, seed, c(o["completion"]), c(q["completion"]),
                c(o.get("return_completion")), c(q.get("return_completion")),
                v(o["airtime_total_s"], 1), v(q["airtime_total_s"], 1), ch,
                v(o.get("mid_item_resumes")), v(q.get("mid_item_resumes")),
                v(o["attempts"]), v(q["attempts"])))
    unpaired = [r for r in unpaired if r["peer_auth"] in ("off", "require")]
    if unpaired:
        out += ["", "Not paired (no single run with the other policy on identical settings: arm, "
                + ", ".join(PAIR_SETTINGS) + "; station #576): "
                + ", ".join("%s (%s, %s)" % (r["run_id"], r["peer_auth"], scen(r))
                            for r in sorted(unpaired, key=lambda x: x["run_id"]))]
    return out


def snr_cell(r):
    """A calls result's effective in-burst SNR3k: the `--snr-db` override,
    marked "(set)", else the profile's value."""
    pd = r.get("profile_def") or {}
    return "%s%s" % (fmt(pd.get("target_inburst_snr3k_db")), " (set)" if pd.get("snr_overridden") else "")


def _snr_key(r):
    snr = (r.get("profile_def") or {}).get("target_inburst_snr3k_db")
    return -snr if snr is not None else 0


def calls_tables(calls):
    """Markdown lines for call-cost and contention results (arm_calls.py,
    schema oceanmail-s0-calls-1); none when there are none. Both tables
    show the effective SNR, so runs that differ only in `--snr-db` are
    told apart (station #534)."""
    out = []
    cost = sorted((r for r in calls if r.get("scenario") == "call-cost"),
                  key=lambda r: (r["profile"], _snr_key(r), r["seed"]))
    if cost:
        out += ["", "Connect-call cost (Mercury CONNECT, no mail; connect time in virtual seconds):", "",
                "| Profile | In-burst SNR3k dB | Seed | Calls | Connected | Miss rate | Connect s median | p90 | "
                "Caller airtime s / connected call | Shore airtime s / connected call | "
                "Caller airtime s / missed call | Half-open | Late blocks |",
                "|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for r in cost:
            out.append("| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |" % (
                r["profile"], snr_cell(r), r["seed"],
                r.get("calls_made", "–"), r.get("calls_connected", "–"),
                "–" if r.get("miss_rate") is None else "%.0f%%" % (100 * r["miss_rate"]),
                fmt(r.get("connect_s_median")), fmt(r.get("connect_s_p90")),
                fmt(r.get("caller_airtime_s_per_connected_call_median")),
                fmt(r.get("shore_airtime_s_per_connected_call_median")),
                fmt(r.get("caller_airtime_s_per_missed_call_median")),
                r.get("half_open_calls", "–"), r.get("late_blocks", "–")))
    cont = sorted((r for r in calls if r.get("scenario") == "contention"),
                  key=lambda r: (r["profile"], _snr_key(r), r["boats"], r["hidden_boats"], r["backoff_s"], r["seed"]))
    if cont:
        out += ["", "Window contention (N boats, one small mail each, one shore Station, one window):", "",
                "| Profile | In-burst SNR3k dB | Boats | Boats hear each other | Backoff s | Window s | Seed | "
                "Completed in window | After window | First connect s | All completed s | Call attempts | "
                "Airtime s | Wasted airtime s | Late blocks |",
                "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"]
        for r in cont:
            out.append("| %s | %s | %s | %s | %s | %s | %s | %s of %s | %s | %s | %s | %s | %s | %s | %s |" % (
                r["profile"], snr_cell(r), r["boats"], "no" if r["hidden_boats"] else "yes", fmt(r["backoff_s"], 0),
                fmt(r["window_s"], 0), r["seed"], r.get("completed_sessions_in_window", "–"), r["boats"],
                r.get("sessions_completed_after_window", "–"), fmt(r.get("time_to_first_connect_s")),
                fmt(r.get("time_to_all_completed_s")), r.get("call_attempts_total", "–"),
                fmt(r.get("airtime_total_s")), fmt(r.get("wasted_airtime_s")), r.get("late_blocks", "–")))
    return out


def main():
    p = argparse.ArgumentParser()
    p.add_argument("dir", nargs="?")
    p.add_argument("--csv")
    p.add_argument("--md")
    p.add_argument("--items", action="store_true", help="item-size report (CMP-7, CMP-1, CMP-2)")
    p.add_argument("--ocp-bin", help="with --items: measure this oceanmail-ocp binary's enqueue")
    p.add_argument("--seeds", default="1-5", help="with --items: seed range, default 1-5")
    p.add_argument("--json", help="with --items: write every per-item row and the summary here")
    p.add_argument("--gate-ocp3", action="store_true",
                   help="exit 1 when the OCP-3 (a) or (b) verdict is FAIL, with the OCP-3 tables on stderr "
                        "(INSUFFICIENT and no run in the scenario exit 0)")
    p.add_argument("--tx-annotations", action="store_true",
                   help="print only the reported-TX check (station #715) as GitHub Actions annotations")
    a = p.parse_args()
    if a.items:
        rows, summary, md = items_report(_seeds(a.seeds), a.ocp_bin)
        if a.json:
            with open(a.json, "w") as f:
                json.dump({"evidence_level": "SIMULATOR", "not_on_air": True,
                           "ocp_bin": a.ocp_bin, "summary": summary, "items": rows}, f, indent=1)
        if a.md:
            with open(a.md, "w") as fh:
                fh.write(md)
        print(md)
        return
    if not a.dir:
        p.error("RESULTS_DIR is required unless --items is given")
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
    if a.tx_annotations:
        print("\n".join(tx_check_annotations(runs)))
        return
    # arm_calls.py records sim_final.late_blocks too: same SIM-5 rule
    calls, late_calls = split_late(calls)
    late += late_calls
    rows = []
    for r in runs:
        rows.append({
            "run_id": r["run_id"], "arm": r["arm"], "profile": r["profile"], "workload": r["workload"],
            "seed": r["seed"], "drop_at": r.get("drop_at"),
            # station #576: a forced drop's blackout length and hop
            "blackout_s": r.get("blackout_s"), "drop_hop": r.get("drop_hop"),
            # station #215: blackouts planned by a seeded schedule (0 = none)
            "blackouts": len(r.get("blackout_schedule") or []),
            "blackouts_fired": len((r.get("drop") or {}).get("blackouts") or []),
            # the whole plan, so runs with other plans are never paired (#485 review)
            "blackout_plan": blackout_plan(r),
            # station #216: profiles changed part-way ("" = one profile)
            "profile_plan": profile_plan(r),
            "profile_changes_fired": len(r.get("profile_changes") or []),
            "mails": r["mail_count"],
            "payload_bytes": r["payload_bytes"], "object_bytes": r["object_bytes"],
            # station #567: what the objects are (arm_c4 --item-format) and
            # the items delivered, for CMP-7 (None without a per-item check)
            "item_format": r.get("compression"),
            **delivered_items(r),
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
            # station #329; absent in results written before it: shown as "–"
            **{"progress_" + k: (r.get("progress") or {}).get(k) for k in PROGRESS_FIELDS},
            # station #135: why the bound is unknown (a session summary missing)
            "progress_missing_summaries": "; ".join((r.get("progress") or {}).get("missing_summaries") or []) or None,
            # station #312; absent in results written before it
            "hops": r.get("hops"), "return_workload": r.get("return_workload"),
            "return_completion": r.get("return_completion"),
            "mid_item_resumes": (len((r.get("resume_points") or {}).get("mid_item_resumes") or [])
                                 if r.get("resume_points") else None),
            "peer_auth": r.get("peer_auth_policy"),
            **{"pa_" + k: x for k, x in peer_auth_fields(r).items()},
            # station #331; absent in results written before it
            **{"turnarounds_" + k: x for k, x in turnaround_fields(r).items()},
            # station #326; absent in results written before it (no delay)
            "one_way_delay_s": r.get("one_way_delay_s") or 0,
            "guard_timeouts_caller": (r.get("guard_timeouts") or {}).get("caller"),
            "guard_timeouts_responder": (r.get("guard_timeouts") or {}).get("responder"),
        })
    if a.csv and rows:
        with open(a.csv, "w", newline="") as f:
            w = csv.DictWriter(f, fieldnames=list(rows[0].keys()))
            w.writeheader()
            w.writerows(rows)
    elif a.csv:
        # Nothing kept (every run late, or no arm runs): an older CSV at this
        # path must not pass for this result (station #861).
        if os.path.lexists(a.csv):
            os.remove(a.csv)
            print("summarize.py: no kept runs, so %s was removed (it held an older result)" % a.csv,
                  file=sys.stderr)
        else:
            print("summarize.py: no kept runs, so no CSV was written to %s" % a.csv, file=sys.stderr)
    groups = defaultdict(list)
    for r in rows:
        if r["drop_at"] or r["blackouts"] or r["profile_plan"] or r["one_way_delay_s"]:
            continue
        # mail-item runs apart from the size-model ones (station #567)
        groups[(arm_label(r["arm"], r["item_format"]), r["profile"], r["workload"])].append(r)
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
    mixed = defaultdict(lambda: defaultdict(lambda: [0.0, 0.0, []]))
    for r in runs:
        if (r.get("drop_at") or r.get("blackout_schedule") or r.get("profile_schedule")
                or r.get("one_way_delay_s") or r.get("completion") is None):
            continue
        # the clean-run table's arm label, so mail-v1 and mail-v2 runs of
        # one seed are never summed together (station #567)
        key = (arm_label(r["arm"], r.get("compression")), r["profile"])
        m = mixed[key][r["seed"]]
        air = (r.get("total") or {}).get("airtime_total_s")
        if air is None:
            continue
        m[0] += air
        m[1] += (r.get("delivered_payload_bytes") or (r["payload_bytes"] if r.get("completion") == 1.0 else 0)) / 1024.0
        m[2].append(r["workload"])
    out += ["", "Mixed workload (small + medium + attach + burst20 per seed; airtime summed over all four, divided by delivered KB):", "",
            "| Arm | Profile | seeds with all 4 workloads | Mixed airtime s/KB median | min | max |", "|---|---|---|---|---|---|"]
    for (arm, prof), seeds in sorted(mixed.items(), key=lambda kv: (kv[0][0], order.get(kv[0][1], 9))):
        # each of the four workloads exactly once: a seed with fewer, more or
        # repeated runs is not a mixed-workload seed (station #567 review)
        vals = [v[0] / v[1] for v in seeds.values() if sorted(v[2]) == MIXED_WORKLOADS and v[1] > 0]
        out.append("| %s | %s | %d | %s | %s | %s |" % (arm, prof, len(vals), fmt(pct(vals, .5), 2),
                                                        fmt(min(vals), 2) if vals else "–",
                                                        fmt(max(vals), 2) if vals else "–"))
    drops = [r for r in rows if r["drop_at"]]
    for r in drops:
        # the no-drop baseline at the same one-way delay (#537 Codex review),
        # so a delayed drop run is not charged for what the delay costs
        base = [x["tnc_up_total"] for x in rows if not x["drop_at"] and not x["blackouts"] and not x["profile_plan"]
                and x["one_way_delay_s"] == r["one_way_delay_s"] and x["arm"] == r["arm"]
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
                r["arm"], r["profile"] + (" (delay %gs)" % r["one_way_delay_s"] if r["one_way_delay_s"] else ""),
                int(r["drop_at"] * 100), r["seed"], 100 * (r["completion"] or 0),
                r["tnc_write_excess_bytes"],
                "–" if r["resent_item_bytes_received"] is None else r["resent_item_bytes_received"],
                r["attempts"], r["duplicates"]))
    out += blackout_table(runs)
    out += profile_change_table(runs)
    out += cmp7_table(rows)
    out += delay_table(rows)
    out += progress_table(rows)
    out += turnaround_table(runs)
    verdicts = {}
    out += ocp3a_table(runs, late, verdicts)
    out += ocp3b_table(runs, late, verdicts)
    out += resume_wait_table(runs)
    out += tx_check_table(runs)
    out += peer_auth_tables(rows, {r["run_id"]: pair_settings(r) for r in runs})
    out += calls_tables(calls)
    out += discarded_md(late)
    md = "\n".join(out) + "\n"
    if a.md:
        with open(a.md, "w") as f:
            f.write(md)
    print(md)
    if a.gate_ocp3:
        status, report = ocp3_gate(verdicts)
        print("\n".join(report), file=sys.stderr)
        sys.exit(status)


if __name__ == "__main__":
    main()
