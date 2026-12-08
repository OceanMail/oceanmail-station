#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Run a matrix of S0 simulator runs in parallel lab slots.

Each run is one subprocess (arm_c1.py or arm_nncp.py) with its own ports,
sim, Mercury pair and transport state. Results land as one JSON per run in
--out-dir; runs whose JSON already exists are skipped, so a matrix can be
resumed.

  run_matrix.py --arms c1,nncp --workloads small,attach --profiles good,poor \
      --reps 3 --parallel 4 --out-dir results/
"""
import argparse
import itertools
import os
import queue
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPT = {"c1": "arm_c1.py", "nncp": "arm_nncp.py", "m0": "arm_m0.py", "c4": "arm_c4.py", "c4rs": "arm_c4.py"}
PREFIX = {"c1": "c1", "nncp": "e3", "m0": "m0", "c4": "c4", "c4rs": "c4"}
COMP = {"c1": "uuxcomp-like", "nncp": "nncp-native", "m0": "uuxcomp-like", "c4": "uuxcomp-like",
        "c4rs": "uuxcomp-like"}
# c4rs: arm C4 with the Station's Rust OCP (oceanmail-ocp, needs --ocp-bin)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--arms", default="c1")
    p.add_argument("--workloads", default="small,medium,attach,burst20")
    p.add_argument("--profiles", default="good,moderate,poor")
    p.add_argument("--reps", type=int, default=3)
    p.add_argument("--seed0", type=int, default=1)
    p.add_argument("--drop-at", default="", help="comma fractions, e.g. 0.25,0.5,0.9 (attach only)")
    p.add_argument("--parallel", type=int, default=4)
    p.add_argument("--slot0", type=int, default=0)
    p.add_argument("--run-timeout", type=int, default=7200)
    p.add_argument("--ocp-bin", help="arm c4rs: path to the oceanmail-ocp binary")
    p.add_argument("--out-dir", required=True)
    a = p.parse_args()
    if "c4rs" in a.arms.split(",") and not a.ocp_bin:
        p.error("arm c4rs needs --ocp-bin")
    os.makedirs(a.out_dir, exist_ok=True)
    jobs = []
    drops = [float(x) for x in a.drop_at.split(",") if x] or [None]
    for arm, prof, wl, rep, drop in itertools.product(a.arms.split(","), a.profiles.split(","),
                                                       a.workloads.split(","), range(a.reps), drops):
        seed = a.seed0 + rep
        rid = "%s-%s-%s-%s-h1-s%d%s%s" % (PREFIX[arm], prof, wl, COMP[arm], seed,
                                          "-drop%02d" % int(drop * 100) if drop else "",
                                          "-rs" if arm == "c4rs" else "")
        out = os.path.join(a.out_dir, rid + ".json")
        if os.path.exists(out):
            continue
        cmd = [sys.executable, os.path.join(HERE, SCRIPT[arm]), "--profile", prof, "--workload", wl,
               "--seed", str(seed), "--out", out]
        if drop:
            cmd += ["--drop-at", str(drop)]
        if arm == "c4rs":
            cmd += ["--impl", "rust", "--ocp-bin", a.ocp_bin]
        jobs.append((rid, cmd))
    print("%d runs queued" % len(jobs), flush=True)
    q = queue.Queue()
    for j in jobs:
        q.put(j)

    def worker(slot):
        while True:
            try:
                rid, cmd = q.get_nowait()
            except queue.Empty:
                return
            t0 = time.time()
            log = open(os.path.join(a.out_dir, rid + ".log"), "w")
            try:
                r = subprocess.run(cmd + ["--slot", str(slot)], stdout=log, stderr=subprocess.STDOUT,
                                   timeout=a.run_timeout)
                rc = r.returncode
            except subprocess.TimeoutExpired:
                rc = "timeout"
            print("%s slot=%d rc=%s %.0fs" % (rid, slot, rc, time.time() - t0), flush=True)
    ts = [threading.Thread(target=worker, args=(a.slot0 + i,)) for i in range(a.parallel)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()


if __name__ == "__main__":
    main()
