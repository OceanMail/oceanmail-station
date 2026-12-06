#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Long-chain hop-capacity test without radio (measurement plan §5.4, §6).

Builds a chain N0 - N1 - ... - N<hops> on plain loopback TCP and sends one
mail object from N0 to N<hops>, store-and-forward, one hop at a time. This
tests path handling and per-hop overhead, NOT airtime: there is no Mercury
and no channel model here.

  uucp: Taylor UUCP fork, bang path N1!N2!...!N<hops>!omsink, relays forward
        with `forward ANY`; per-hop sessions over TCP (protocol i).
  nncp: NNCP with a via list of all intermediate nodes (one encrypted
        transit wrapper per hop); per-hop nncp-call over TCP.

Pass = the object arrives intact at N<hops> with no built-in limit hit.
"""
import argparse
import hashlib
import json
import os
import shutil
import socket
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
from uucp_nodes import UucpNode  # noqa: E402
os.environ.setdefault("S0_NNCP_ONLINEDEADLINE", "2")  # loopback: no HF round trip
import arm_nncp  # noqa: E402


def tcp_acceptor(port, spawn):
    ln = socket.socket()
    ln.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    ln.bind(("127.0.0.1", port))
    ln.listen(4)

    def loop():
        while True:
            try:
                c, _ = ln.accept()
            except OSError:
                return
            p = spawn(c.fileno())
            c.close()
            threading.Thread(target=p.wait, daemon=True).start()
    threading.Thread(target=loop, daemon=True).start()
    return ln


def run_uucp(hops, run_dir, payload):
    names = ["N%d" % i for i in range(hops + 1)]
    ports = {n: 50000 + i for i, n in enumerate(names)}
    nodes = []
    lns = []
    res = {"transport": "uucp", "hops": hops}
    try:
        for i, n in enumerate(names):
            nb = [names[j] for j in (i - 1, i + 1) if 0 <= j < len(names)]
            node = UucpNode(run_dir, n, None, nb, transport="tcp", tcp_ports=ports)
            node.setup()
            node.start()
            nodes.append(node)
            lns.append(tcp_acceptor(ports[n], lambda fd, node=node: subprocess.Popen(
                ["nsenter", "-t", str(node.pid), "-m", "-i", "-p", "--", "/usr/sbin/uucico"],
                stdin=fd, stdout=fd, stderr=subprocess.DEVNULL, pass_fds=(fd,))))
        path = "!".join(names[1:])
        res["bang_path_chars"] = len(path)
        obj = corpus.uuxcomp_like(payload)
        t0 = time.time()
        nodes[0].queue(path, obj)
        per_hop = []
        for h in range(hops):
            src, dst = nodes[h], nodes[h + 1]
            t_h = time.time()
            if h > 0:
                # relay: uuxqt re-queues the rest of the path (uucp + uux to the
                # next node) and Taylor starts uucico for it on its own
                src.run_uuxqt()
            for _ in range(100):
                if not src.jobs():
                    break
                time.sleep(0.1)
            rc = "auto"
            if src.jobs():
                rc, _ = src.call(dst.name, 120, os.path.join(src.dir, "evidence", "uucico.log"))
            if src.jobs():
                res["stalled_at_hop"] = h
                break
            per_hop.append({"hop": h, "rc": rc, "wall_s": round(time.time() - t_h, 2)})
        nodes[-1].run_uuxqt()
        res["wall_s"] = round(time.time() - t0, 1)
        arr = nodes[-1].arrivals()
        want = hashlib.sha256(__import__("lzma").decompress(obj)).hexdigest()
        res["delivered"] = any(a[1] == want for a in arr)
        res["per_hop"] = per_hop
        # Execute-file growth along the path: the X. file carries the remaining path
        res["x_file_note"] = "UUCP forwards by re-running uux on each relay with the remaining bang path"
        if not res["delivered"]:
            # find where it stopped
            for n in nodes:
                n.copy_logs()
            res["last_logs"] = {}
            for n in nodes[-3:]:
                p = os.path.join(n.dir, "log", "Log")
                if os.path.exists(p):
                    res["last_logs"][n.name] = open(p).read()[-1500:]
    finally:
        for ln in lns:
            ln.close()
        for n in nodes:
            n.stop()
    return res


def run_nncp(hops, run_dir, payload):
    names = ["N%d" % i for i in range(hops + 1)]
    ports = {n: 51000 + i for i, n in enumerate(names)}
    nodes = [arm_nncp.NncpNode(run_dir, n) for n in names]
    daemons = []
    res = {"transport": "nncp", "hops": hops}
    try:
        def addr_for(me, other):
            return "127.0.0.1:%d" % ports[other.name]

        def via_for(i, j):
            if abs(i - j) <= 1:
                return None
            step = 1 if j > i else -1
            return list(range(i + step, j, step))
        for i, n in enumerate(nodes):
            n.write_cfg(nodes, i, addr_for, via_for)
        for n in nodes[1:]:
            daemons.append(subprocess.Popen(["nncp-daemon", "-cfg", n.cfg, "-bind", "127.0.0.1:%d" % ports[n.name],
                                             "-quiet"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        time.sleep(1)
        t0 = time.time()
        nodes[0].queue(names[-1], payload, nocompress=True)
        res["packet_bytes_at_origin"] = nodes[0].outbound_bytes()
        per_hop = []
        for h in range(hops):
            src, dst = nodes[h], nodes[h + 1]
            if h > 0:
                src.toss()
            size = src.outbound_bytes()
            rc, dur = src.call(dst, 120, os.path.join(src.dir, "evidence", "call.log"))
            per_hop.append({"hop": h, "rc": rc, "wall_s": round(dur, 2), "tx_bytes_before": size,
                            "left": src.pending_tx()})
            if src.pending_tx():
                res["stalled_at_hop"] = h
                break
        nodes[-1].toss()
        res["wall_s"] = round(time.time() - t0, 1)
        want = hashlib.sha256(payload).hexdigest()
        res["delivered"] = any(a[1] == want for a in nodes[-1].arrivals())
        res["per_hop"] = per_hop
    finally:
        for d in daemons:
            d.kill()
    return res


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--transport", choices=["uucp", "nncp"], required=True)
    p.add_argument("--hops", type=int, default=64)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    run_dir = "/tmp/s0runs/chain-%s-%d" % (a.transport, a.hops)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    payload = corpus.workload("medium", 1)[0]
    res = (run_uucp if a.transport == "uucp" else run_nncp)(a.hops, run_dir, payload)
    res.update({"schema": "oceanmail-s0-chain-1", "evidence_level": "SIMULATOR (loopback TCP, no radio)",
                "not_on_air": True, "payload_bytes": len(payload),
                "finished_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())})
    with open(a.out, "w") as f:
        json.dump(res, f, indent=1)
    print(json.dumps({k: res.get(k) for k in ("transport", "hops", "delivered", "wall_s", "stalled_at_hop",
                                              "packet_bytes_at_origin")}))


if __name__ == "__main__":
    main()
