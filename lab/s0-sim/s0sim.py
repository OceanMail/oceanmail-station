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

Added one-way delay (gate SIM-2): --one-way-delay-s D (or the environment
variable S0_ONE_WAY_DELAY_S, so the arm scripts can pass it through
`sudo -E` without a flag of their own) delays every station's signal by D
before it enters its outgoing channels, in whole 20 ms blocks. It models a
fixed extra path latency, such as a split-site IP leg between a radio and its
station. Each direction gets D, so a round trip gets 2*D. The channel's noise
and fading run in real time; only the signal (and which neighbours a node
counts as keyed, for the hangover rule above) arrives D later. Airtime is
still counted when the station keys. A blackout silences what enters the
channel during the window, which is the delayed signal. Default 0: no delay,
and the simulator behaves exactly as before. At most MAX_ONE_WAY_DELAY_S
(60 s, 3000 blocks; station #794): the gate runs use 2 and 10 s, and a much
larger value would only hold a huge buffer of delayed blocks. A larger
value, from the flag or the environment, is a usage error.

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
import math
import os
import select
import socket
import struct
import subprocess
import sys
import threading
import time

import numpy as np

BLOCK = 160          # samples per block, 20 ms at 8 kHz
BLOCK_MS = 20
HDR_SIM = 18
HDR_STA = 11
HANGOVER_BLOCKS = 10  # keep a link audible 200 ms after its source unkeys
DELAY_ENV = "S0_ONE_WAY_DELAY_S"
MAX_ONE_WAY_DELAY_S = 60.0  # station #794: see the header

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


def delay_blocks(delay_s):
    """Whole 20 ms blocks for an added one-way delay in seconds (rounded)."""
    if not 0 <= delay_s <= MAX_ONE_WAY_DELAY_S:
        raise ValueError("one-way delay must be 0..%g s, got %r" % (MAX_ONE_WAY_DELAY_S, delay_s))
    return int(round(delay_s * 1000.0 / BLOCK_MS))


class DelayLine:
    """Fixed delay of n steps: push(x) returns what was pushed n steps ago
    (fill before that). n = 0 returns x itself."""

    def __init__(self, n, fill):
        self.n = n
        self.buf = [fill] * n
        self.pos = 0

    def push(self, x):
        if self.n == 0:
            return x
        out = self.buf[self.pos]
        self.buf[self.pos] = x
        self.pos = (self.pos + 1) % self.n
        return out


class Channel:
    def __init__(self, wbin, src, dst, preset, no_dbhz, seed, logdir):
        self.wbin = wbin
        self.name = "%s->%s" % (src, dst)
        self.src, self.dst = src, dst
        self.errpath = os.path.join(logdir, "chan-%s-%s.log" % (src, dst))
        self.err = open(self.errpath, "wb")
        self.p = self._spawn(preset, no_dbhz, seed)
        self.blackout_until = 0
        self.last_out = np.zeros(BLOCK, dtype=np.int16)

    def _spawn(self, preset, no_dbhz, seed):
        args = [self.wbin, "-", "-", "--No", "%.2f" % no_dbhz]
        if preset:
            args.append(preset)
        env = dict(os.environ)
        env["MERCURY_WATTERSON_SEED"] = str(seed)
        return subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=self.err, env=env, bufsize=0,
                                cwd=os.path.dirname(self.wbin))

    def retune(self, preset, no_dbhz, seed):
        """Station #216 (gate SIM-4): carry on with another fading preset and
        noise density. watterson_test takes both on its command line, so this
        starts a new one and stops the old one between two blocks: the fading
        state starts again at the change (seeded, so the same each run). A
        blackout in progress carries on."""
        new = self._spawn(preset, no_dbhz, seed)
        old, self.p = self.p, new
        try:
            old.stdin.close()
            old.wait(timeout=3)
        except Exception:
            old.kill()
        old.stdout.close()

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
        self.p.stdout.close()
        self.err.close()


