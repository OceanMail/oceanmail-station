#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Arm C4: the OCP 0.1 prototype (ADR-014) in the S0 simulator, one hop or a chain.

Per hop: ocp.py send -> mercury_tnc.py call -> counting proxy -> Mercury
(-x sock) -> s0sim Watterson channel -> Mercury -> mercury_tnc.py listen ->
ocp.py recv -> durable store. A relay that took custody forwards the same
items to the next hop (the harness plays GRID/CONTROL's "next hop" choice).

Objects are the same uuxcomp-like objects M0 sends, so compression is
equal across arms. evidence_level=SIMULATOR; never present as on-air.
"""
import argparse
import hashlib
import json
import os
import shutil
import random
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import ocp_rx  # noqa: E402
import s0lib   # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))


def fp(data):
    return hashlib.sha256(data).digest()[:16].hex()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--workload", default="small", choices=sorted(corpus.WORKLOADS))
    p.add_argument("--hops", type=int, default=1)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--drop-at", type=float, default=None)
    p.add_argument("--blackout-s", type=int, default=240)
    p.add_argument("--attempts", type=int, default=3)
    p.add_argument("--retry-wait-s", type=int, default=30)
    p.add_argument("--guard-s", type=int, default=900)
    p.add_argument("--session-timeout", type=int, default=5400)
    p.add_argument("--start-jitter-s", type=float, default=0.0,
                   help="wait a seeded random 0..N s before each call, so the session start does not sit at the "
                        "same phase of Mercury's internal timers for every run (0 = off, as before)")
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--impl", default="python", choices=["python", "rust", "rust-caller", "rust-responder"],
                   help="OCP implementation: the Python prototype (ocp.py), the Station's Rust "
                        "oceanmail-ocp with its own Mercury TNC adapter (rust), or Rust on one side "
                        "only (rust-caller, rust-responder) to tell the two apart")
    p.add_argument("--ocp-bin", help="--impl rust: path to the oceanmail-ocp binary")
    p.add_argument("--max-version", default="0.2", choices=["0.1", "0.2"],
                   help="Rust sides speak up to this OCP version (the Python prototype is 0.1 only)")
    p.add_argument("--return-workload", default=None, choices=sorted(corpus.WORKLOADS),
                   help="OCP 0.2 two-way test (--impl rust, one hop): N1 also holds this workload "
                        "for N0 and offers it back in the same calls")
    p.add_argument("--out", required=True)
    a = p.parse_args()
    rust_caller = a.impl in ("rust", "rust-caller")
    rust_responder = a.impl in ("rust", "rust-responder")
    if a.impl != "python" and not (a.ocp_bin and os.access(a.ocp_bin, os.X_OK)):
        p.error("--impl %s needs --ocp-bin pointing at an executable oceanmail-ocp" % a.impl)
    proto = "0.2" if a.impl == "rust" and a.max_version == "0.2" else "0.1"
    if a.return_workload and (proto != "0.2" or a.hops != 1):
        p.error("--return-workload needs --impl rust, --max-version 0.2 and --hops 1")
    vargs = ["--max-version", a.max_version]
    run_id = "c4-%s-%s-uuxcomp-like-h%d-s%d%s%s%s%s%s" % (
        a.profile, a.workload, a.hops, a.seed, "-drop%02d" % int(a.drop_at * 100) if a.drop_at else "",
        "-bo%d" % a.blackout_s if a.drop_at and a.blackout_s != 240 else "",
        {"python": "", "rust": "-rs", "rust-caller": "-rsc", "rust-responder": "-rsr"}[a.impl],
        "-v01" if a.impl != "python" and a.max_version == "0.1" else "",
        "-ret-" + a.return_workload if a.return_workload else "")
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    names = ["N%d" % i for i in range(a.hops + 1)]
    links = [(names[i], names[i + 1]) for i in range(a.hops)]
    msgs = corpus.workload(a.workload, a.seed)
    objs = [corpus.uuxcomp_like(m) for m in msgs]
    expected = {fp(o): len(m) for o, m in zip(objs, msgs)}
    result = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "not_on_air": True,
              "arm": "C4-OCP-" + proto, "candidate": True, "protocol": "OCP %s (prototype)" % proto,
              "implementation": {"python": "python-prototype", "rust": "rust-station",
                                 "rust-caller": "rust-caller+python-responder",
                                 "rust-responder": "python-caller+rust-responder"}[a.impl],
              "run_id": run_id, "profile": a.profile,
              "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1],
                              "No_dBHz": s0lib.no_for(a.profile)},
              "workload": a.workload, "corpus": corpus.CORPUS_VERSION, "compression": "uuxcomp-like",
              "hops": a.hops, "seed": a.seed, "drop_at": a.drop_at, "start_jitter_s": a.start_jitter_s,
              "blackout_s": a.blackout_s if a.drop_at else None,
              "mail_count": len(msgs), "payload_bytes": sum(len(m) for m in msgs),
              "object_bytes": sum(len(o) for o in objs),
              "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    dirs = {}
    for n in names:
        d = os.path.join(run_dir, "ocp-" + n)
        dirs[n] = d
        for sub in ("queue", "sent", "store", "state", "outbox", "outbox-sent", "inbox"):
            os.makedirs(os.path.join(d, sub))
    for k, o in enumerate(objs):
        open(os.path.join(dirs["N0"], "queue", "mail-%03d" % k), "wb").write(o)
    ret_expected = {}
    if a.return_workload:
        rmsgs = corpus.workload(a.return_workload, a.seed + 1000)
        robjs = [corpus.uuxcomp_like(m) for m in rmsgs]
        ret_expected = {fp(o): len(m) for o, m in zip(robjs, rmsgs)}
        for k, o in enumerate(robjs):
            open(os.path.join(dirs["N1"], "outbox", "ret-%03d" % k), "wb").write(o)
        result.update({"return_workload": a.return_workload, "return_mail_count": len(rmsgs),
                       "return_payload_bytes": sum(len(m) for m in rmsgs),
                       "return_object_bytes": sum(len(o) for o in robjs)})
    # capture_data: receiver-side ITEM accounting (resent_item_bytes_received)
    lab = s0lib.Lab(run_dir, names, links, a.profile, seed=1000 * a.seed + 7, slot=a.slot, capture_data=True)
    listeners = []
    lmap = {}
    hops = []
    drop_state = {}
    try:
        lab.start()
        for n in names[1:]:
            lp = os.path.join(dirs[n], "listener.log")
            if rust_responder:
                lcmd = [a.ocp_bin, "listen", "--tnc-port", str(lab.ports[n]["tnc"]), "--store",
                        os.path.join(dirs[n], "store"), "--station", n] + vargs
                if a.return_workload:
                    lcmd += ["--outbox", os.path.join(dirs[n], "outbox"),
                             "--outbox-sent", os.path.join(dirs[n], "outbox-sent")]
            else:
                lcmd = [sys.executable, os.path.join(HERE, "mercury_tnc.py"), "listen", "--port",
                        str(lab.ports[n]["tnc"]), "--mycall", n, "--",
                        sys.executable, os.path.join(HERE, "ocp.py"), "recv", "--store",
                        os.path.join(dirs[n], "store"), "--station", n]
            lmap[n] = subprocess.Popen(
                lcmd,
                stdout=subprocess.DEVNULL, stderr=open(lp, "w"), start_new_session=True)
            listeners.append(lmap[n])
        for n in names[1:]:
            lp = os.path.join(dirs[n], "listener.log")
            t_end = time.time() + 120
            while time.time() < t_end and "listening" not in open(lp).read():
                time.sleep(0.5)
        snap0 = lab.snapshot()
        for h in range(a.hops):
            src, dst = names[h], names[h + 1]
            if h > 0:
                # Mercury serves one TNC client: the relay stops listening
                # before it calls the next hop (a Station would multiplex)
                try:
                    os.killpg(lmap[src].pid, 9)
                except ProcessLookupError:
                    pass
                time.sleep(3)
                # relay forwards what it holds custody of
                st = os.path.join(dirs[src], "store")
                for f in sorted(os.listdir(st)):
                    # .meta sidecars (Rust store) describe an item; they are not items
                    if not f.endswith((".part", ".meta")):
                        shutil.copy(os.path.join(st, f), os.path.join(dirs[src], "queue", f))
            hs = lab.snapshot()
            if a.drop_at is not None and h == 0:
                threading.Thread(target=s0lib.drop_watcher, args=(lab, dst, result["object_bytes"], a.drop_at,
                                                            a.blackout_s, drop_state), daemon=True).start()
            attempts = []
            for att in range(a.attempts):
                if a.start_jitter_s > 0:
                    time.sleep(random.Random(a.seed * 1000 + h * 10 + att).uniform(0, a.start_jitter_s))
                t0 = time.time()
                # own process group so a timeout also takes down the
                # mercury_tnc.py caller that ocp.py send spawned
                sender = [a.ocp_bin] if rust_caller else [sys.executable, os.path.join(HERE, "ocp.py")]
                extra = vargs if rust_caller else []
                if a.return_workload:
                    extra = extra + ["--inbox", os.path.join(dirs[src], "inbox")]
                sp = subprocess.Popen(
                    sender + ["send"] + extra + ["--tnc-port",
                     str(lab.ports[src]["tnc"]), "--mycall", src, "--peer", dst,
                     "--queue", os.path.join(dirs[src], "queue"), "--sent", os.path.join(dirs[src], "sent"),
                     "--state", os.path.join(dirs[src], "state"), "--guard-s", str(a.guard_s),
                     "--tnc-log", os.path.join(dirs[src], "caller-tnc.log")],
                    stdout=subprocess.DEVNULL,
                    stderr=open(os.path.join(dirs[src], "sender-%d-%d.log" % (h, att)), "w"),
                    start_new_session=True)
                try:
                    rc = sp.wait(timeout=a.session_timeout)
                except subprocess.TimeoutExpired:
                    rc = "timeout"
                    try:
                        os.killpg(sp.pid, 9)
                    except ProcessLookupError:
                        pass
                    sp.wait()
                lab.wait_quiet(6, 300)
                left = [f for f in os.listdir(os.path.join(dirs[src], "queue")) if not f.startswith(".")]
                if a.return_workload:
                    left += [f for f in os.listdir(os.path.join(dirs[dst], "outbox")) if not f.startswith(".")]
                attempts.append({"rc": rc, "wall_s": round(time.time() - t0, 1), "items_left": len(left)})
                if not left:
                    break
                if drop_state.get("reply") and att == 0:
                    rem = drop_state["drop_wall"] + a.blackout_s + 5 - time.time()
                    if rem > 0:
                        time.sleep(rem)
                else:
                    time.sleep(a.retry_wait_s)
                lab.wait_quiet(6, 300)
            drop_state["done"] = True
            he = lab.snapshot()
            hops.append({"hop": h, "from": src, "to": dst, "attempts": attempts, **s0lib.delta(hs, he, run_dir)})
        snap1 = lab.snapshot()
        result["hop_results"] = hops
        result["total"] = s0lib.delta(snap0, snap1, run_dir)
        result["drop"] = {k: v for k, v in drop_state.items() if k != "done"} or None
        final = os.path.join(dirs[names[-1]], "store")
        got = set()
        for f in os.listdir(final):
            if f.endswith(".part"):
                continue
            data = open(os.path.join(final, f), "rb").read()
            if fp(data) == f and f in expected:
                got.add(f)
        result["delivered"] = len(got)
        if a.return_workload:
            rgot = set()
            inbox = os.path.join(dirs["N0"], "inbox")
            for f in os.listdir(inbox):
                if f in ret_expected and fp(open(os.path.join(inbox, f), "rb").read()) == f:
                    rgot.add(f)
            result["return_delivered"] = len(rgot)
            result["return_completion"] = len(rgot) / len(ret_expected)
            result["return_delivered_payload_bytes"] = sum(ret_expected[f] for f in rgot)
            both = result["return_delivered_payload_bytes"] + sum(expected[f] for f in got)
            result["airtime_s_per_delivered_kb_both_ways"] = (
                round(result["total"]["airtime_total_s"] / (both / 1024.0), 3) if both else None)
        result["duplicates"] = 0  # store is keyed by fingerprint: a repeat is a no-op by construction
        result["completion"] = len(got) / len(msgs)
        result["delivered_payload_bytes"] = sum(expected[f] for f in got)
        dkb = result["delivered_payload_bytes"] / 1024.0
        result["airtime_s_per_delivered_kb"] = round(result["total"]["airtime_total_s"] / dkb, 3) if dkb else None
        occ = sum(x["occupancy_s"] or 0 for x in hops)
        result["occupancy_s"] = round(occ, 2)
        result["occupancy_s_per_delivered_kb"] = round(occ / dkb, 3) if dkb else None
        up = sum(v["up"] for v in result["total"]["tnc_bytes"].values())
        result["tnc_bytes_up_total"] = up
        result["tnc_up_per_payload"] = round(up / result["payload_bytes"], 3)
        result["tnc_up_per_object"] = round(up / result["object_bytes"], 3)
        if drop_state.get("reply"):
            # Bytes N0 wrote to its TNC beyond the object bytes. Includes bytes
            # Mercury dropped from its TX buffer on link loss, which never went
            # on air, so it is not a re-send count (was resume_waste_bytes).
            result["tnc_write_excess_bytes"] = max(
                0, result["total"]["tnc_bytes"]["N0"]["up"] - result["object_bytes"])
        # Receiver side: ITEM bytes each node got more than once, from the
        # bytes Mercury handed it (see ocp_rx.py). None if a capture did not parse.
        rx = {n: ocp_rx.resent_item_bytes(lab.proxies[n]["data"].captures()) for n in names}
        result["receiver_items"] = rx
        result["resent_item_bytes_received"] = (
            None if any(v["parse_errors"] for v in rx.values())
            else sum(v["resent_item_bytes_received"] for v in rx.values()))
        crec = os.path.join(dirs["N0"], "state", "custody-received.jsonl")
        custody = [json.loads(x) for x in open(crec)] if os.path.exists(crec) else []
        result["evidence"] = {
            "sender_observable": "custody_at_next_hop" if len({c["fp"] for c in custody if c["status"] == 0})
            == len(objs) else "partial_custody",
            "custody_records_at_origin": len(custody),
            "sender_cannot_observe": ["in_remote_mailbox", "receipt_returned"],
            "harness_ground_truth": "verified_at_final_store" if result["completion"] == 1.0 else "partial",
            "note": "OCP custody = the next hop holds a fingerprint-verified durable copy; "
                    "end-to-end delivery needs an OMail receipt object (not run in S0).",
        }
        result["sim_final"] = lab.stats()
    finally:
        for lp in listeners:
            try:
                os.killpg(lp.pid, 9)
            except ProcessLookupError:
                pass
        lab.stop()
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    print(json.dumps({k: result.get(k) for k in ("run_id", "completion", "airtime_s_per_delivered_kb",
                                                 "occupancy_s_per_delivered_kb", "tnc_up_per_object",
                                                 "tnc_write_excess_bytes", "resent_item_bytes_received",
                                                 "return_completion",
                                                 "airtime_s_per_delivered_kb_both_ways")}))


if __name__ == "__main__":
    main()
