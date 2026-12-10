#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""OceanMail S0 no-radio channel simulator.

Clocks N Mercury instances that run with `-x sock` (Mercury's framed,
virtual-clock lockstep bench transport, audioio/sock_wire.h) and joins them
through per-direction HF channel models (Mercury's utils/watterson_test:
Watterson multipath + Doppler + AWGN, ITU-R F.1487 / CCIR 520 presets).

Everything here is a SIMULATOR. Nothing it produces is on-air evidence.

Topology: a list of undirected links "a-b". Each link gets two channel
processes (a->b, b->a), each with its own fading seed. A node hears, per
20 ms block, the channel output of every neighbour that is keyed (PTT on, plus
a short hangover so the filter tail is not cut). When no neighbour is keyed it
hears the noise of one fixed incoming link, so a node always hears exactly one
noise floor except during a real collision (two neighbours keyed at once),
where both links' noise adds, as it would on air.

Time: the sim owns virtual time (20 ms per block) and paces it to wall clock
(speed 1.0 by default), because the transport on top of Mercury (OCP) runs
on wall-clock timers. Lateness against wall clock is recorded; a run with large lateness is flagged, not hidden.

Path delay: --delay-s D adds a fixed one-way delay of D seconds (rounded to
whole 20 ms blocks) to every directed link, for example a split-site IP leg
(gate gap SIM-2). The delay sits in front of each channel model: a station's
TX audio and its keying enter the channel D later, while the channel's own
noise floor and fading keep running in real time. Every block is still
exchanged with every station in lockstep; only what each one hears is late.
D = 0 (the default) is the original, undelayed simulator.

Control: a line-oriented UNIX socket (--control) accepts
    blackout <a-b|all> <seconds>   feed silence into the link(s): the far end
                                   hears only noise (a deep fade / dropout)
    stats                          one JSON line of counters
    stop