class Station:
    def __init__(self, name, path, delay=0):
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
        # the far end hears this station's signal and keying `delay` blocks late
        self.tx_line = DelayLine(delay, np.zeros(BLOCK, dtype=np.int16))
        self.ptt_line = DelayLine(delay, False)
        self.heard_keyed_block = -10**9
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
        self.delay = delay_blocks(a.one_way_delay_s)
        self.stations = {n: Station(n, os.path.join(a.run_dir, "%s.sock" % n), self.delay)
                         for n in self.nodes}
        self.chans = {}
        seed = a.seed
        for (x, y) in self.links:
            for (s, d) in ((x, y), (y, x)):
                seed += 1
                self.chans[(s, d)] = Channel(a.watterson, s, d, preset, no, seed, a.run_dir)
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
        self.profile_changes = []  # station #216: [{block, profile, No_dBHz}, ...]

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
            if parts[0] == "profile" and len(parts) in (2, 3):
                return self.change_profile(parts[1], parts[2] if len(parts) == 3 else None)
            if parts[0] == "stats":
                return json.dumps(self.stats())
            if parts[0] == "stop":
                self.stop = True
                return "OK"
        return "ERR unknown"

    def change_profile(self, name, no=None):
        """`profile NAME [No]` (station #216, gate SIM-4): every channel takes
        NAME's preset, and NAME's No (or the one given) from the next block.
        Called with the lock held, so no block is half one and half the other."""
        if name not in PROFILES:
            return "ERR unknown profile %s" % name
        preset, dflt = PROFILES[name]
        try:
            no = dflt if no is None else float(no)
        except ValueError:
            return "ERR bad No %s" % no
        if not math.isfinite(no):
            return "ERR bad No %s" % no
        n = len(self.profile_changes) + 1
        for i, ch in enumerate(self.chans.values()):
            # a fresh fading seed per change and channel, the same every run
            ch.retune(preset, no, self.a.seed + 1000 * n + i + 1)
        self.profile, self.preset, self.no = name, preset, no
        self.profile_changes.append({"block": self.block, "virtual_s": self.block * BLOCK_MS / 1000.0,
                                     "profile": name, "No_dBHz": no})
        return "OK profile %s No %.2f on %d channels from block %d" % (name, no, len(self.chans), self.block)

    def stats(self):
        return {
            "simulator": "oceanmail-s0sim",
            "evidence_level": "SIMULATOR",
            "profile": self.profile, "preset": self.preset, "No_dBHz": self.no,
            "block": self.block, "virtual_s": self.block * BLOCK_MS / 1000.0,
            "added_one_way_delay_s": self.delay * BLOCK_MS / 1000.0,
            "late_blocks": self.late_blocks, "max_late_ms": round(self.max_late_ms, 1),
            "airtime_s": {n: s.keyed_blocks * BLOCK_MS / 1000.0 for n, s in self.stations.items()},
            "profile_changes": list(self.profile_changes),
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
                              if k - self.stations[c[0]].heard_keyed_block <= HANGOVER_BLOCKS]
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
                    keyed = (ptt == 1)
                    st.tx = st.tx_line.push(tx)
                    if st.ptt_line.push(keyed):
                        st.heard_keyed_block = k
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
                # 4) push TX through every outgoing channel
                for (s, d), ch in self.chans.items():
                    src = self.stations[s].tx if k >= ch.blackout_until else zero
                    ch.process(src)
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
    p.add_argument("--speed", type=float, default=1.0, help="virtual/wall ratio; 0 = free-run")
    p.add_argument("--watterson", required=True)
    p.add_argument("--run-dir", required=True)
    p.add_argument("--control", required=True)
    p.add_argument("--accept-timeout", type=float, default=60)
    p.add_argument("--one-way-delay-s", type=float, default=None,
                   help="added fixed one-way delay in seconds, whole 20 ms blocks, "
                        "at most %g (default: $%s, else 0)" % (MAX_ONE_WAY_DELAY_S, DELAY_ENV))
    a = p.parse_args()
    if a.one_way_delay_s is None:
        try:
            a.one_way_delay_s = float(os.environ.get(DELAY_ENV) or 0)
        except ValueError:
            p.error("%s must be a number of seconds" % DELAY_ENV)
    if not math.isfinite(a.one_way_delay_s) or a.one_way_delay_s < 0:
        p.error("--one-way-delay-s must be a finite number >= 0")
    if a.one_way_delay_s > MAX_ONE_WAY_DELAY_S:
        p.error("--one-way-delay-s (or %s) must be at most %g s, got %g"
                % (DELAY_ENV, MAX_ONE_WAY_DELAY_S, a.one_way_delay_s))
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
