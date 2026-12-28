# SPDX-License-Identifier: AGPL-3.0-only
"""Shared plumbing for the grid tests over Mercury (station #764).

S0 SIMULATOR ONLY: never on-air evidence. Each node is one Mercury instance
behind s0lib's channel simulator. Grid messages go out as Mercury *station
messages*: KISS 0x03 (CMD_MODEM_FRAME) on the broadcast port, frame header
0xE0 (packet type 7, PACKET_TYPE_STATION), sent on BEACONMODE's mode. On the
default, DATAC16, a frame carries 14 bytes (13 after the header) in about
3.1 s, and every running Mercury decodes it whatever its listen mode
(Mercury docs/TNC.md, BEACONMODE). Mercury sends a station message only once
no decoder is on a frame, or after about 10 s of a busy channel anyway: that
is Mercury's own carrier sense, and these tests keep it.
"""
import os
import socket
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import s0lib  # noqa: E402

STATION_HDR = b"\xe0"
MAX_MSG = 13  # DATAC16 frame (14 bytes) minus the header byte


def kiss(payload):
    return b"\xc0\x03" + payload.replace(b"\xdb", b"\xdb\xdd").replace(b"\xc0", b"\xdb\xdc") + b"\xc0"


def unkiss(buf):
    """(frames, rest): KISS frames in `buf`, each (cmd, payload)."""
    out = []
    while buf.count(b"\xc0") >= 2:
        i = buf.index(b"\xc0")
        j = buf.index(b"\xc0", i + 1)
        f = buf[i + 1:j]
        buf = buf[j:] if j == i + 1 else buf[j + 1:]
        f = f.replace(b"\xdb\xdc", b"\xc0").replace(b"\xdb\xdd", b"\xdb")
        if f:
            out.append((f[0], f[1:]))
    return out, buf


class Node:
    """One Station's Mercury: control and broadcast connections. `on_rx`
    is called with (node, message bytes, t) for each station message it
    decodes; `t` is seconds since `t0`."""

    def __init__(self, lab, name, on_rx, t0, beaconmode=8, log=None):
        self.name, self.on_rx, self.t0, self.log = name, on_rx, t0, log
        p = lab.ports[name]["mercury"]
        self.c = socket.create_connection(("127.0.0.1", p))
        self.b = socket.create_connection(("127.0.0.1", p + 5))
        self.ctl_lines = []
        self.lock = threading.Lock()
        for x in ("MYCALL ST%s" % name.upper().replace("_", "-"), "LISTEN ON", "BEACONMODE %d" % beaconmode):
            self.c.sendall((x + "\r").encode())
            time.sleep(0.05)
        threading.Thread(target=self._ctl, daemon=True).start()
        threading.Thread(target=self._rx, daemon=True).start()

    def now(self):
        """Virtual seconds since t0."""
        return (time.time() - self.t0[0]) * SPEED

    def _ctl(self):
        b = b""
        while True:
            try:
                d = self.c.recv(4096)
            except OSError:
                return
            if not d:
                return
            b += d.replace(b"\n", b"\r")
            while b"\r" in b:
                ln, b = b.split(b"\r", 1)
                ln = ln.decode(errors="replace")
                if ln and not ln.startswith(("IAMALIVE", "BUFFER", "SN ", "BITRATE")):
                    self.ctl_lines.append((round(self.now(), 2), ln))

    def _rx(self):
        b = b""
        while True:
            try:
                d = self.b.recv(4096)
            except OSError:
                return
            if not d:
                return
            frames, b = unkiss(b + d)
            for cmd, f in frames:
                if len(f) > 1 and f[:1] == STATION_HDR:
                    # the frame is zero-padded to the mode's size: messages
                    # carry their own length or need none
                    self.on_rx(self, f[1:], self.now())

    def send(self, msg):
        assert len(msg) <= MAX_MSG, msg
        with self.lock:
            self.b.sendall(kiss(STATION_HDR + msg))

    def close(self):
        for s in (self.c, self.b):
            try:
                s.close()
            except OSError:
                pass


def mesh(names):
    return [(a, b) for i, a in enumerate(names) for b in names[i + 1:]]


# Virtual time per wall second. More Mercury instances than the host can
# clock in real time make a run late (gate SIM-5); a slower pace keeps it on
# time. Mercury and its channels run on the simulator's virtual clock, so
# only this harness's own timers need scaling: use sleep()/delay() and
# Node.now(), never raw wall time. GRID_SPEED sets it.
SPEED = float(os.environ.get("GRID_SPEED", "1.0"))


def delay(virtual_s):
    """Wall seconds for a virtual delay."""
    return virtual_s / SPEED


def sleep(virtual_s):
    time.sleep(delay(virtual_s))


def start(run_dir, names, links, profile, seed, slot):
    lab = s0lib.Lab(run_dir, names, links, profile, seed, slot=slot)
    if SPEED != 1.0:
        real = subprocess.Popen

        def popen(args, *a, **k):
            if any(str(x).endswith("s0sim.py") for x in args):
                args = list(args) + ["--speed", str(SPEED)]
            return real(args, *a, **k)

        subprocess.Popen = popen
        try:
            lab.start()
        finally:
            subprocess.Popen = real
    else:
        lab.start()
    return lab
