# SPDX-License-Identifier: AGPL-3.0-only
"""Station #764 AC 2 (S0 SIMULATOR ONLY): many Stations answer one call.

    answers.py PROFILE N SEED SLOT [WINDOW_SLOTS] [LIMIT_S]

Node q0 sends a query as one station message. Each of the N other nodes
answers once with its own station message after a random delay of
0..WINDOW_SLOTS-1 slots (SLOT_S each, plus jitter). After the window the
caller sends the query again with a bitmap of the answers it has heard;
a node whose bit is not set answers again, the same way. This repeats
until every answer is heard or LIMIT_S passes. All nodes hear each other
(full mesh). Mercury's own channel-clear wait stays on.

Prints one JSON line: answers heard per round, time to 95 % and to all,
airtime. SIMULATOR: never on-air evidence.
"""
import json
import os
import random
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gridlab  # noqa: E402

SLOT_S = 4.8  # one DATAC16 station message (~3.1-3.7 s on air) plus turnaround


def main():
    prof, n, seed, slot = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
    window = int(sys.argv[5]) if len(sys.argv) > 5 else max(2, n)
    limit = float(sys.argv[6]) if len(sys.argv) > 6 else 600.0
    names = ["q0"] + ["n%d" % i for i in range(1, n + 1)]
    tag = "ans-%s-n%d-w%d-s%d" % (prof, n, window, seed)
    rd = os.path.join(os.environ.get("GRID_OUT", "/tmp/grid"), tag)
    lab = gridlab.start(rd, names, gridlab.mesh(names), prof, seed * 1000 + n, slot)
    rng = random.Random(seed)
    t0 = [time.time()]
    ev = []
    lk = threading.Lock()
    heard = {}  # node index -> first time the caller heard it
    rounds = []
    timers = []

    def rec(*x):
        with lk:
            ev.append(x)

    def on_rx(node, m, t):
        rec(round(t, 2), node.name, "RX", m.hex())
        if node.name == "q0":
            if m[:1] == b"A" and len(m) >= 2:
                i = m[1]
                with lk:
                    heard.setdefault(i, round(t, 2))
            return
        if m[:1] != b"Q" or len(m) < 2:
            return
        me = int(node.name[1:])
        bitmap = m[2:]
        byte, bit = divmod(me - 1, 8)
        if byte < len(bitmap) and bitmap[byte] & (1 << bit):
            return  # the caller has my answer
        d = rng.randrange(window) * SLOT_S + rng.uniform(0, 0.4)
        tm = threading.Timer(gridlab.delay(d), lambda: (rec(round(node.now(), 2), node.name, "TX", "A"),
                                         node.send(b"A" + bytes([me]))))
        tm.start()
        timers.append(tm)

    nodes = {x: gridlab.Node(lab, x, on_rx, t0) for x in names}
    gridlab.sleep(3)
    t0[0] = time.time()
    air0 = lab.stats()["airtime_s"]
    r = 0
    while True:
        with lk:
            got = set(heard)
        bm = bytearray(11)
        for i in got:
            bm[(i - 1) // 8] |= 1 << ((i - 1) % 8)
        vt = (time.time() - t0[0]) * gridlab.SPEED
        rounds.append({"round": r, "t": round(vt, 1), "heard_before": len(got)})
        if len(got) >= n or vt >= limit:
            break
        rec(round(vt, 2), "q0", "TX", "Q%d" % r)
        nodes["q0"].send(b"Q" + bytes([r]) + bytes(bm))
        # the query itself, then the answer window, then the tail of the last answer
        end = vt + 5 + window * SLOT_S + 8
        while (time.time() - t0[0]) * gridlab.SPEED < min(end, limit):
            time.sleep(0.2)
        r += 1
    st = lab.stats()
    times = sorted(heard.values())
    k95 = -(-95 * n // 100)
    res = {
        "schema": "oceanmail-s0-grid-answers-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "tag": tag, "profile": prof, "n": n, "seed": seed, "window_slots": window, "slot_s": SLOT_S,
        "limit_s": limit, "heard": len(heard), "share_heard": round(len(heard) / n, 3),
        "t95_s": times[k95 - 1] if len(times) >= k95 else None,
        "t_all_s": times[-1] if len(times) == n else None,
        "rounds": rounds, "queries": r if len(heard) < n else len(rounds) - 1,
        "answers_sent": sum(1 for e in ev if e[2] == "TX" and e[3] == "A"),
        "airtime_s": round(sum(st["airtime_s"].values()) - sum(air0.values()), 1),
        "virtual_s": st["virtual_s"], "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"],
        "run_dir": rd,
    }
    with open(rd + ".json", "w") as f:
        json.dump(dict(res, events=ev), f)
    print(json.dumps(res), flush=True)
    for tm in timers:
        tm.cancel()
    lab.stop()
    os._exit(0)


if __name__ == "__main__":
    main()
