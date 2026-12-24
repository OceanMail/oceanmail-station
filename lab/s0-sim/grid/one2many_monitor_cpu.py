#!/usr/bin/env python3
"""S0 SIMULATOR ONLY: what MONITOR ON costs in CPU (station #765, item 5).

    one2many_monitor_cpu.py PROFILE SEED SLOT [--phase-s 60] [--out FILE]

Four Mercury stations at the pin on one simulated channel:

    A  sends (idle in the first phase)
    B  LISTEN ON,  MONITOR OFF
    C  LISTEN OFF, MONITOR OFF
    D  LISTEN ON,  MONITOR ON

Two phases of --phase-s seconds each: the channel idle, then A sending one
KISS broadcast message every 5 s. For each phase, each Mercury process's CPU
time (user + system, all threads, from /proc) over the wall time, as a share
of one core of THIS machine. The machine is not a CM5: the report scales it.
One JSON line goes to --out.
"""
import argparse
import json
import os
import platform
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import s0lib  # noqa: E402
from one2many_sweep import MSG_MAX, Station, tagged  # noqa: E402

NODES = ["A", "B", "C", "D"]
TICK = os.sysconf("SC_CLK_TCK")


def cpu_s(pid):
    with open("/proc/%d/stat" % pid) as f:
        fields = f.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) / TICK   # utime, stime


def cpu_model():
    try:
        for ln in open("/proc/cpuinfo"):
            if ln.startswith("model name"):
                return ln.split(":", 1)[1].strip()
    except OSError:
        pass
    return platform.processor()


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("profile")
    ap.add_argument("seed", type=int)
    ap.add_argument("slot", type=int)
    ap.add_argument("--phase-s", type=float, default=60.0)
    ap.add_argument("--out")
    a = ap.parse_args()
    base = os.environ.get("GRID_OUT", "/tmp/grid")  # short: the sim's sockets are AF_UNIX
    rd = os.path.join(base, "run-moncpu-%s-%d" % (a.profile, a.seed))
    links = [(x, y) for i, x in enumerate(NODES) for y in NODES[i + 1:]]
    lab = s0lib.Lab(rd, NODES, links, a.profile, a.seed, slot=a.slot)
    lab.start()
    try:
        rec = run(a, lab)
    finally:
        lab.stop()
    rec.update(profile=a.profile, seed=a.seed, cpu=cpu_model(), cores=os.cpu_count())
    out = a.out or os.path.join(base, "moncpu.jsonl")
    with open(out, "a") as f:
        f.write(json.dumps(rec) + "\n")
    print(json.dumps(rec, indent=1))


def run(a, lab):
    t0 = time.time()
    pids = {n: lab.procs[1 + i].pid for i, n in enumerate(NODES)}   # procs[0] is the sim
    st = {n: Station(n, lab.ports[n], t0) for n in NODES}
    st["A"].cmd("MYCALL STA")
    for n in "BCD":
        st[n].cmd("MYCALL ST%s" % n)
    for n in "ABD":
        st[n].cmd("LISTEN ON")
    st["C"].cmd("LISTEN OFF")
    st["D"].cmd("MONITOR ON")
    for n in "ABC":
        st[n].cmd("MONITOR OFF")
    time.sleep(5)

    def measure(sending):
        c0 = {n: cpu_s(p) for n, p in pids.items()}
        w0 = time.time()
        i = 0
        while time.time() - w0 < a.phase_s:
            if sending:
                st["A"].kiss(0x02, tagged(b"MC", i, MSG_MAX))
                i += 1
            time.sleep(5)
        w = time.time() - w0
        return {n: round(100 * (cpu_s(p) - c0[n]) / w, 1) for n, p in pids.items()}, i

    idle, _ = measure(False)
    busy, sent = measure(True)
    sim = lab.stats()
    heard = {n: sum(1 for _t, _k, p in st[n].bcast if p.startswith(b"MC")) for n in "BCD"}
    return {"pct_of_one_core": {"idle": idle, "broadcast_every_5s": busy},
            "sent": sent, "heard": heard,
            "monitor_lines_D": len(st["D"].seen(lambda ln: ln.startswith("MONITOR"))),
            "sim": {k: sim.get(k) for k in ("late_blocks", "max_late_ms")}}


if __name__ == "__main__":
    main()
