# SPDX-License-Identifier: AGPL-3.0-only
"""S0 SIMULATOR ONLY: one transmission heard by many Stations (station #765).

    one2many_sweep.py METHOD PROFILE SEED SLOT [--snr DB] [--out FILE]
                      [--busy] [--bytes N] [--peers BCD]

Four Mercury stations at the pin (six with --busy) share one simulated
channel (every pair a link). A sends; the others listen in different states:

    B  LISTEN ON                      (a Station waiting for calls)
    C  LISTEN OFF                     (a Station not taking calls)
    D  LISTEN ON and MONITOR ON       (a Station watching the channel)
    E  in a session with F, sending   (only with --busy)
    F  in a session with E, receiving (only with --busy)

METHOD is one of:

    cq        CQFRAME STA 2300 (call sign only, DATAC16)
    bcast     one KISS message (cmd 0x02, Mercury frames it) at the listen mode
    emerg     a 2 KiB Emergency message as 17 KISS messages of <= 123 bytes
    fec       2 KiB as OCP broadcast FEC (#372): K = 20 shards of T = 104
              (an OCP FEC frame of 18 + 104 = 122 bytes: ocp/src/fec.rs
              takes only an even T, so the 123-byte message cannot be used)
              plus 10 repair, each one KISS message; a listener rebuilds the
              item with any K distinct shards (counted here, not decoded)
    station8  station message (type 0x07) on DATAC16, BEACONMODE 8 (14 bytes)
    station11 station message on MFSK, BEACONMODE 11 (98 bytes)
    addr      a short addressed session (CONNECT, --bytes bytes, default 100,
              DISCONNECT) to each of --peers in turn (default B, C, D);
              "--bytes 2048 --peers B" is the Emergency message over a session

One JSON line per run goes to --out (default $GRID_OUT/sweep.jsonl): what A
sent, A's airtime by the simulator's own count, and per listener what it got.
Nothing here is on-air evidence.
"""
import argparse
import json
import os
import socket
import sys
import threading
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import s0lib  # noqa: E402

NODES = ["A", "B", "C", "D", "E", "F"]
LISTENERS = ["B", "C", "D", "E", "F"]
MSG_MAX = 123          # DATAC3 listen-mode frame 126 B, less Mercury's 3-byte framing
FEC_OVERHEAD = 18     # OCP FEC frame overhead (ocp/src/fec.rs FRAME_OVERHEAD)
FEC_K, FEC_R = 20, 10
FEC_T = (MSG_MAX - FEC_OVERHEAD) // 2 * 2   # 104: fec.rs rejects an odd shard size
EMERG = 2048


class Station:
    def __init__(self, name, ports, t0):
        self.name, self.t0 = name, t0
        self.lines, self.bcast, self.data = [], [], 0
        self.lock = threading.Lock()
        p = ports["mercury"]
        self.ctl = socket.create_connection(("127.0.0.1", p))
        self.dat = socket.create_connection(("127.0.0.1", p + 1))
        self.bc = socket.create_connection(("127.0.0.1", p + 5))
        for fn, s in ((self._ctl, self.ctl), (self._dat, self.dat), (self._bc, self.bc)):
            threading.Thread(target=fn, args=(s,), daemon=True).start()

    def now(self):
        return round(time.time() - self.t0, 2)

    def _ctl(self, s):
        b = b""
        while True:
            try:
                d = s.recv(4096)
            except OSError:
                return
            if not d:
                return
            b += d.replace(b"\n", b"\r")
            while b"\r" in b:
                ln, b = b.split(b"\r", 1)
                ln = ln.decode(errors="replace")
                if ln and not ln.startswith(("IAMALIVE", "BUFFER", "SN ", "BITRATE", "OK")):
                    with self.lock:
                        self.lines.append((self.now(), ln))

    def _dat(self, s):
        while True:
            try:
                d = s.recv(4096)
            except OSError:
                return
            if not d:
                return
            with self.lock:
                self.data += len(d)

    def _bc(self, s):
        b = b""
        while True:
            try:
                d = s.recv(4096)
            except OSError:
                return
            if not d:
                return
            b += d
            while b.count(b"\xc0") >= 2:
                i = b.index(b"\xc0")
                j = b.index(b"\xc0", i + 1)
                f, b = b[i + 1:j], b[j:]
                if not f:
                    continue
                f = f.replace(b"\xdb\xdc", b"\xc0").replace(b"\xdb\xdd", b"\xdb")
                with self.lock:
                    self.bcast.append((self.now(), f[0], f[1:]))

    def cmd(self, c):
        self.ctl.sendall((c + "\r").encode())
        time.sleep(0.1)

    def kiss(self, kcmd, payload):
        esc = payload.replace(b"\xdb", b"\xdb\xdd").replace(b"\xc0", b"\xdb\xdc")
        self.bc.sendall(b"\xc0" + bytes([kcmd]) + esc + b"\xc0")

    def seen(self, pred):
        with self.lock:
            return [ln for ln in self.lines if pred(ln[1])]


