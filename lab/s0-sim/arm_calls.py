#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""S0 backlog scenarios: connect-call cost and window contention.

Measurement plan section 5.5 (S0 backlog: calling and contention). Two
scenarios, both SIMULATOR ONLY:

  call-cost    One boat calls one shore Station N times with Mercury's own
               connect call (raw TNC CONNECT, no mail). Per call: did it
               connect, how long it took (virtual time), and the airtime both
               ends spent. --snr-db overrides the profile's in-burst SNR3k so a
               sweep below `poor` keeps the poor multipath/Doppler preset.

  contention   N boats, each with one small mail queued, call one shore
               Station inside one rendezvous window. Boats run the Station's
               Rust `oceanmail-ocp send`; the shore runs `oceanmail-ocp
               listen`. --hidden cuts every boat-to-boat path (boats hear only
               the shore); without it every boat hears every other boat.
               --backoff-s B > 0 adds a random start delay and a random,
               doubling retry delay; 0 means call at once and redial at once.

evidence_level=SIMULATOR. Nothing here is on-air evidence.
"""
import argparse
import hashlib
import json
import os
import random
import shutil
import statistics
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus        # noqa: E402
import mercury_tnc   # noqa: E402
import s0lib         # noqa: E402

BLOCK_S = 0.02
SHORE = "S0"


def fp(b):
    """OCP content fingerprint as the store names items (as arm_c4.py)."""
    return hashlib.sha256(b).digest()[:16].hex()


def pctl(values, q):
    """Nearest-rank percentile; None for an empty list."""
    if not values:
        return None
    v = sorted(values)
    return v[min(len(v) - 1, max(0, int(round(q * (len(v) - 1)))))]


def base_result(a, scenario, run_id):
    snr = s0lib.PROFILES[a.profile][1] if a.snr_db is None else a.snr_db
    return {"schema": "oceanmail-s0-calls-1", "evidence_level": "SIMULATOR", "not_on_air": True,
            "scenario": scenario, "candidate": False, "run_id": run_id, "profile": a.profile,
            "profile_def": {"preset": s0lib.PROFILES[a.profile][0], "target_inburst_snr3k_db": snr,
                            "snr_overridden": a.snr_db is not None,
                            "No_dBHz": s0lib.no_for(a.profile, a.snr_db)},
            "seed": a.seed, "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}


def finish(a, result, lab):
    st = lab.stats()
    result["sim_final"] = st
    # A run that fell behind real time is flagged, not hidden.
    result["late_blocks"] = st["late_blocks"]
    result["max_late_ms"] = st["max_late_ms"]


# ------------------------------------------------------------------ call-cost

def run_call_cost(a):
    tag = a.profile if a.snr_db is None else "%s-snr%g" % (a.profile, a.snr_db)
    run_id = "callcost-%s-n%d-s%d" % (tag, a.calls, a.seed)
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    result = base_result(a, "call-cost", run_id)
    result.update({"calls_planned": a.calls, "call_timeout_s": a.call_timeout_s,
                   "gap_s": a.gap_s})
    boat = "B1"
    lab = s0lib.Lab(run_dir, [SHORE, boat], [(SHORE, boat)], a.profile, seed=1000 * a.seed + 11,
                    slot=a.slot, snr_db=a.snr_db)
    calls = []
    try:
        lab.start()
        shore = mercury_tnc.Ctl(lab.ports[SHORE]["tnc"])
        shore.send("MYCALL %s" % SHORE)
        shore.send("LISTEN ON")
        shore_data = mercury_tnc.open_data(lab.ports[SHORE]["tnc"] + 1)
        ctl = mercury_tnc.Ctl(lab.ports[boat]["tnc"])
        ctl.send("MYCALL %s" % boat)
        ctl.send("LISTEN OFF")
        data = mercury_tnc.open_data(lab.ports[boat]["tnc"] + 1)
        if shore_data is None or data is None:
            raise RuntimeError("could not open a Mercury data port")
        time.sleep(2)
        rng = random.Random(a.seed)
        for i in range(a.calls):
            # Random phase against the fading process, so calls sample it.
            time.sleep(a.gap_s + rng.uniform(0, a.gap_s))
            ctl.disc.clear()
            shore.disc.clear()
            with ctl.cv:
                ctl.lines.clear()
            with shore.cv:
                shore.lines.clear()
            s0 = lab.stats()
            ctl.send("CONNECT %s %s" % (boat, SHORE))
            ln = ctl.wait(lambda l: l.startswith("CONNECTED") or l == "DISCONNECTED", a.call_timeout_s)
            s1 = lab.stats()
            connected = bool(ln and ln.startswith("CONNECTED"))
            outcome = "connected" if connected else ("refused_or_failed" if ln else "timeout")
            shore_saw = shore.wait(lambda l: l.startswith("CONNECTED"), 2.0 if connected else 0.1) is not None
            rec = {"call": i, "outcome": outcome, "shore_reported_connected": shore_saw,
                   "connect_virtual_s": round((s1["block"] - s0["block"]) * BLOCK_S, 2),
                   "caller_airtime_s": round(s1["airtime_s"][boat] - s0["airtime_s"][boat], 2),
                   "shore_airtime_s": round(s1["airtime_s"][SHORE] - s0["airtime_s"][SHORE], 2)}
            # Tear down (or abort a pending call) and let the channel go quiet.
            if not ctl.disc.is_set():
                ctl.send("DISCONNECT")
                ctl.disc.wait(a.call_timeout_s)
            lab.wait_quiet(4, 120)
            s2 = lab.stats()
            rec["teardown_airtime_s"] = round(sum(s2["airtime_s"].values()) - sum(s1["airtime_s"].values()), 2)
            calls.append(rec)
        ok = [c for c in calls if c["outcome"] == "connected"]
        missed = [c for c in calls if c["outcome"] != "connected"]
        dur = [c["connect_virtual_s"] for c in ok]
        result.update({
            "calls": calls, "calls_made": len(calls), "calls_connected": len(ok),
            "miss_rate": round(len(missed) / len(calls), 4) if calls else None,
            "connect_s_median": round(statistics.median(dur), 2) if dur else None,
            "connect_s_p90": pctl(dur, 0.9),
            "connect_s_min": min(dur) if dur else None, "connect_s_max": max(dur) if dur else None,
            "caller_airtime_s_per_connected_call_median":
                round(statistics.median(c["caller_airtime_s"] for c in ok), 2) if ok else None,
            "shore_airtime_s_per_connected_call_median":
                round(statistics.median(c["shore_airtime_s"] for c in ok), 2) if ok else None,
            "caller_airtime_s_per_missed_call_median":
                round(statistics.median(c["caller_airtime_s"] for c in missed), 2) if missed else None,
            "half_open_calls": sum(1 for c in calls if c["shore_reported_connected"] != (c["outcome"] == "connected")),
        })
        finish(a, result, lab)
    finally:
        lab.stop()
    return result


# ------------------------------------------------------------------ contention

def boat_worker(a, lab, boat, dirs, t_start, t_end, rng, out, errors):
    """Thread body: a boat that fails must fail the run, not look idle."""
    try:
        boat_loop(a, lab, boat, dirs, t_start, t_end, rng, out)
    except BaseException as e:  # noqa: BLE001 - reported and re-raised by the caller
        errors[boat] = repr(e)


def boat_loop(a, lab, boat, dirs, t_start, t_end, rng, out):
    """One boat: dial until its mail has custody or the window closes."""
    attempts = []
    delay = rng.uniform(0, a.backoff_s) if a.backoff_s > 0 else 0.0
    k = 0
    while True:
        if delay > 0:
            time.sleep(max(0.0, min(delay, t_end - time.time())))
        if time.time() >= t_end:
            break
        b0 = lab.stats()["block"]
        t0 = time.time()
        sp = subprocess.Popen(
            [a.ocp_bin, "send", "--tnc-port", str(lab.ports[boat]["tnc"]), "--mycall", boat, "--peer", SHORE,
             "--queue", os.path.join(dirs[boat], "queue"), "--sent", os.path.join(dirs[boat], "sent"),
             "--state", os.path.join(dirs[boat], "state"), "--connect-attempts", "1",
             "--guard-s", str(a.guard_s), "--tnc-log", os.path.join(dirs[boat], "caller-tnc.log")],
            stdout=subprocess.DEVNULL,
            stderr=open(os.path.join(dirs[boat], "sender-%d.log" % k), "w"), start_new_session=True)
        try:
            # A session that started inside the window may finish after it;
            # it then counts as not completed in the window (see result).
            rc = sp.wait(timeout=max(1.0, t_end - time.time()) + a.overrun_s)
        except subprocess.TimeoutExpired:
            rc = "timeout"
            try:
                os.killpg(sp.pid, 9)
            except ProcessLookupError:
                pass
            sp.wait()
        t1 = time.time()
        b1 = lab.stats()["block"]
        left = [f for f in os.listdir(os.path.join(dirs[boat], "queue")) if not f.startswith(".")]
        attempts.append({"attempt": k, "rc": rc, "start_s": round(t0 - t_start, 2), "end_s": round(t1 - t_start, 2),
                         "b0": b0, "b1": b1, "custody": not left})
        if not left:
            break
        k += 1
        # Doubling random back-off, capped at 8x; 0 = redial at once
        # (1 s floor so Mercury can return to idle).
        delay = rng.uniform(0, a.backoff_s * min(2 ** k, 8)) if a.backoff_s > 0 else 1.0
    out[boat] = attempts


def run_contention(a):
    if not (a.ocp_bin and os.access(a.ocp_bin, os.X_OK)):
        raise SystemExit("contention needs --ocp-bin pointing at an executable oceanmail-ocp")
    tag = a.profile if a.snr_db is None else "%s-snr%g" % (a.profile, a.snr_db)
    run_id = "contention-%s-b%d-%s-bo%g-w%d-s%d" % (tag, a.boats, "hidden" if a.hidden else "audible",
                                                     a.backoff_s, a.window_s, a.seed)
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    boats = ["B%d" % (i + 1) for i in range(a.boats)]
    links = [(SHORE, b) for b in boats]
    if not a.hidden:
        links += [(x, y) for i, x in enumerate(boats) for y in boats[i + 1:]]
    result = base_result(a, "contention", run_id)
    result.update({"boats": a.boats, "hidden_boats": a.hidden, "window_s": a.window_s,
                   "backoff_s": a.backoff_s, "backoff": "random-doubling" if a.backoff_s > 0 else "none",
                   "links": ["%s-%s" % l for l in links], "workload": "small", "corpus": corpus.CORPUS_VERSION,
                   "implementation": "rust-station"})
    dirs, expected = {}, {}
    for n in [SHORE] + boats:
        dirs[n] = os.path.join(run_dir, "ocp-" + n)
        for sub in ("queue", "sent", "store", "state"):
            os.makedirs(os.path.join(dirs[n], sub))
    for i, b in enumerate(boats):
        # A different mail per boat: equal fingerprints would be one item.
        obj = corpus.uuxcomp_like(corpus.workload("small", a.seed * 100 + i)[0])
        expected[b] = fp(obj)
        open(os.path.join(dirs[b], "queue", "mail-000"), "wb").write(obj)
    lab = s0lib.Lab(run_dir, [SHORE] + boats, links, a.profile, seed=1000 * a.seed + 13, slot=a.slot,
                    snr_db=a.snr_db)
    listener = None
    try:
        lab.start()
        lp = os.path.join(dirs[SHORE], "listener.log")
        listener = subprocess.Popen(
            [a.ocp_bin, "listen", "--tnc-port", str(lab.ports[SHORE]["tnc"]), "--store",
             os.path.join(dirs[SHORE], "store"), "--station", SHORE],
            stdout=subprocess.DEVNULL, stderr=open(lp, "w"), start_new_session=True)
        t_wait = time.time() + 120
        while time.time() < t_wait and listener.poll() is None and "listening" not in open(lp).read():
            time.sleep(0.5)
        # No responder is a harness failure, not a contention result: stop
        # here (no result file) and keep the run directory's logs.
        if listener.poll() is not None or "listening" not in open(lp).read():
            raise RuntimeError("shore listener not ready (see %s)" % lp)
        snap0 = lab.snapshot()
        t_start = time.time()
        t_end = t_start + a.window_s
        out, errors, threads = {}, {}, {}
        for i, b in enumerate(boats):
            th = threading.Thread(target=boat_worker, args=(a, lab, b, dirs, t_start, t_end,
                                                            random.Random("%d-%s" % (a.seed, b)), out, errors),
                                  daemon=True)
            th.start()
            threads[b] = th
        t_join = time.time() + a.window_s + a.overrun_s + 60
        for th in threads.values():
            th.join(max(0.0, t_join - time.time()))
        # A boat that crashed, hung or returned nothing is a harness failure,
        # not a boat that made no calls: stop here (no result file).
        bad = ["%s: %s" % (b, errors[b]) for b in boats if b in errors]
        bad += ["%s: worker still running" % b for b in boats if threads[b].is_alive()]
        bad += ["%s: no result" % b for b in boats if b not in out and b not in errors
                and not threads[b].is_alive()]
        if bad:
            raise RuntimeError("boat worker failed (logs in %s): %s" % (run_dir, "; ".join(bad)))
        lab.wait_quiet(4, 120)
        snap1 = lab.snapshot()
        total = s0lib.delta(snap0, snap1, run_dir)
        result["shore_listener_alive_at_end"] = listener.poll() is None

        store = os.path.join(dirs[SHORE], "store")
        held = {f for f in os.listdir(store) if not f.endswith((".part", ".meta"))
                and fp(open(os.path.join(store, f), "rb").read()) == f}
        per_boat, useful_spans, first_connect = {}, [], []
        keyed = s0lib.keyed_intervals(run_dir, snap1["sim"]["block"])
        useful_blocks = 0
        for b in boats:
            att = out[b]
            won = [x for x in att if x["custody"]]
            # The window is a wall-clock deadline (boat_loop closes it on wall
            # time). The sim is paced to wall clock; if it fell behind, wall
            # time is the later of the two, so wall time decides.
            in_window = bool(won) and won[0]["end_s"] <= a.window_s and expected[b] in held
            # First CONNECTED the boat's Mercury reported (TNC control line).
            conn = [w - t_start for (w, d, line) in lab.proxies[b]["ctl"].lines
                    if d == "down" and line.startswith("CONNECTED") and w >= t_start]
            if conn:
                first_connect.append(round(conn[0], 2))
            if in_window:
                span = (won[0]["b0"], won[0]["b1"])
                useful_spans.append(span)
                useful_blocks += s0lib.keyed_blocks_within(keyed.get(b, []), [span])
            # Late = the sender itself saw custody, after the deadline. A copy
            # the shore holds with no sender-side completion is a different
            # state (custody not confirmed to the boat) and is counted apart.
            late = bool(won) and won[0]["end_s"] > a.window_s and expected[b] in held
            per_boat[b] = {"attempts": att, "attempts_made": len(att), "custody_at_shore": expected[b] in held,
                           "completed_in_window": in_window, "completed_after_window": late,
                           "shore_held_without_sender_custody": expected[b] in held and not won,
                           "first_connected_s": round(conn[0], 2) if conn else None,
                           "completed_at_s": won[0]["end_s"] if won else None,
                           "airtime_s": total["airtime_s"].get(b)}
        useful_blocks += s0lib.keyed_blocks_within(keyed.get(SHORE, []), useful_spans)
        useful_s = round(useful_blocks * BLOCK_S, 2)
        completed = sum(1 for v in per_boat.values() if v["completed_in_window"])
        done_at = [v["completed_at_s"] for v in per_boat.values() if v["completed_in_window"]]
        result.update({
            "per_boat": per_boat, "total": total,
            "completed_sessions_in_window": completed,
            "completion": round(completed / a.boats, 4),
            "sessions_completed_after_window": sum(1 for v in per_boat.values() if v["completed_after_window"]),
            "shore_held_without_sender_custody": sum(1 for v in per_boat.values()
                                                     if v["shore_held_without_sender_custody"]),
            "time_to_first_connect_s": min(first_connect) if first_connect else None,
            "time_to_first_completed_session_s": min(done_at) if done_at else None,
            "time_to_all_completed_s": max(done_at) if completed == a.boats else None,
            "call_attempts_total": sum(v["attempts_made"] for v in per_boat.values()),
            "airtime_total_s": total["airtime_total_s"],
            "useful_airtime_s": useful_s,
            "wasted_airtime_s": round(max(0.0, total["airtime_total_s"] - useful_s), 2),
            "wasted_airtime_fraction": round(max(0.0, total["airtime_total_s"] - useful_s)
                                             / total["airtime_total_s"], 4) if total["airtime_total_s"] else None,
            "definitions": {
                "session_completed_after_window": "the sender saw custody (its queue emptied) at a time past "
                                                  "the window and the shore holds the mail",
                "shore_held_without_sender_custody": "the shore holds the mail but no send of that boat ended "
                                                     "with custody (killed or failed after the shore stored it)",
                "completed_session": "the boat's mail has OCP custody at the shore (fingerprint-verified in "
                                     "the shore store) and its send ended inside the window",
                "useful_airtime": "keyed time of a boat inside its own completing send, plus keyed time of "
                                  "the shore inside any completing send (connect call included); "
                                  "a send that completes after the window is not useful to that window",
                "wasted_airtime": "all keyed time of all stations from window start until the channel went "
                                  "quiet, minus useful airtime",
                "time_to_first_connect": "window start to the first CONNECTED any boat's Mercury reported",
            },
        })
        finish(a, result, lab)
    finally:
        if listener:
            try:
                os.killpg(listener.pid, 9)
            except ProcessLookupError:
                pass
        lab.stop()
    return result


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("scenario", choices=["call-cost", "contention"])
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--snr-db", type=float, default=None,
                   help="override the profile's in-burst SNR3k (dB); the multipath/Doppler preset stays")
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--out", required=True)
    g = p.add_argument_group("call-cost")
    g.add_argument("--calls", type=int, default=30)
    g.add_argument("--call-timeout-s", type=float, default=120,
                   help="a call with no CONNECTED after this long is a miss and is aborted")
    g.add_argument("--gap-s", type=float, default=5, help="quiet gap before each call (plus 0..gap random)")
    g = p.add_argument_group("contention")
    g.add_argument("--boats", type=int, default=2)
    g.add_argument("--hidden", action="store_true", help="boats cannot hear each other")
    g.add_argument("--window-s", type=int, default=300, help="rendezvous window length")
    g.add_argument("--backoff-s", type=float, default=0,
                   help="random back-off base in seconds; 0 = no back-off")
    g.add_argument("--guard-s", type=int, default=120, help="oceanmail-ocp send --guard-s")
    g.add_argument("--overrun-s", type=int, default=60,
                   help="let a session that began in the window run this long past it before it is killed")
    g.add_argument("--ocp-bin", help="path to the Rust oceanmail-ocp binary")
    a = p.parse_args()
    result = run_call_cost(a) if a.scenario == "call-cost" else run_contention(a)
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    keys = (("run_id", "calls_made", "calls_connected", "miss_rate", "connect_s_median", "connect_s_p90")
            if a.scenario == "call-cost" else
            ("run_id", "completed_sessions_in_window", "time_to_first_connect_s", "wasted_airtime_s",
             "airtime_total_s", "late_blocks"))
    print(json.dumps({k: result.get(k) for k in keys}))


if __name__ == "__main__":
    main()
