#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Arm E3 (NNCP, Band 2 only) / C2 overhead reference in the S0 simulator.

Path per hop: nncp-exec (end-to-end encrypted packet, onion-wrapped per via
hop) -> nncp-call over a "|mercury_tnc.py call" pipe address -> counting proxy
-> Mercury (-x sock) -> s0sim channel -> Mercury -> mercury_tnc.py listen ->
nncp-daemon -ucspi -> nncp-toss -> omsink.

Clean OceanMail-side hand-off only: HERMES's Postfix/uuxcomp NNCP wiring is not
run (the Station does not package that mail glue). NNCP has no plaintext
mode, so this arm can only ever carry Band 2 (ADR-009).

Every result carries evidence_level=SIMULATOR.
"""
import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import s0lib   # noqa: E402
from uucp_nodes import OMSINK  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
# NNCP's sync protocol gives every handshake/read step 10 s by default, which a
# half-duplex HF modem cannot meet (one frame + turnaround is several seconds).
# NNCPDEADLINE is NNCP's documented override for high-latency links.
NNCP_DEADLINE = os.environ.get("S0_NNCPDEADLINE", "1800")
# NNCP closes an online session after `onlinedeadline` seconds with no new
# packets. Over HF a single round trip (including NNCP's padded first payload)
# takes minutes, so the 2 s used on LANs halts the responder mid-handshake.
ONLINE_DEADLINE = int(os.environ.get("S0_NNCP_ONLINEDEADLINE", "180"))
# Stock NNCP 8.10.0 declares a session dead after 2 x PingTimeout (a 1-minute
# constant) without receiving a byte. On half-duplex HF the far end is often
# silent that long while this end sends its padded first message, so stock
# NNCP cannot finish a session over Mercury. The "patched" build
# (patches/nncp-8.10.0-s0-pingtimeout.patch, lab only) reads NNCPPINGTIMEOUT.
PATCHED_DIR = os.environ.get("S0_NNCP_PATCHED_DIR", "/usr/local/lib/oceanmail-s0/nncp-patched")
PING_TIMEOUT = os.environ.get("S0_NNCPPINGTIMEOUT", "900")
os.environ["NNCPDEADLINE"] = NNCP_DEADLINE
KEYS = ("id", "exchpub", "exchprv", "signpub", "signprv", "noiseprv", "noisepub")


def newkeys():
    out = subprocess.run(["nncp-cfgnew", "-nocomments"], capture_output=True, text=True, check=True).stdout
    self_block = out.split("self: {", 1)[1].split("}", 1)[0]
    return {k: re.search(r"\b%s: (\S+)" % k, self_block).group(1) for k in KEYS}


class NncpNode:
    def __init__(self, run_dir, name):
        self.name = name
        self.dir = os.path.join(run_dir, "nncp-%s" % name)
        self.cfg = os.path.join(self.dir, "nncp.json")
        self.inbox = os.path.join(self.dir, "inbox")
        self.keys = newkeys()
        self.listener = None
        for d in ("spool", "inbox", "bin", "evidence"):
            os.makedirs(os.path.join(self.dir, d), exist_ok=True)
        sink = os.path.join(self.dir, "bin", "omsink")
        with open(sink, "w") as f:
            f.write(OMSINK % {"inbox": self.inbox})
        os.chmod(sink, 0o755)

    def write_cfg(self, nodes, idx, addr_for, via_for):
        neigh = {"self": {k: self.keys[k] for k in ("id", "exchpub", "signpub", "noisepub")}}
        neigh["self"]["exec"] = {"omsink": [os.path.join(self.dir, "bin", "omsink")]}
        for j, other in enumerate(nodes):
            if j == idx:
                continue
            e = {k: other.keys[k] for k in ("id", "exchpub", "signpub")}
            if abs(j - idx) == 1:
                e["noisepub"] = other.keys["noisepub"]
                a = addr_for(self, other)
                if a:
                    e["addrs"] = {"link": a}
                e["onlinedeadline"] = ONLINE_DEADLINE
            v = via_for(idx, j)
            if v:
                e["via"] = [nodes[k].keys["id"] for k in v]
            e["exec"] = {"omsink": [os.path.join(self.dir, "bin", "omsink")]}
            neigh[other.name] = e
        cfg = {"spool": os.path.join(self.dir, "spool"), "log": os.path.join(self.dir, "evidence", "nncp.log"),
               "self": self.keys, "neigh": neigh}
        with open(self.cfg, "w") as f:
            json.dump(cfg, f, indent=1)

    def queue(self, dest, payload, nocompress):
        args = ["nncp-exec", "-cfg", self.cfg, "-quiet", "-nice", "P"]
        if nocompress:
            args.append("-nocompress")
        r = subprocess.run(args + [dest, "omsink"], input=payload, capture_output=True, timeout=60)
        if r.returncode != 0:
            raise RuntimeError("nncp-exec: %s" % r.stderr.decode(errors="replace"))

    def outbound_bytes(self):
        tot = 0
        for root, _, files in os.walk(os.path.join(self.dir, "spool")):
            if "/tx" in root and "/." not in root:
                for f in files:
                    if not f.startswith(".") and not f.endswith(".part") and not f.endswith(".lock"):
                        tot += os.path.getsize(os.path.join(root, f))
        return tot

    def pending_tx(self):
        return sum(1 for root, _, files in os.walk(os.path.join(self.dir, "spool"))
                   if root.endswith("/tx") for f in files if not f.startswith(".") and not f.endswith(".lock"))

    def call(self, peer, timeout, logpath):
        t0 = time.time()
        try:
            r = subprocess.run(["nncp-call", "-cfg", self.cfg, "-noprogress", "-onlinedeadline", str(ONLINE_DEADLINE), peer.name],
                               capture_output=True, timeout=timeout)
            rc, out = r.returncode, r.stdout + r.stderr
        except subprocess.TimeoutExpired as e:
            rc, out = "timeout", (e.stdout or b"") + (e.stderr or b"")
        with open(logpath, "wb") as f:
            f.write(out)
        return rc, time.time() - t0

    def toss(self):
        r = subprocess.run(["nncp-toss", "-cfg", self.cfg, "-quiet"], capture_output=True, timeout=120)
        return r.returncode

    def arrivals(self):
        p = os.path.join(self.inbox, "arrivals.log")
        if not os.path.exists(p):
            return []
        return [l.split() for l in open(p).read().splitlines() if l.strip()]


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--workload", default="small", choices=sorted(corpus.WORKLOADS))
    p.add_argument("--compression", default="nncp-native", choices=["nncp-native", "shared-xz"])
    p.add_argument("--nncp-build", default="patched", choices=["stock", "patched"])
    p.add_argument("--hops", type=int, default=1)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--drop-at", type=float, default=None)
    p.add_argument("--blackout-s", type=int, default=240)
    p.add_argument("--session-timeout", type=int, default=3600)
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--out", required=True)
    a = p.parse_args()

    run_id = "e3-%s-%s-%s-h%d-s%d%s%s" % (a.profile, a.workload, a.compression, a.hops, a.seed,
                                           "-drop%02d" % int(a.drop_at * 100) if a.drop_at else "",
                                           "-stock" if a.nncp_build == "stock" else "")
    if a.nncp_build == "patched":
        os.environ["PATH"] = PATCHED_DIR + os.pathsep + os.environ["PATH"]
        os.environ["NNCPPINGTIMEOUT"] = PING_TIMEOUT
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    names = ["N%d" % i for i in range(a.hops + 1)]
    links = [(names[i], names[i + 1]) for i in range(a.hops)]
    msgs = corpus.workload(a.workload, a.seed)
    if a.compression == "shared-xz":
        objs = [corpus.shared_precompress(m) for m in msgs]
    else:
        objs = msgs
    import lzma
    expected = {hashlib.sha256(lzma.decompress(o) if a.compression == "shared-xz" else o).hexdigest(): len(m)
                for o, m in zip(objs, msgs)}
    result = {
        "schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "arm": "E3-NNCP", "bands": "Band 2 only (no plaintext mode)", "run_id": run_id,
        "profile": a.profile, "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1],
                                              "No_dBHz": s0lib.no_for(a.profile)},
        "workload": a.workload, "corpus": corpus.CORPUS_VERSION, "compression": a.compression,
        "hops": a.hops, "seed": a.seed, "drop_at": a.drop_at,
        "mail_count": len(msgs), "payload_bytes": sum(len(m) for m in msgs),
        "object_bytes": sum(len(o) for o in objs),
        "pins": {"nncp_binary": shutil.which("nncp-call"), "mercury": subprocess.run(["git", "-C", os.path.dirname(s0lib.MERCURY), "rev-parse", "HEAD"],
                                           capture_output=True, text=True).stdout.strip(),
                 "nncp": subprocess.run(["nncp-call", "-version"], capture_output=True,
                                        text=True).stdout.strip().splitlines()[0]},
        "nncp_deadline_s": int(NNCP_DEADLINE), "nncp_onlinedeadline_s": ONLINE_DEADLINE,
        "nncp_build": a.nncp_build,
        "nncp_pingtimeout_s": int(PING_TIMEOUT) if a.nncp_build == "patched" else 60,
        "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
    }
    lab = s0lib.Lab(run_dir, names, links, a.profile, seed=1000 * a.seed + 7, slot=a.slot)
    nodes = [NncpNode(run_dir, n) for n in names]
    try:
        lab.start()

        def addr_for(me, other):
            return "|%s %s call --port %d --mycall %s --peer %s" % (
                sys.executable, os.path.join(HERE, "mercury_tnc.py"), lab.ports[me.name]["tnc"], me.name, other.name)

        def via_for(i, j):
            # route through the chain: for a non-adjacent destination, the
            # via list is the intermediate nodes, nearest first
            if abs(i - j) <= 1:
                return None
            step = 1 if j > i else -1
            return list(range(i + step, j, step))
        for i, n in enumerate(nodes):
            n.write_cfg(nodes, i, addr_for, via_for)
        for i, n in enumerate(nodes):
            if i == 0:
                continue
            n.listener = subprocess.Popen(
                [sys.executable, os.path.join(HERE, "mercury_tnc.py"), "listen", "--port", str(lab.ports[n.name]["tnc"]),
                 "--mycall", n.name, "--", "nncp-daemon", "-cfg", n.cfg, "-ucspi", "-quiet"],
                stdout=subprocess.DEVNULL, stderr=open(os.path.join(n.dir, "evidence", "listener.log"), "w"),
                start_new_session=True)
        # relays also need to call onward: give relays a listener too (above)
        time.sleep(3)
        for o in objs:
            nodes[0].queue(names[-1], o, a.compression == "shared-xz")
        result["spool_tx_bytes_before"] = nodes[0].outbound_bytes()
        snap0 = lab.snapshot()
        hops = []
        drop_state = {}
        for h in range(a.hops):
            src, dst = nodes[h], nodes[h + 1]
            hs = lab.snapshot()
            if a.drop_at is not None and h == 0:
                from arm_c1 import drop_watcher
                threading.Thread(target=drop_watcher, args=(lab, dst.name, result["spool_tx_bytes_before"],
                                                            a.drop_at, a.blackout_s, drop_state), daemon=True).start()
            attempts = []
            for attempt in range(3):
                rc, dur = src.call(dst, a.session_timeout,
                                   os.path.join(src.dir, "evidence", "call-%d-%d.log" % (h, attempt)))
                lab.wait_quiet(6, 300)
                left = src.pending_tx()
                attempts.append({"rc": rc, "wall_s": round(dur, 1), "pkts_left": left})
                if not left:
                    break
                if drop_state.get("reply") and attempt == 0:
                    rem = drop_state["drop_wall"] + a.blackout_s + 5 - time.time()
                    if rem > 0:
                        time.sleep(rem)
                    lab.wait_quiet(6, 300)
            drop_state["done"] = True
            dst.toss()
            he = lab.snapshot()
            hops.append({"hop": h, "from": src.name, "to": dst.name, "attempts": attempts,
                         **s0lib.delta(hs, he, run_dir)})
        snap1 = lab.snapshot()
        result["hop_results"] = hops
        result["total"] = s0lib.delta(snap0, snap1, run_dir)
        result["drop"] = {k: v for k, v in drop_state.items() if k != "done"} or None
        arr = nodes[-1].arrivals()
        got = {r[1] for r in arr}
        result["delivered"] = len(got & set(expected))
        result["duplicates"] = len(arr) - len(got)
        result["completion"] = result["delivered"] / len(msgs)
        result["delivered_payload_bytes"] = sum(expected[h] for h in got & set(expected))
        dkb = result["delivered_payload_bytes"] / 1024.0
        tot_air = result["total"]["airtime_total_s"]
        result["airtime_s_per_delivered_kb"] = round(tot_air / dkb, 3) if dkb else None
        occ = sum(h["occupancy_s"] or 0 for h in hops)
        result["occupancy_s"] = round(occ, 2)
        result["occupancy_s_per_delivered_kb"] = round(occ / dkb, 3) if dkb else None
        up = sum(v["up"] for v in result["total"]["tnc_bytes"].values())
        result["tnc_bytes_up_total"] = up
        result["tnc_up_per_payload"] = round(up / result["payload_bytes"], 3)
        result["tnc_up_per_object"] = round(up / result["object_bytes"], 3)
        if drop_state.get("reply"):
            result["resume_waste_bytes"] = max(0, result["total"]["tnc_bytes"]["N0"]["up"]
                                               - result["spool_tx_bytes_before"])
        result["evidence"] = {
            "sender_observable": "transferred_to_neighbour" if not nodes[0].pending_tx() else "queued",
            "sender_cannot_observe": ["in_remote_mailbox", "receipt_returned"],
            "harness_ground_truth": "in_remote_mailbox" if result["completion"] == 1.0 else "partial",
            "note": "nncp-call removes a packet after the neighbour confirms its checksum. NNCP ACK packets "
                    "(nncp-ack / -autotoss-gen-ack) could return end-to-end receipt, but need a return trip; not enabled here.",
        }
        result["sim_final"] = lab.stats()
    finally:
        for n in nodes:
            if n.listener:
                try:
                    os.killpg(n.listener.pid, 9)
                except ProcessLookupError:
                    pass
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
