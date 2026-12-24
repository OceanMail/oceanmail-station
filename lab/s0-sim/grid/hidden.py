# SPDX-License-Identifier: AGPL-3.0-only
"""Station #764 AC 4 (S0 SIMULATOR ONLY): loss when Stations that cannot
hear each other transmit together.

    hidden.py PROFILE SENDERS SEED SLOT TRIALS RETRIES [SPREAD_S]

Topology: SENDERS Stations h1..hK each reach the receiver r0, and none of
them hears another (so Mercury's channel-clear wait cannot help). In each
trial every sender sends one grid message to r0 at a random moment within
SPREAD_S (default 2 s, so they overlap), and r0 answers each message it
decodes with a receipt naming the sender. RETRIES=0: one try. RETRIES=R:
a sender with no receipt after its timeout tries again, after a random
backoff of 0..3 slots, at most R more times. A trial ends when every
sender has its receipt or has given up.

Prints delivered/sent with and without retries, and airtime. SIMULATOR:
never on-air evidence.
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
TIMEOUT_S = 12.0  # message ~3.1 s + r0's clear-channel wait + receipt ~3.1 s + margin


def main():
    prof, k, seed, slot, trials, retries = (sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4]),
                                            int(sys.argv[5]), int(sys.argv[6]))
    spread = float(sys.argv[7]) if len(sys.argv) > 7 else 2.0
    if not 1 <= trials <= 255:
        sys.exit("TRIALS must be 1 to 255: the trial number goes on air as one byte")
    names = ["r0"] + ["h%d" % i for i in range(1, k + 1)]
    links = [("r0", "h%d" % i) for i in range(1, k + 1)]
    tag = "hid-%s-k%d-r%d-s%d" % (prof, k, retries, seed)
    rd = os.path.join(os.environ.get("GRID_OUT", "/tmp/grid"), tag)
    lab = gridlab.start(rd, names, links, prof, seed * 1000 + k + 900, slot)
    rng = random.Random(seed)
    t0 = [time.time()]
    lk = threading.Lock()
    ev = []
    got = {}      # (trial, sender) -> receipt time at the sender
    at_r0 = set()  # (trial, sender) decoded at r0
    cur = [0]

    def vt():
        return (time.time() - t0[0]) * gridlab.SPEED

    def rec(*x):
        with lk:
            ev.append(x)

    def on_rx(node, m, t):
        rec(round(t, 2), node.name, "RX", m[:3].hex())
        if node.name == "r0" and m[:1] == b"M" and len(m) >= 3:
            with lk:
                at_r0.add((m[2], m[1]))
            node.send(b"K" + bytes([m[1], m[2]]))
            rec(round(t, 2), "r0", "TX", "K")
        elif node.name != "r0" and m[:1] == b"K" and len(m) >= 3 and m[1] == int(node.name[1:]):
            with lk:
                got.setdefault((m[2], m[1]), round(t, 2))

    nodes = {x: gridlab.Node(lab, x, on_rx, t0) for x in names}
    gridlab.sleep(3)
    t0[0] = time.time()
    air0 = lab.stats()["airtime_s"]
    tries = {}
    for tr in range(1, trials + 1):
        cur[0] = tr
        start = vt()
        nxt = {i: start + rng.uniform(0, spread) for i in range(1, k + 1)}
        left = {i: retries + 1 for i in range(1, k + 1)}
        while True:
            now = vt()
            with lk:
                done = {i for i in range(1, k + 1) if (tr, i) in got}
            pending = [i for i in range(1, k + 1) if i not in done and (left[i] > 0 or nxt[i] is None)]
            if not pending and all(nxt[i] is None or i in done for i in range(1, k + 1)):
                break
            for i in range(1, k + 1):
                if i in done:
                    continue
                if nxt[i] is not None and now >= nxt[i] and left[i] > 0:
                    left[i] -= 1
                    tries[(tr, i)] = tries.get((tr, i), 0) + 1
                    rec(round(now, 2), "h%d" % i, "TX", "M%d" % tr)
                    nodes["h%d" % i].send(b"M" + bytes([i, tr % 256]))
                    nxt[i] = now + TIMEOUT_S + (rng.randrange(4) * SLOT_S if left[i] > 0 else 0)
                elif nxt[i] is not None and now >= nxt[i] and left[i] == 0:
                    nxt[i] = None  # gave up
            if all(i in done or nxt[i] is None for i in range(1, k + 1)):
                break
            time.sleep(0.1)
        gridlab.sleep(4)  # let a late receipt land before the next trial
    st = lab.stats()
    sent = trials * k
    first_try = sum(1 for (tr, i), x in got.items() if tries.get((tr, i)) == 1)
    res = {
        "schema": "oceanmail-s0-grid-hidden-1", "evidence_level": "SIMULATOR", "not_on_air": True,
        "tag": tag, "profile": prof, "senders": k, "seed": seed, "trials": trials, "retries": retries,
        "spread_s": spread, "messages": sent, "decoded_at_receiver": len(at_r0),
        "delivered_with_receipt": len(got), "delivered_share": round(len(got) / sent, 3),
        "delivered_first_try": first_try, "first_try_share": round(first_try / sent, 3),
        "transmissions": sum(tries.values()),
        "airtime_s": round(sum(st["airtime_s"].values()) - sum(air0.values()), 1),
        "virtual_s": round(vt(), 1), "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"],
        "run_dir": rd,
    }
    with open(rd + ".json", "w") as f:
        json.dump(dict(res, events=ev), f)
    print(json.dumps(res), flush=True)
    lab.stop()
    os._exit(0)


if __name__ == "__main__":
    main()
