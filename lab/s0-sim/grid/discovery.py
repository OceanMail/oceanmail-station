# SPDX-License-Identifier: AGPL-3.0-only
"""Station #764 AC 1 and AC 3 (S0 SIMULATOR ONLY): discovery from nothing,
and the airtime presence messages cost.

    discovery.py PROFILE N SEED SLOT MODE [PERIOD_S] [RUN_S]

N Stations, all in range of each other (full mesh), each send a presence
message (one station message: "P" + id) every PERIOD_S, at a random phase
and with +-10 % jitter. Once the beacons have run for one period, a new
Station "j0" joins knowing no one. MODE:
- passive: it only listens to presence messages;
- active: it also sends a query at once, and the others answer as in
  answers.py (random slot in a window of N slots, re-query with a bitmap
  of the answers heard).

The run measures the time until j0 knows 95 % and all of the N, and the
share of channel time the grid messages took: the sum of the sim's
airtime over the run, divided by the run's virtual length (presence and
answers, the only traffic). SIMULATOR: never on-air evidence.
"""
import json
import os
import random
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gridlab  # noqa: E402

SLOT_S = 4.8


def main():
    prof, n, seed, slot, mode = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]), sys.argv[5]
    period = float(sys.argv[6]) if len(sys.argv) > 6 else 300.0
    run_s = float(sys.argv[7]) if len(sys.argv) > 7 else period + 600.0
    assert mode in ("passive", "active")
    names = ["n%d" % i for i in range(1, n + 1)] + ["j0"]
    tag = "disc-%s-%s-n%d-p%d-s%d" % (mode, prof, n, period, seed)
    rd = os.path.join(os.environ.get("GRID_OUT", "/tmp/grid"), tag)
    lab = gridlab.start(rd, names, gridlab.mesh(names), prof, seed * 1000 + n + 500, slot)
    rng = random.Random(seed)
    t0 = [time.time()]
    lk = threading.Lock()
    ev, known, timers = [], {}, []
    joined = [None]
    stop = threading.Event()

    def vt():
        return (time.time() - t0[0]) * gridlab.SPEED

    def rec(*x):
        with lk:
            ev.append(x)

    def later(d, fn):
        tm = threading.Timer(gridlab.delay(d), fn)
        tm.daemon = True
        tm.start()
        timers.append(tm)

    def send(node, msg, what):
        if stop.is_set():
            return
        rec(round(vt(), 2), node.name, "TX", what)
        node.send(msg)

    def on_rx(node, m, t):
        rec(round(t, 2), node.name, "RX", m[:3].hex())
        if node.name == "j0":
            if joined[0] is not None and m[:1] in (b"P", b"A") and len(m) >= 2 and 1 <= m[1] <= n:
                with lk:
                    known.setdefault(m[1], round(t - joined[0], 2))
            return
        if m[:1] == b"Q" and len(m) >= 2 and mode == "active":
            me = int(node.name[1:])
            byte, bit = divmod(me - 1, 8)
            if byte < len(m) - 2 and m[2 + byte] & (1 << bit):
                return
            later(rng.randrange(max(2, n)) * SLOT_S + rng.uniform(0, 0.4),
                  lambda: send(node, b"A" + bytes([me]), "A"))

    nodes = {x: gridlab.Node(lab, x, on_rx, t0) for x in names}
    gridlab.sleep(3)
    t0[0] = time.time()
    air0 = lab.stats()["airtime_s"]

    def beacon(node, i):
        if stop.is_set():
            return
        send(node, b"P" + bytes([i]), "P")
        later(period * rng.uniform(0.9, 1.1), lambda: beacon(node, i))

    for i in range(1, n + 1):
        later(rng.uniform(0, period), lambda i=i: beacon(nodes["n%d" % i], i))
    while vt() < period:
        time.sleep(0.2)
    joined[0] = vt()
    rec(round(joined[0], 2), "j0", "JOIN", mode)
    r = 0
    next_q = joined[0]
    while vt() < run_s:
        with lk:
            got = set(known)
        if len(got) >= n:
            break
        if mode == "active" and vt() >= next_q:
            bm = bytearray(11)
            for i in got:
                bm[(i - 1) // 8] |= 1 << ((i - 1) % 8)
            send(nodes["j0"], b"Q" + bytes([r]) + bytes(bm), "Q%d" % r)
            r += 1
            next_q = vt() + 5 + max(2, n) * SLOT_S + 8
        time.sleep(0.2)
    end = vt()
    stop.set()
    st = lab.stats()
    air = sum(st["airtime_s"].values()) - sum(air0.values())
    times = sorted(known.values())
    k95 = -(-95 * n // 100)
    res = {
        "schema": "oceanmail-s0-grid-discovery-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "tag": tag, "profile": prof, "mode": mode, "n": n, "seed": seed, "period_s": period,
        "known": len(known), "share_known": round(len(known) / n, 3),
        "t95_s": times[k95 - 1] if len(times) >= k95 else None, "t_all_s": times[-1] if len(times) == n else None,
        "queries": r, "presence_sent": sum(1 for e in ev if e[2] == "TX" and e[3] == "P"),
        "answers_sent": sum(1 for e in ev if e[2] == "TX" and e[3] == "A"),
        "virtual_run_s": round(end, 1), "grid_airtime_s": round(air, 1),
        "grid_airtime_share": round(air / end, 4) if end else None,
        "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"], "run_dir": rd,
    }
    with open(rd + ".json", "w") as f:
        json.dump(dict(res, events=ev), f)
    print(json.dumps(res), flush=True)
    lab.stop()
    os._exit(0)


if __name__ == "__main__":
    main()