def tagged(tag, i, size):
    """A message whose first bytes say which one it is."""
    head = b"%s%03d:" % (tag, i)
    return (head + b"x" * size)[:size]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("method")
    ap.add_argument("profile")
    ap.add_argument("seed", type=int)
    ap.add_argument("slot", type=int)
    ap.add_argument("--snr", type=float)
    ap.add_argument("--out")
    ap.add_argument("--busy", action="store_true",
                    help="add E and F in a session, E sending, while A transmits")
    ap.add_argument("--bytes", type=int, default=100,
                    help="addr: bytes sent in each session (2048 for the Emergency case)")
    ap.add_argument("--peers", default="BCD", help="addr: the Stations called, in turn")
    a = ap.parse_args()
    base = os.environ.get("GRID_OUT", "/tmp/grid")  # keep it short: the sim's sockets are AF_UNIX
    os.makedirs(base, exist_ok=True)
    tag = "-%d%s" % (a.bytes, a.peers) if a.method == "addr" else ""
    rd = os.path.join(base, "run-%s%s-%s-%s-%d%s" % (a.method, tag, a.profile, a.snr, a.seed,
                                                    "-busy" if a.busy else ""))
    nodes = NODES if a.busy else NODES[:4]
    links = [(x, y) for i, x in enumerate(nodes) for y in nodes[i + 1:]]
    lab = s0lib.Lab(rd, nodes, links, a.profile, a.seed, slot=a.slot, snr_db=a.snr)
    lab.start()
    try:
        run(a, lab, rd)
    finally:
        lab.stop()


