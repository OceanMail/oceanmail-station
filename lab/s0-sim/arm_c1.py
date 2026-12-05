#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Arm C1 (today's 0.2 path) in the S0 simulator, single hop or a chain.

Path per hop: uux (mail object, uuxcomp-like transform) -> Taylor UUCP fork
(protocol y) -> HERMES uucpd/uuport -> counting proxy -> Mercury (-x sock)
-> s0sim Watterson channel -> Mercury -> uucpd -> uucico slave -> uuxqt ->
omsink (lab stand-in for crmail).

Writes one JSON result per run. Every result carries
evidence_level=SIMULATOR and must never be presented as on-air.
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import s0lib   # noqa: E402
from uucp_nodes import UucpNode  # noqa: E402


def git_rev(path):
    try:
        return subprocess.run(["git", "-C", path, "rev-parse", "HEAD"], capture_output=True,
                              text=True).stdout.strip()
    except OSError:
        return None


def hermes_rev():
    import uucp_nodes
    d = os.path.dirname(os.path.realpath(uucp_nodes.UUCPD))
    sha = os.path.join(d, "hermes-net.sha")
    if os.path.exists(sha):
        return open(sha).read().strip()
    return git_rev(os.path.dirname(d))


def drop_watcher(lab, node, expected, frac, blackout_s, state):
    """Black out the channel once `node` (the receiver) has been handed
    frac*expected bytes by its Mercury, i.e. bytes that really crossed the
    simulated air. Bytes the sender has merely queued into Mercury do not count."""
    base = lab.proxies[node]["data"].counters()["down"]
    target = base + int(expected * frac)
    while not state.get("done"):
        now = lab.proxies[node]["data"].counters()["down"]
        if now >= target:
            state["drop_at_rx_bytes"] = now - base
            state["drop_wall"] = time.time()
            state["reply"] = lab.sim_cmd("blackout all %d" % blackout_s)
            return
        time.sleep(0.05)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--workload", default="small", choices=sorted(corpus.WORKLOADS))
    p.add_argument("--compression", default="uuxcomp-like", choices=["uuxcomp-like", "shared-xz"])
    p.add_argument("--hops", type=int, default=1)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--drop-at", type=float, default=None, help="fraction of payload (0-1) for a forced drop")
    p.add_argument("--blackout-s", type=int, default=240)
    p.add_argument("--session-timeout", type=int, default=3600)
    p.add_argument("--retry-wait-s", type=int, default=90)
    p.add_argument("--out", required=True)
    p.add_argument("--slot", type=int, default=0, help="parallel lab slot (ports)")
    a = p.parse_args()

    run_id = "c1-%s-%s-%s-h%d-s%d%s" % (a.profile, a.workload, a.compression, a.hops, a.seed,
                                         "-drop%02d" % int(a.drop_at * 100) if a.drop_at else "")
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    names = ["N%d" % i for i in range(a.hops + 1)]
    links = [(names[i], names[i + 1]) for i in range(a.hops)]
    msgs = corpus.workload(a.workload, a.seed)
    enc = corpus.uuxcomp_like if a.compression == "uuxcomp-like" else corpus.shared_precompress
    objs = [enc(m) for m in msgs]
    expected = {hashlib.sha256(m).hexdigest(): len(m) for m in msgs}
    # uuxcomp-like strips headers, so the delivered message differs from the
    # source; the delivered hash to expect is that of the transformed message.
    import lzma
    expected_delivered = {hashlib.sha256(lzma.decompress(o)).hexdigest(): len(m) for o, m in zip(objs, msgs)}

    result = {
        "schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR",
        "not_on_air": True, "arm": "C1", "run_id": run_id,
        "profile": a.profile, "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1],
                                              "No_dBHz": s0lib.no_for(a.profile)},
        "workload": a.workload, "corpus": corpus.CORPUS_VERSION, "compression": a.compression,
        "hops": a.hops, "seed": a.seed, "drop_at": a.drop_at,
        "mail_count": len(msgs), "payload_bytes": sum(len(m) for m in msgs),
        "object_bytes": sum(len(o) for o in objs),
        "pins": {"mercury": git_rev(os.path.dirname(s0lib.MERCURY)),
                 "hermes_net": hermes_rev(),
                 "uucp": subprocess.run(["dpkg-query", "-W", "-f", "${Version}", "uucp"],
                                        capture_output=True, text=True).stdout},
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    lab = s0lib.Lab(run_dir, names, links, a.profile, seed=1000 * a.seed + 7, slot=a.slot)
    nodes = []
    try:
        lab.start()
        for i, n in enumerate(names):
            nb = [names[j] for j in (i - 1, i + 1) if 0 <= j < len(names)]
            node = UucpNode(run_dir, n, lab.ports[n]["tnc"], nb)
            node.setup()
            node.start()
            nodes.append(node)
        time.sleep(3)
        path = "!".join(names[1:])
        for o in objs:
            nodes[0].queue(path, o)
        result["queued_jobs_before"] = len(nodes[0].jobs())
        snap0 = lab.snapshot()
        hops = []
        drop_state = {}
        for h in range(a.hops):
            src, dst = nodes[h], nodes[h + 1]
            if h > 0:
                # forwarded work is created by uuxqt on the relay
                src.run_uuxqt()
            hs = lab.snapshot()
            if a.drop_at is not None and h == 0:
                exp_up = result["object_bytes"]
                threading.Thread(target=drop_watcher, args=(lab, dst.name, exp_up, a.drop_at,
                                                            a.blackout_s, drop_state), daemon=True).start()
            attempts = []
            if h > 0:
                # A relay's uuxqt queues the rest of the path and Taylor UUCP
                # starts uucico for it on its own; let that call run.
                t_auto = time.time()
                while time.time() - t_auto < a.session_timeout:
                    time.sleep(2)
                    if not src.busy() and (not src.jobs() or time.time() - t_auto > 20):
                        break
                lab.wait_quiet(6, 300)
                if not src.jobs():
                    attempts.append({"rc": "auto", "wall_s": round(time.time() - t_auto, 1), "jobs_left": 0})
            for attempt in range(3):
                if attempts and attempts[-1]["jobs_left"] == 0:
                    break
                rc, dur = src.call(dst.name, a.session_timeout,
                                   os.path.join(src.dir, "evidence", "uucico-%d-%d.log" % (h, attempt)))
                lab.wait_quiet(6, 300)
                left = src.jobs()
                attempts.append({"rc": rc, "wall_s": round(dur, 1), "jobs_left": len(left)})
                if not left:
                    break
                if not drop_state.get("reply"):
                    # Let uucpd finish its own teardown/cooldown before the
                    # next call, as UUCP's retry timer would.
                    time.sleep(a.retry_wait_s)
                    lab.wait_quiet(6, 300)
                if drop_state.get("reply") and attempt == 0:
                    # wait out the blackout before retrying
                    rem = drop_state["drop_wall"] + a.blackout_s + 5 - time.time()
                    if rem > 0:
                        time.sleep(rem)
                    lab.wait_quiet(6, 300)
            drop_state["done"] = True
            dst.run_uuxqt()
            he = lab.snapshot()
            hops.append({"hop": h, "from": src.name, "to": dst.name, "attempts": attempts,
                         **s0lib.delta(hs, he, run_dir)})
        snap1 = lab.snapshot()
        result["hop_results"] = hops
        result["total"] = s0lib.delta(snap0, snap1, run_dir)
        result["drop"] = {k: v for k, v in drop_state.items() if k != "done"} or None
        arr = nodes[-1].arrivals()
        got = {r[1] for r in arr}
        result["delivered"] = len(got & set(expected_delivered))
        result["duplicates"] = len(arr) - len(got)
        result["completion"] = result["delivered"] / len(msgs)
        result["delivered_payload_bytes"] = sum(expected_delivered[h] for h in got & set(expected_delivered))
        tot_air = result["total"]["airtime_total_s"]
        dkb = result["delivered_payload_bytes"] / 1024.0
        result["airtime_s_per_delivered_kb"] = round(tot_air / dkb, 3) if dkb else None
        occ = sum(h["occupancy_s"] or 0 for h in hops)
        result["occupancy_s"] = round(occ, 2)
        result["occupancy_s_per_delivered_kb"] = round(occ / dkb, 3) if dkb else None
        up = sum(v["up"] for v in result["total"]["tnc_bytes"].values())
        down = sum(v["down"] for v in result["total"]["tnc_bytes"].values())
        result["tnc_bytes_up_total"] = up
        result["tnc_up_per_payload"] = round(up / result["payload_bytes"], 3)
        result["tnc_up_per_object"] = round(up / result["object_bytes"], 3)
        if drop_state.get("reply"):
            result["resume_waste_bytes"] = max(0, result["total"]["tnc_bytes"]["N0"]["up"] - result["object_bytes"])
        # evidence each side can truthfully observe
        result["evidence"] = {
            "sender_observable": "transferred" if not nodes[0].jobs() else "queued",
            "sender_cannot_observe": ["in_remote_mailbox", "receipt_returned"],
            "harness_ground_truth": "in_remote_mailbox" if result["completion"] == 1.0 else "partial",
            "note": "UUCP removes the job once the peer confirms the file; with uux the remote "
                    "execution (mailbox) is not reported back to the sender.",
        }
        result["sim_final"] = lab.stats()
    finally:
        for n in nodes:
            n.copy_logs()
            n.stop()
        lab.stop()
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    print(json.dumps({k: result.get(k) for k in ("run_id", "completion", "airtime_s_per_delivered_kb",
                                                 "occupancy_s_per_delivered_kb", "tnc_up_per_object",
                                                 "duplicates", "resume_waste_bytes")}))


if __name__ == "__main__":
    main()