Airtime: every block a station reports PTT on is counted as that station's
airtime. That is the airtime metric's ground truth.
"""
import argparse
import json
import os
import select
import socket
import struct
import subprocess
import sys
import threading
import time
from collections import deque

import numpy as np

BLOCK = 160          # samples per block, 20 ms at 8 kHz
BLOCK_MS = 20
HDR_SIM = 18
HDR_STA = 11
HANGOVER_BLOCKS = 10  # keep a link audible 200 ms after its source unkeys

PROFILES = {
    # name: (watterson preset flag or None, No dB/Hz)
    # No values are calibrated per run against measured SNR3k (see README);
    # these defaults are only starting points.
    "awgn-clean": (None, -100.0),
    "good": ("--ccir-good", -48.0),
    "moderate": ("--ccir-moderate", -44.0),
    "poor": ("--ccir-poor", -40.0),
    "disturbed": ("--itur-md", -40.0),
}


class Channel:
    def __init__(self, wbin, src, dst, preset, no_dbhz, seed, logdir, delay_blocks=0):
        args = [wbin, "-", "-", "--No", "%.2f" % no_dbhz]
        if preset:
            args.append(preset)
        env = dict(os.environ)
        env["MERCURY_WATTERSON_SEED"] = str(seed)
        self.name = "%s->%s" % (src, dst)
        self.src, self.dst = src, dst
        self.errpath = os.path.join(logdir, "chan-%s-%s.log" % (src, dst))
        self.err = open(self.errpath, "wb")
        self.p = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                  stderr=self.err, env=env, bufsize=0,
                                  cwd=os.path.dirname(wbin))
        self.blackout_until = 0
        self.last_out = np.zeros(BLOCK, dtype=np.int16)
        # fixed one-way path delay, in blocks, in front of the channel model
        self.delay_blocks = delay_blocks
        self.delay_q = deque()
        # last block whose channel input carried keyed audio (after the delay)
        self.last_keyed_block = -10**9

    def delayed(self, samples, keyed):
        """Push this block's TX and keying into the delay line; return the
        (samples, keyed) that leave it now. Silence and unkeyed until the
        line has filled."""
        if self.delay_blocks <= 0:
            return samples, keyed
        self.delay_q.append((samples, keyed))
        if len(self.delay_q) > self.delay_blocks:
            return self.delay_q.popleft()
        return np.zeros(BLOCK, dtype=np.int16), False

    def process(self, samples):
        self.p.stdin.write(samples.astype("<i2").tobytes())
        buf = b""
        need = BLOCK * 2
        while len(buf) < need:
            chunk = self.p.stdout.read(need - len(buf))
            if not chunk:
                raise RuntimeError("channel %s exited" % self.name)
            buf += chunk
        self.last_out = np.frombuffer(buf, dtype="<i2").copy()
        return self.last_out

    def close(self):
        try:
            self.p.stdin.close()
            self.p.wait(timeout=3)
        except Exception:
            self.p.kill()
        self.err.close()


class Station:
    def __init__(self, name, path):
        self.name = name
        self.path = path
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        self.ln = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.ln.bind(path)
        self.ln.listen(1)
        self.conn = None
        self.tx = np.zeros(BLOCK, dtype=np.int16)
        self.ptt = 0
        self.keyed_blocks = 0
        self.last_keyed_block = -10**9
        self.keyed_intervals = []  # [start_block, end_block)
        self._key_start = None

    def accept(self, timeout):
        self.ln.settimeout(timeout)
        self.conn, _ = self.ln.accept()
        self.conn.settimeout(None)

    def recv_exact(self, n):
        buf = bytearray()
        while len(buf) < n:
            chunk = self.conn.recv(n - len(buf))
            if not chunk:
                raise ConnectionError("station %s closed" % self.name)
            buf += chunk
        return bytes(buf)


class Sim:
    def __init__(self, a):
        self.a = a
        os.makedirs(a.run_dir, exist_ok=True)
        self.nodes = a.nodes.split(",")
        self.links = [tuple(l.split("-")) for l in a.links.split(",")] if a.links else []
        preset, no = PROFILES[a.profile]
        if a.no is not None:
            no = a.no
        self.stations = {n: Station(n, os.path.join(a.run_dir, "%s.sock" % n)) for n in self.nodes}
        self.chans = {}
        self.delay_blocks = int(round(a.delay_s * 1000 / BLOCK_MS))
        seed = a.seed
        for (x, y) in self.links:
            for (s, d) in ((x, y), (y, x)):
                seed += 1
                self.chans[(s, d)] = Channel(a.watterson, s, d, preset, no, seed, a.run_dir,
                                              self.delay_blocks)
        # neighbour lists and the fixed noise link per node
        self.incoming = {n: [k for k in self.chans if k[1] == n] for n in self.nodes}
        self.block = 0
        self.late_blocks = 0
        self.max_late_ms = 0.0
        self.stop = False
        self.lock = threading.Lock()
        self.profile = a.profile
        self.no = no
        self.preset = preset

    # ---- control ----
    def control_loop(self, path):
        try:
            os.unlink(path)
        except FileNotFoundError:
            pass
        ln = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        ln.bind(path)
        ln.listen(4)
        while not self.stop:
            r, _, _ = select.select([ln], [], [], 0.5)
            if not r:
                continue
            c, _ = ln.accept()
            f = c.makefile("rw")
            for line in f:
                reply = self.handle(line.strip())
                f.write(reply + "\n")
                f.flush()
            c.close()

    def handle(self, line):
        parts = line.split()
        if not parts:
            return "ERR empty"
        with self.lock:
            if parts[0] == "blackout" and len(parts) == 3:
                until = self.block + int(float(parts[2]) * 1000 / BLOCK_MS)
                hit = 0
                for (s, d), ch in self.chans.items():
                    if parts[1] == "all" or parts[1] in ("%s-%s" % (s, d), "%s-%s" % (d, s)):
                        ch.blackout_until = until
                        hit += 1
                return "OK blackout %d channels until block %d" % (hit, until)
            if parts[0] == "stats":
                return json.dumps(self.stats())
            if parts[0] == "stop":
                self.stop = True
                return "OK"
        return "ERR unknown"

    def stats(self):
        return {
            "simulator": "oceanmail-s0sim",
            "evidence_level": "SIMULATOR",
            "profile": self.profile, "preset": self.preset, "No_dBHz": self.no,
            "one_way_delay_s": self.delay_blocks * BLOCK_MS / 1000.0,
            "block": self.block, "virtual_s": self.block * BLOCK_MS / 1000.0,
            "late_blocks": self.late_blocks, "max_late_ms": round(self.max_late_ms, 1),
            "airtime_s": {n: s.keyed_blocks * BLOCK_MS / 1000.0 for n, s in self.stations.items()},
        }

    # ---- main loop ----
    def run(self):
        a = self.a
        threading.Thread(target=self.control_loop, args=(a.control,), daemon=True).start()
        with open(os.path.join(a.run_dir, "sim-ready"), "w") as f:
            f.write("listening\n")
        for n, st in self.stations.items():
            st.accept(a.accept_timeout)
        with open(os.path.join(a.run_dir, "sim-ready"), "w") as f:
            f.write("running\n")
        t0 = time.monotonic()
        zero = np.zeros(BLOCK, dtype=np.int16)
        keylog = open(os.path.join(a.run_dir, "keying.log"), "w", buffering=1)
        while not self.stop:
            with self.lock:
                k = self.block
                vnow = k * BLOCK_MS
                # 1) per node RX: sum of keyed neighbours' channel output
                rx = {}
                for n in self.nodes:
                    inc = self.incoming[n]
                    active = [c for c in inc
                              if k - self.chans[c].last_keyed_block <= HANGOVER_BLOCKS]
                    if not active and inc:
                        active = [inc[0]]
                    acc = np.zeros(BLOCK, dtype=np.int32)
                    for c in active:
                        acc += self.chans[c].last_out
                    rx[n] = np.clip(acc, -32768, 32767).astype(np.int16)
                # 2) send RX frames
                for n, st in self.stations.items():
                    payload = rx[n].astype("<i2").tobytes()
                    hdr = struct.pack("<IQQH", HDR_SIM + len(payload), k, vnow, BLOCK)
                    st.conn.sendall(hdr + payload)
                # 3) receive TX frames
                for n, st in self.stations.items():
                    (ln,) = struct.unpack("<I", st.recv_exact(4))
                    body = st.recv_exact(ln)
                    seq, ptt, cnt = struct.unpack("<QBH", body[:HDR_STA])
                    smp = np.frombuffer(body[HDR_STA:HDR_STA + 2 * cnt], dtype="<i2")
                    tx = np.zeros(BLOCK, dtype=np.int16)
                    tx[:min(cnt, BLOCK)] = smp[:BLOCK]
                    st.tx = tx
                    keyed = (ptt == 1)
                    if keyed:
                        st.keyed_blocks += 1
                        st.last_keyed_block = k
                        if st._key_start is None:
                            st._key_start = k
                            keylog.write("%d %s on\n" % (k, n))
                    elif st._key_start is not None:
                        st.keyed_intervals.append((st._key_start, k))
                        keylog.write("%d %s off\n" % (k, n))
                        st._key_start = None
                    st.ptt = ptt
                # 4) push TX through every outgoing channel, behind its path delay
                for (s, d), ch in self.chans.items():
                    st = self.stations[s]
                    src, keyed = ch.delayed(st.tx, st.ptt == 1)
                    if keyed:
                        ch.last_keyed_block = k
                    ch.process(src if k >= ch.blackout_until else zero)
                self.block += 1
            # 5) pace to wall clock
            if a.speed > 0:
                due = t0 + (k + 1) * BLOCK_MS / 1000.0 / a.speed
                now = time.monotonic()
                if now < due:
                    time.sleep(due - now)
                else:
                    late = (now - due) * 1000.0
                    if late > BLOCK_MS:
                        self.late_blocks += 1
                    self.max_late_ms = max(self.max_late_ms, late)
            if k % 500 == 0:
                with open(os.path.join(a.run_dir, "sim-stats.json"), "w") as f:
                    json.dump(self.stats(), f)
        keylog.close()
        with open(os.path.join(a.run_dir, "sim-stats.json"), "w") as f:
            json.dump(self.stats(), f)
        for ch in self.chans.values():
            ch.close()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--nodes", required=True, help="comma list, e.g. A,B")
    p.add_argument("--links", required=True, help="comma list of a-b pairs")
    p.add_argument("--profile", default="good", choices=sorted(PROFILES))
    p.add_argument("--no", type=float, default=None, help="override No dB/Hz")
    p.add_argument("--seed", type=int, default=1000)
    p.add_argument("--delay-s", type=float, default=0.0,
                   help="fixed one-way delay added to every link, seconds "
                        "(rounded to 20 ms blocks); default 0")
    p.add_argument("--speed", type=float, default=1.0, help="virtual/wall ratio; 0 = free-run")
    p.add_argument("--watterson", required=True)
    p.add_argument("--run-dir", required=True)
    p.add_argument("--control", required=True)
    p.add_argument("--accept-timeout", type=float, default=60)
    a = p.parse_args()
    if a.delay_s < 0:
        p.error("--delay-s must be >= 0")
    sim = Sim(a)
    try:
        sim.run()
    except (ConnectionError, RuntimeError) as e:
        print("s0sim: %s" % e, file=sys.stderr)
        with open(os.path.join(a.run_dir, "sim-stats.json"), "w") as f:
            st = sim.stats()
            st["error"] = str(e)
            json.dump(st, f)
        sys.exit(1)


if __name__ == "__main__":
    main()
