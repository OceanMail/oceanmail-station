#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""M0: the Mercury floor in the S0 simulator. NOT a transport candidate.

Sends the same compressed mail objects C4 sends (uuxcomp-like size model) as
one raw byte stream over a single Mercury ARQ session: CONNECT, write bytes,
DISCONNECT. No framing, no custody, no resume, no receipt. It measures the
airtime any layer on Mercury's ARQ must spend anyway (teardown waits until the
far end holds every byte, using the harness's knowledge of the size), so the overhead each
real arm adds above Mercury can be read off directly. The thin layer
(C4/E5, ADR-014 proposed) would sit just above this floor.

evidence_level=SIMULATOR.
"""
import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import s0lib   # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--workload", default="small", choices=sorted(corpus.WORKLOADS))
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--timeout", type=int, default=5400)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    run_id = "m0-%s-%s-uuxcomp-like-h1-s%d" % (a.profile, a.workload, a.seed)
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    msgs = corpus.workload(a.workload, a.seed)
    blob = b"".join(corpus.uuxcomp_like(m) for m in msgs)
    src = os.path.join(run_dir, "blob.bin")
    dst = os.path.join(run_dir, "received.bin")
    open(src, "wb").write(blob)
    result = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "not_on_air": True,
              "arm": "M0-mercury-floor", "candidate": False, "run_id": run_id, "profile": a.profile,
              "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1],
                              "No_dBHz": s0lib.no_for(a.profile)},
              "workload": a.workload, "corpus": corpus.CORPUS_VERSION, "compression": "uuxcomp-like",
              "hops": 1, "seed": a.seed, "mail_count": len(msgs),
              "payload_bytes": sum(len(m) for m in msgs), "object_bytes": len(blob),
              "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    lab = s0lib.Lab(run_dir, ["N0", "N1"], [("N0", "N1")], a.profile, seed=1000 * a.seed + 7, slot=a.slot)
    lst = None
    try:
        lab.start()
        lst = subprocess.Popen([sys.executable, os.path.join(HERE, "mercury_tnc.py"), "listen", "--port",
                                str(lab.ports["N1"]["tnc"]), "--mycall", "N1", "--", "sh", "-c", "cat >> %s" % dst],
                               stdout=subprocess.DEVNULL, stderr=open(os.path.join(run_dir, "listener.log"), "w"),
                               start_new_session=True)
        lpath = os.path.join(run_dir, "listener.log")
        t_end = time.time() + 120
        while time.time() < t_end and "listening" not in open(lpath).read():
            time.sleep(0.5)
        s0 = lab.snapshot()
        try:
            r = subprocess.run([sys.executable, os.path.join(HERE, "mercury_tnc.py"), "call", "--port",
                                str(lab.ports["N0"]["tnc"]), "--mycall", "N0", "--peer", "N1",
                                "--connect-attempts", "3", "--hold-until-file", dst, "--hold-size", str(len(blob))],
                               stdin=open(src, "rb"), stdout=subprocess.DEVNULL,
                               stderr=open(os.path.join(run_dir, "caller.log"), "w"), timeout=a.timeout)
            rc = r.returncode
        except subprocess.TimeoutExpired:
            rc = "timeout"
        lab.wait_quiet(6, 300)
        s1 = lab.snapshot()
        got = open(dst, "rb").read() if os.path.exists(dst) else b""
        d = s0lib.delta(s0, s1, run_dir)
        ok = hashlib.sha256(got).digest() == hashlib.sha256(blob).digest()
        result.update({"rc": rc, "total": d, "received_bytes": len(got), "intact": ok,
                       "completion": 1.0 if ok else 0.0})
        dkb = result["payload_bytes"] / 1024.0
        if ok:
            result["airtime_s_per_delivered_kb"] = round(d["airtime_total_s"] / dkb, 3)
            result["occupancy_s"] = d["occupancy_s"]
            result["occupancy_s_per_delivered_kb"] = round(d["occupancy_s"] / dkb, 3)
        result["sim_final"] = lab.stats()
    finally:
        if lst:
            try:
                os.killpg(lst.pid, 9)
            except ProcessLookupError:
                pass
        lab.stop()
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    print(json.dumps({k: result.get(k) for k in ("run_id", "completion", "airtime_s_per_delivered_kb",
                                                 "occupancy_s_per_delivered_kb")}))


if __name__ == "__main__":
    main()
