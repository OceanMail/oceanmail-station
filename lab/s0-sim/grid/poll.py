# SPDX-License-Identifier: AGPL-3.0-only
"""Station #764 AC 5 (S0 SIMULATOR ONLY): the cost of an addressed-only
grid, where a Station learns about another only by calling it.

    poll.py PROFILE SEED SLOT POLLS

Two Stations. p0 calls p1 POLLS times: CONNECT, a 13-byte presence
message each way on the session's data port, DISCONNECT. The run
records, per poll, the time from CONNECT to DISCONNECTED, whether it
connected, and the airtime both sides keyed. A call to a Station that is
not there costs Mercury's whole calling sequence, so it also times one
CONNECT to a call sign nobody has. SIMULATOR: never on-air evidence.
"""
import json
import os
import socket
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gridlab  # noqa: E402


class Tnc:
    def __init__(self, lab, name, t0):
        p = lab.ports[name]["mercury"]
        self.name, self.t0 = name, t0
        self.c = socket.create_connection(("127.0.0.1", p))
        self.d = socket.create_connection(("127.0.0.1", p + 1))
        self.lines, self.data = [], bytearray()
        threading.Thread(target=self._ctl, daemon=True).start()
        threading.Thread(target=self._data, daemon=True).start()
        for x in ("MYCALL %s" % name.upper(), "LISTEN ON"):
            self.cmd(x)

    def cmd(self, x):
        self.c.sendall((x + "\r").encode())
        time.sleep(0.05)

    def vt(self):
        return (time.time() - self.t0[0]) * gridlab.SPEED

    def _ctl(self):
        b = b""
        while True:
            try:
                d = self.c.recv(4096)
            except OSError:
                return
            if not d:
                return
            b += d
            while b"\r" in b:
                ln, b = b.split(b"\r", 1)
                ln = ln.decode(errors="replace")
                if ln and not ln.startswith(("IAMALIVE", "BUFFER", "SN ", "BITRATE")):
                    self.lines.append((self.vt(), ln))

    def _data(self):
        while True:
            try:
                d = self.d.recv(4096)
            except OSError:
                return
            if not d:
                return
            self.data += d

    def wait(self, pred, limit):
        end = self.vt() + limit
        while self.vt() < end:
            for t, ln in list(self.lines):
                if pred(ln):
                    return t
            time.sleep(0.1)
        return None


def main():
    prof, seed, slot, polls = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
    tag = "poll-%s-s%d" % (prof, seed)
    rd = os.path.join(os.environ.get("GRID_OUT", "/tmp/grid"), tag)
    lab = gridlab.start(rd, ["p0", "p1"], [("p0", "p1")], prof, seed * 1000 + 77, slot)
    t0 = [time.time()]
    a = Tnc(lab, "p0", t0)
    b = Tnc(lab, "p1", t0)
    gridlab.sleep(3)
    out = []
    for k in range(polls):
        a.lines.clear()
        b.lines.clear()
        air0 = sum(lab.stats()["airtime_s"].values())
        ts = a.vt()
        a.cmd("CONNECT P0 P1")
        tc = a.wait(lambda ln: ln.startswith(("CONNECTED", "DISCONNECTED")), 400)
        ok = tc is not None and any(ln.startswith("CONNECTED") for _, ln in a.lines)
        if ok:
            n0 = len(b.data)
            a.d.sendall(b"P" + bytes([1]) + b"presence-xx")
            bw = b.vt() + 120
            while len(b.data) < n0 + 13 and b.vt() < bw:
                time.sleep(0.1)
            b.d.sendall(b"P" + bytes([2]) + b"presence-yy")
            gridlab.sleep(15)
            a.cmd("DISCONNECT")
            a.wait(lambda ln: ln.startswith("DISCONNECTED"), 120)
        te = a.vt()
        gridlab.sleep(5)
        out.append({"poll": k, "connected": ok, "connect_s": round(tc - ts, 1) if ok else None,
                    "total_s": round(te - ts, 1),
                    "airtime_s": round(sum(lab.stats()["airtime_s"].values()) - air0, 1)})
    # a call to nobody
    a.lines.clear()
    air0 = sum(lab.stats()["airtime_s"].values())
    ts = a.vt()
    a.cmd("CONNECT P0 NOBODY")
    tn = a.wait(lambda ln: ln.startswith("DISCONNECTED"), 600)
    nobody = {"total_s": round(tn - ts, 1) if tn else None,
              "airtime_s": round(sum(lab.stats()["airtime_s"].values()) - air0, 1)}
    st = lab.stats()
    res = {"schema": "oceanmail-s0-grid-poll-1", "evidence_level": "SIMULATOR", "not_on_air": True, "tag": tag,
           "profile": prof, "seed": seed, "polls": out, "call_to_nobody": nobody,
           "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"], "run_dir": rd}
    with open(rd + ".json", "w") as f:
        json.dump(res, f)
    print(json.dumps(res), flush=True)
    lab.stop()
    os._exit(0)


if __name__ == "__main__":
    main()