def run(a, lab, rd):
    nodes = lab.nodes
    listeners = [n for n in LISTENERS if n in nodes]
    t0 = time.time()
    st = {n: Station(n, lab.ports[n], t0) for n in nodes}
    for n in nodes:
        st[n].cmd("MYCALL ST%s" % n)
    for n in ("A", "B", "D", "F"):
        if n in st:
            st[n].cmd("LISTEN ON")
    st["C"].cmd("LISTEN OFF")
    if "E" in st:
        st["E"].cmd("LISTEN OFF")
    st["D"].cmd("MONITOR ON")
    time.sleep(2)

    # E and F: a session that keeps E sending while A transmits.
    e_up = None
    if a.busy:
        st["E"].cmd("CONNECT STE STF")
        for _ in range(90):
            if st["E"].seen(lambda ln: ln.startswith("CONNECTED")):
                break
            time.sleep(1)
        e_up = bool(st["E"].seen(lambda ln: ln.startswith("CONNECTED")))
    if e_up:
        st["E"].dat.sendall(b"E-TO-F-BULK " * 2000)   # ~24 kB keeps E busy
        time.sleep(3)
    t_start = time.time() - t0
    air0 = lab.stats()["airtime_s"]["A"]

    sent = {"method": a.method}
    m = a.method
    if m == "cq":
        st["A"].cmd("CQFRAME STA 2300")
        sent.update(usable_bytes=3, note="call sign only")
    elif m == "bcast":
        st["A"].kiss(0x02, tagged(b"BC", 0, MSG_MAX))
        sent.update(usable_bytes=MSG_MAX, messages=1)
    elif m == "emerg":
        n = -(-EMERG // MSG_MAX)
        for i in range(n):
            st["A"].kiss(0x02, tagged(b"EM", i, min(MSG_MAX, EMERG - i * MSG_MAX)))
        sent.update(usable_bytes=EMERG, messages=n)
    elif m == "fec":
        for i in range(FEC_K + FEC_R):
            st["A"].kiss(0x02, tagged(b"FE", i, FEC_OVERHEAD + FEC_T))
        sent.update(usable_bytes=FEC_K * FEC_T, messages=FEC_K + FEC_R, k=FEC_K, t=FEC_T)
    elif m in ("station8", "station11"):
        mode, size = (8, 14) if m == "station8" else (11, 98)
        st["A"].cmd("BEACONMODE %d" % mode)
        st["A"].kiss(0x03, b"\xe0" + tagged(b"ST", 0, size - 1))
        sent.update(usable_bytes=size - 1, beacon_mode=mode)
    elif m == "addr":
        res = []
        nb = a.bytes
        for peer in a.peers:
            c0 = time.time() - t0
            a0 = lab.stats()["airtime_s"]["A"]
            d0 = st[peer].data
            st["A"].cmd("CONNECT STA ST%s" % peer)
            up = False
            conn_s = deliv_s = None
            for _ in range(120):
                ls = st["A"].seen(lambda ln: ln.startswith(("CONNECTED", "DISCONNECTED")) and True)
                if any(t >= c0 and ln.startswith("CONNECTED") for t, ln in ls):
                    up = True
                    conn_s = round(time.time() - t0 - c0, 1)
                    break
                if any(t >= c0 and ln == "DISCONNECTED" for t, ln in ls):
                    break
                time.sleep(0.5)
            if up:
                st["A"].dat.sendall(tagged(b"AD", 0, nb))
                for _ in range(max(120, nb // 5)):
                    if st[peer].data - d0 >= nb:
                        deliv_s = round(time.time() - t0 - c0, 1)
                        break
                    time.sleep(0.5)
            got = st[peer].data - d0 >= nb
            st["A"].cmd("DISCONNECT")
            for _ in range(180):
                if any(t >= c0 and ln == "DISCONNECTED" for t, ln in st["A"].seen(lambda ln: True)):
                    break
                time.sleep(0.5)
            lab.wait_quiet(4, 60)
            # s: the whole call, to the end of the quiet wait after DISCONNECTED
            # (channel time); delivered_s: from CONNECT to the last byte at the peer
            res.append({"peer": peer, "connected": up, "delivered": got,
                        "connected_s": conn_s, "delivered_s": deliv_s,
                        "s": round(time.time() - t0 - c0, 1),
                        "airtime_A": round(lab.stats()["airtime_s"]["A"] - a0, 2)})
        sent.update(usable_bytes=nb, calls=res)
    else:
        sys.exit("unknown method " + m)

    if m != "addr":
        time.sleep(3)
        lab.wait_quiet(5, 300 if m in ("emerg", "fec") else 120)
    air = round(lab.stats()["airtime_s"]["A"] - air0, 2)

    heard = {}
    for n in listeners:
        s = st[n]
        ts = t_start
        if m == "cq":
            got = bool(s.seen(lambda ln: ln.startswith("CQFRAME")))
            heard[n] = {"got": got}
        elif m in ("bcast", "emerg", "fec"):
            tag = {"bcast": b"BC", "emerg": b"EM", "fec": b"FE"}[m]
            idx = sorted({int(p[2:5]) for t, k, p in s.bcast if t >= ts and p.startswith(tag)})
            want = sent["messages"]
            h = {"frames": len(idx), "of": want}
            if m == "fec":
                h["rebuilt"] = len(idx) >= FEC_K
            else:
                h["got"] = len(idx) == want
            heard[n] = h
        elif m.startswith("station"):
            # The station message comes up whole, its type byte (0xe0) first.
            got = any(t >= ts and b"ST000:" in p for t, k, p in s.bcast)
            heard[n] = {"got": got}
        if m != "addr" and n == "D":
            heard[n]["monitor_lines"] = len(s.seen(lambda ln: ln.startswith("MONITOR")))
    sim = {k: lab.stats()[k] for k in ("late_blocks", "max_late_ms", "virtual_s")}
    rec = {"method": m, "profile": a.profile, "snr_db": a.snr, "seed": a.seed,
           "sent": sent, "airtime_A_s": air, "e_f_session": e_up, "heard": heard, "sim": sim,
           "pending_A": len(st["A"].seen(lambda ln: ln == "PENDING")),
           "busy_A": len(st["A"].seen(lambda ln: ln.startswith("BUSY")))}
    out = a.out or os.path.join(os.path.dirname(rd), "sweep.jsonl")
    with open(out, "a") as f:
        f.write(json.dumps(rec) + "\n")
    print(json.dumps(rec))
    with open(rd + "-lines.json", "w") as f:
        json.dump({n: {"ctl": st[n].lines, "bcast": [(t, k, p[:12].hex()) for t, k, p in st[n].bcast]}
                   for n in nodes}, f)


if __name__ == "__main__":
    main()
