#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""S0 simulator with channels, for the scan tests (station #873).

SIMULATOR ONLY: never on-air evidence. This is `s0sim.Sim` with one
change: every node is on a channel, and a node hears a link only while
the link's sender is on the node's own channel. A node that changes
channel hears silence (zeros) for `--retune-s`, the radio's retune time
(SCAN_RETUNE_FILL=noise: its own noise instead, with no step).
Everything else is s0sim's: Mercury on the virtual-clock socket, a
Watterson channel per link direction, collisions as summed audio, pacing
and the late-block count (gate SIM-5).

Noise: a node that hears no keyed sender on its channel hears its own
noise-only channel (zeros through the profile's Watterson model), not the
noise of an incoming link, because that link's sender may be keyed on
another channel.

Voice: `voice CH SECONDS` puts a non-Mercury signal on channel CH: speech-
like audio (a few harmonics of a 120 to 200 Hz pitch under moving formants,
in 4 Hz syllables with pauses), at about Mercury's drive level, through a
channel of the profile to every node. It is for the false-stop test.

Control (added to s0sim's): one line each on the control socket
    tune NODE CH          NODE moves to channel CH; deaf for the retune time
    energy NODE MS        mean input power over the last MS ms (deaf blocks
                          left out), and the node's noise floor, in dB
    voice CH SECONDS      the voice signal on CH for SECONDS
    chan NODE             the node's channel and whether it is deaf now
"""
import argparse
import json
import math
import os
import struct
import sys
import threading
import time
from collections import deque

import numpy as np

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, ".."))
import s0sim  # noqa: E402
from s0sim import BLOCK, BLOCK_MS, HANGOVER_BLOCKS, HDR_SIM, HDR_STA, PROFILES, Channel  # noqa: E402

POWER_HISTORY_BLOCKS = 1500  # 30 s of per-block input power per node
VOICE_RMS = 3000.0           # about Mercury's drive level on the socket


def block_power_db(x):
    p = float(np.mean(x.astype(np.float64) ** 2))
    return 10.0 * math.log10(p + 1e-9)


class Voice:
    """Speech-like audio for one channel, from a seeded generator."""

    def __init__(self, seed):
        self.rng = np.random.default_rng(seed)
        self.n = 0
        self.pitch = 150.0
        self.formants = (500.0, 1500.0, 2500.0)

    def block(self):
        t = (self.n + np.arange(BLOCK)) / 8000.0
        self.n += BLOCK
        if self.n % 1600 < BLOCK:  # every 0.2 s: a new pitch and vowel
            self.pitch = float(self.rng.uniform(120, 200))
            self.formants = (float(self.rng.uniform(300, 800)), float(self.rng.uniform(900, 2000)),
                             float(self.rng.uniform(2200, 2900)))
        syll = 0.5 * (1 + np.sin(2 * np.pi * 4.0 * t))  # 4 Hz syllables
        if (self.n // 8000) % 3 == 2:                     # a pause every 3 s
            syll = syll * 0.05
        out = np.zeros(BLOCK)
        h = self.pitch
        while h < 3000:
            gain = sum(math.exp(-((h - f) / 150.0) ** 2) for f in self.formants)
            out += gain * np.sin(2 * np.pi * h * t)
            h += self.pitch
        rms = float(np.sqrt(np.mean(out ** 2))) or 1.0
        return (out / rms * VOICE_RMS * syll).clip(-32767, 32767).astype(np.int16)


class ScanSim(s0sim.Sim):
    def __init__(self, a):
        super().__init__(a)
        self.chan = {n: 0 for n in self.nodes}
        for spec in (a.chan or "").split(","):
            if spec:
                n, c = spec.split(":")
                self.chan[n] = int(c)
        self.retune_blocks = int(round(a.retune_s * 1000 / BLOCK_MS))
        self.retune_fill = os.environ.get("SCAN_RETUNE_FILL", "zero")
        self.deaf_until = {n: 0 for n in self.nodes}
        self.tunes = {n: 0 for n in self.nodes}
        self.power = {n: deque(maxlen=POWER_HISTORY_BLOCKS) for n in self.nodes}
        preset, no = PROFILES[a.profile]
        if a.no is not None:
            no = a.no
        seed = a.seed + 5000
        self.noise = {}
        self.vchans = {}
        for n in self.nodes:
            seed += 1
            self.noise[n] = Channel(a.watterson, "noise", n, preset, no, seed, a.run_dir)
            seed += 1
            self.vchans[n] = Channel(a.watterson, "voice", n, preset, no, seed, a.run_dir)
        self.voices = {}         # channel -> Voice
        self.voice_until = {}    # channel -> block
        self.voice_heard = {}    # channel -> last block it was on (hangover)
        self.voice_log = []

    def handle(self, line):
        parts = line.split()
        with self.lock:
            if parts[:1] == ["tune"] and len(parts) == 3 and parts[1] in self.chan:
                n, c = parts[1], int(parts[2])
                if c != self.chan[n]:
                    self.chan[n] = c
                    self.deaf_until[n] = self.block + self.retune_blocks
                    self.tunes[n] += 1
                return "OK %s on %d from block %d deaf until %d" % (n, c, self.block, self.deaf_until[n])
            if parts[:1] == ["chan"] and len(parts) == 2 and parts[1] in self.chan:
                n = parts[1]
                return json.dumps({"node": n, "chan": self.chan[n], "deaf": self.block < self.deaf_until[n],
                                   "block": self.block})
            if parts[:1] == ["energy"] and len(parts) == 3 and parts[1] in self.chan:
                n, ms = parts[1], float(parts[2])
                hist = [p for p in self.power[n] if p is not None]
                k = max(1, int(ms / BLOCK_MS))
                recent = [p for p in list(self.power[n])[-k:] if p is not None]
                if not recent or len(hist) < 50:
                    return json.dumps({"node": n, "db": None, "floor_db": None, "block": self.block})
                lin = sum(10 ** (p / 10) for p in recent) / len(recent)
                floor = sorted(hist)[len(hist) // 5]  # 20th percentile: the noise
                return json.dumps({"node": n, "db": round(10 * math.log10(lin), 2),
                                   "floor_db": round(floor, 2), "block": self.block})
            if parts[:1] == ["voice"] and len(parts) == 3:
                c, secs = int(parts[1]), float(parts[2])
                if c not in self.voices:
                    self.voices[c] = Voice(self.a.seed + 7000 + c)
                self.voice_until[c] = self.block + int(secs * 1000 / BLOCK_MS)
                self.voice_log.append({"chan": c, "from_block": self.block, "until": self.voice_until[c]})
                return "OK voice on %d until block %d" % (c, self.voice_until[c])
        return super().handle(line)

    def stats(self):
        st = super().stats()
        st["simulator"] = "oceanmail-s0sim-scan"
        st["chan"] = dict(self.chan)
        st["tunes"] = dict(self.tunes)
        st["retune_s"] = self.retune_blocks * BLOCK_MS / 1000.0
        st["retune_fill"] = self.retune_fill
        st["voice"] = list(self.voice_log)
        return st

    def run(self):
        # s0sim.Sim.run with the mixing in step 1 changed (see the header).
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
                # 1) per node RX: keyed senders on the node's channel, else
                # its own noise; silence while it retunes
                rx = {}
                for n in self.nodes:
                    if k < self.deaf_until[n]:
                        # SCAN_RETUNE_FILL=noise: the node's own noise
                        # goes on through the retune (no step to silence)
                        rx[n] = self.noise[n].last_out if self.retune_fill == "noise" else zero
                        self.power[n].append(None)
                        continue
                    c = self.chan[n]
                    active = [self.chans[l].last_out for l in self.incoming[n]
                              if self.chan[l[0]] == c
                              and k - self.stations[l[0]].heard_keyed_block <= HANGOVER_BLOCKS]
                    if k - self.voice_heard.get(c, -10**9) <= HANGOVER_BLOCKS:
                        active.append(self.vchans[n].last_out)
                    if not active:
                        active = [self.noise[n].last_out]
                    acc = np.zeros(BLOCK, dtype=np.int32)
                    for x in active:
                        acc += x
                    rx[n] = np.clip(acc, -32768, 32767).astype(np.int16)
                    self.power[n].append(block_power_db(rx[n]))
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
                            keylog.write("%d %s on %d\n" % (k, n, self.chan[n]))
                    elif st._key_start is not None:
                        st.keyed_intervals.append((st._key_start, k))
                        keylog.write("%d %s off\n" % (k, n))
                        st._key_start = None
                    st.ptt = ptt
                # 4) push TX through every outgoing channel, noise and voice
                for (s, d), ch in self.chans.items():
                    src = self.stations[s].tx if k >= ch.blackout_until else zero
                    ch.process(src)
                vblock = {}
                for c, v in self.voices.items():
                    if k < self.voice_until.get(c, 0):
                        vblock[c] = v.block()
                        self.voice_heard[c] = k
                for n in self.nodes:
                    self.noise[n].process(zero)
                    self.vchans[n].process(vblock.get(self.chan[n], zero))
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
        for ch in list(self.chans.values()) + list(self.noise.values()) + list(self.vchans.values()):
            ch.close()


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--nodes", required=True)
    p.add_argument("--links", required=True)
    p.add_argument("--profile", default="good", choices=sorted(PROFILES))
    p.add_argument("--no", type=float, default=None)
    p.add_argument("--seed", type=int, default=1000)
    p.add_argument("--speed", type=float, default=1.0)
    p.add_argument("--watterson", required=True)
    p.add_argument("--run-dir", required=True)
    p.add_argument("--control", required=True)
    p.add_argument("--accept-timeout", type=float, default=60)
    p.add_argument("--chan", default=os.environ.get("SCAN_CHAN", ""), help="NODE:CH,... (default 0)")
    p.add_argument("--retune-s", type=float, default=float(os.environ.get("SCAN_RETUNE_S", "0.2")))
    a = p.parse_args()
    a.one_way_delay_s = 0.0
    sim = ScanSim(a)
    try:
        sim.run()
    except (ConnectionError, RuntimeError) as e:
        print("scansim: %s" % e, file=sys.stderr)
        with open(os.path.join(a.run_dir, "sim-stats.json"), "w") as f:
            st = sim.stats()
            st["error"] = str(e)
            json.dump(st, f)
        sys.exit(1)


if __name__ == "__main__":
    main()
