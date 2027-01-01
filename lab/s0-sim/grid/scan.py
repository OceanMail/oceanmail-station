#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Can an idle Station scan the data channels? (station #873)

SIMULATOR ONLY: never on-air evidence. One caller ("c", STC) and one
scanning Station ("s", STS) on `scansim.py`, which gives every node a
channel. The scanner hops the way a scanning host drives Mercury:
`LISTEN OFF`, retune, `LISTEN ON` (a `LISTEN OFF` drops what Mercury's
decoders hold, TNC.md "Scanning hosts"). `MONITOR ON` reports each frame it
decodes, so the time a call sign is heard comes from `MONITOR ... FROM=STC`.

    scan.py PROFILE NCH MODE DWELL STOP KIND SEED SLOT CALLS [RETUNE_S]

- MODE `scan` hops over NCH channels with DWELL seconds on each; `base`
  stays on the caller's channel (the baseline).
- STOP is what ends a dwell early: `none` (the slow scan), `busy`
  (Mercury's `BUSY ON`, `BUSYDETECT ON`), `energy` (the input's power over
  the last 200 ms at least ENERGY_DB above its floor, from the simulator)
  or `pending` (Mercury's `PENDING`, sent once a decoder locks on a frame).
  After a stop the scanner holds HOLD_S for a decode; `PENDING` and a
  session keep it there as they do a scanning host (BPQ32 holds from
  `PENDING` to `CANCELPENDING`).
- KIND `cq`: the caller sends `CQFRAME STC 2300` every CQ_EVERY_S until the
  scanner hears it, or CALL_MAX_S. `call`: `CONNECT STC STS` with Mercury's
  own CALL schedule; heard when the scanner decodes a CALL from STC,
  answered when the scanner reports `CONNECTED`.
  SCAN_RETRIES=n makes the caller send `RETRIES n` first (n/2 fast
  DATAC16 CALLs, at most 4, before the first MFSK one; TNC.md `RETRIES`).
- KIND `session` (a busy channel): STA calls STB on channel 0 again and
  again, and sends SESSION_BYTES on each session, for IDLE_S. The scanner
  hops past; each stop on channel 0 records what it decoded there and how
  long it stayed. The scanner must never key.
- KIND `idle`: no caller. False stops on noise alone, and with VOICE=1 on a
  voice-like signal that comes and goes on random channels.

Each call starts on a random channel at a random time. One JSON line per
call and a summary line, with `evidence_level: SIMULATOR` and
`late_blocks`.
"""
import json
import os
import random
import re
import socket
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(HERE, ".."))
import gridlab  # noqa: E402
import s0lib  # noqa: E402

CQ_EVERY_S = float(os.environ.get("SCAN_CQ_EVERY_S", "10"))
CALL_MAX_S = float(os.environ.get("SCAN_CALL_MAX_S", "300"))
HOLD_S = float(os.environ.get("SCAN_HOLD_S", "12"))
ENERGY_DB = float(os.environ.get("SCAN_ENERGY_DB", "1.0"))
POLL_S = 0.1
IDLE_S = float(os.environ.get("SCAN_IDLE_S", "600"))
# SCAN_SETTLE=1: after a retune, keep LISTEN OFF until the retune time is
# over (and 0.1 s more), so Mercury's decoders never see the step from the
# radio's mute back to noise
SETTLE = os.environ.get("SCAN_SETTLE") == "1"
RETUNE_S = 0.2  # set from the command line
RETRIES = int(os.environ.get("SCAN_RETRIES", "0"))  # caller's RETRIES; 0 = Mercury's default
SESSION_BYTES = int(os.environ.get("SCAN_SESSION_BYTES", "4000"))


def start_lab(run_dir, nodes, links, profile, seed, slot, chan, retune_s):
    """s0lib.Lab with scansim.py in place of s0sim.py."""
    os.environ["SCAN_CHAN"] = ",".join("%s:%d" % kv for kv in chan.items())
    os.environ["SCAN_RETUNE_S"] = str(retune_s)
    real = subprocess.Popen

    def popen(args, *a, **k):
        if any(str(x).endswith("s0sim.py") for x in args):
            args = [os.path.join(HERE, "scansim.py") if str(x).endswith("s0sim.py") else x for x in args]
            args += ["--speed", str(gridlab.SPEED)]
        return real(args, *a, **k)

    lab = s0lib.Lab(run_dir, nodes, links, profile, seed, slot=slot)
    subprocess.Popen = popen
    try:
        lab.start()
    finally:
        subprocess.Popen = real
    return lab


class Scanner(threading.Thread):
    """Hops over `nch` channels (or holds one), and logs what it did."""

    def __init__(self, lab, node, nch, dwell, stop, rng, fixed=None):
        super().__init__(daemon=True)
        self.log = open(os.path.join(lab.run_dir, "scanner.log"), "w", buffering=1)
        self.lab, self.node, self.nch, self.dwell, self.stop_rule = lab, node, nch, dwell, stop
        self.rng, self.fixed = rng, fixed
        self.halt = False
        self.t_end = None    # end of the measurement, set by finish()
        self.chan = fixed if fixed is not None else rng.randrange(nch)
        self.stops = []      # {t, chan, why, held_s, decoded}
        self.hops = 0
        self.seen = 0        # index into node.ctl_lines
        self.busy = False
        self.pending = False
        self.connected = False
        self.lock = threading.Lock()

    def cmd(self, line):
        self.node.c.sendall((line + "\r").encode())

    def lines(self):
        new = self.node.ctl_lines[self.seen:]
        self.seen += len(new)
        for t, ln in new:
            self.log.write("%.2f ch%d %s\n" % (t, self.chan, ln))
            if ln == "BUSY ON":
                self.busy = True
            elif ln == "BUSY OFF":
                self.busy = False
            elif ln == "PENDING":
                self.pending = True
            elif ln == "CANCELPENDING":
                self.pending = False
            elif ln.startswith("CONNECTED"):
                self.connected, self.pending = True, False
            elif ln.startswith("DISCONNECTED"):
                # a callee may hold on with PENDING after this (TNC.md,
                # PENDING): a new PENDING line sets it again
                self.connected, self.pending = False, False
        return new

    def tune(self, ch):
        self.cmd("LISTEN OFF")
        self.lab.sim_cmd("tune %s %d" % (self.node.name, ch))
        if SETTLE:
            gridlab.sleep(RETUNE_S + 0.1)
        self.cmd("LISTEN ON")
        self.chan = ch
        self.hops += 1
        self.log.write("%.2f hop to ch%d\n" % (self.node.now(), ch))
        self.busy = self.pending = False

    def signal(self, new):
        if self.stop_rule == "busy":
            return self.busy or any(ln == "BUSY ON" for _, ln in new)
        if self.stop_rule == "pending":
            return self.pending or any(ln == "PENDING" for _, ln in new)
        if self.stop_rule == "energy":
            e = json.loads(self.lab.sim_cmd("energy %s 200" % self.node.name))
            return e["db"] is not None and e["db"] - e["floor_db"] >= ENERGY_DB
        return False

    def decoded(self, new):
        return any("FROM=STC" in ln for _, ln in new)

    def finish(self, t_end):
        """End the measurement at `t_end`: stop hopping, wait for the last
        hold to close, and count no hold time after `t_end`."""
        self.t_end = t_end
        self.halt = True
        self.join(timeout=30)

    def hold(self, why, t0, new):
        """Stay for HOLD_S, longer while PENDING or a session lasts. `new`
        is the batch of lines that caused the stop: it counts as heard."""
        ch, decoded = self.chan, self.decoded(new)
        rec = {"t": round(t0, 2), "chan": ch, "why": why, "held_s": None, "decoded": decoded,
               "heard": [ln[8:60] for _, ln in new if ln.startswith("MONITOR")]}
        self.log.write("%.2f stop on ch%d (%s)\n" % (t0, ch, why))
        self.stops.append(rec)
        end = t0 + HOLD_S
        while not self.halt:
            new = self.lines()
            decoded = decoded or self.decoded(new)
            rec["decoded"] = decoded
            for _, ln in new:
                if ln.startswith("MONITOR"):
                    rec["heard"].append(ln[8:60])
            now = self.node.now()
            if self.pending or self.connected:
                end = max(end, now + 1.0)
            if now >= end:
                break
            gridlab.sleep(POLL_S)
        t1 = self.node.now()
        if self.t_end is not None:
            t1 = min(t1, self.t_end)
        rec["held_s"] = round(t1 - t0, 2)
        self.log.write("%.2f leave ch%d after %.1f s, decoded %s, pending %s, connected %s\n"
                       % (self.node.now(), ch, rec["held_s"], decoded, self.pending, self.connected))

    def run(self):
        self.cmd("MONITOR ON")
        if self.stop_rule == "busy":
            self.cmd("BUSYRESEED OFF")
            self.cmd("BUSYDETECT ON")
        if self.fixed is not None:
            self.lab.sim_cmd("tune %s %d" % (self.node.name, self.fixed))
        while not self.halt:
            if self.fixed is None:
                self.tune((self.chan + 1) % self.nch)
            t_arrive = self.node.now()
            while not self.halt:
                new = self.lines()
                now = self.node.now()
                if self.pending or self.connected or self.decoded(new):
                    self.hold("pending" if self.pending else "decode", now, new)
                    break
                if self.signal(new):
                    self.hold(self.stop_rule, now, new)
                    break
                if self.fixed is None and now - t_arrive >= self.dwell:
                    break
                gridlab.sleep(POLL_S)


class Pair(threading.Thread):
    """STA calls STB again and again on channel 0 and sends SESSION_BYTES
    on each session's data port: the busy channel of AC 6."""

    def __init__(self, lab, t0):
        super().__init__(daemon=True)
        self.t, self.t0 = {}, t0
        for n in ("a", "b"):
            p = lab.ports[n]["mercury"]
            c = socket.create_connection(("127.0.0.1", p))
            d = socket.create_connection(("127.0.0.1", p + 1))
            self.t[n] = {"c": c, "d": d, "lines": []}
            threading.Thread(target=self._ctl, args=(n,), daemon=True).start()
            threading.Thread(target=self._drain, args=(d,), daemon=True).start()
            for x in ("MYCALL ST%s" % n.upper(), "LISTEN ON"):
                c.sendall((x + "\r").encode())
                time.sleep(0.05)
        self.halt = False
        self.sessions = []   # [t_connected, t_disconnected]

    def now(self):
        return (time.time() - self.t0[0]) * gridlab.SPEED

    def _ctl(self, n):
        b = b""
        c = self.t[n]["c"]
        while True:
            try:
                d = c.recv(4096)
            except OSError:
                return
            if not d:
                return
            b += d.replace(b"\n", b"\r")
            while b"\r" in b:
                ln, b = b.split(b"\r", 1)
                ln = ln.decode(errors="replace")
                if ln and not ln.startswith(("IAMALIVE", "BUFFER", "SN ", "BITRATE")):
                    self.t[n]["lines"].append((self.now(), ln))

    @staticmethod
    def _drain(d):
        while True:
            try:
                if not d.recv(4096):
                    return
            except OSError:
                return

    def wait(self, n, pred, limit):
        end = self.now() + limit
        i = 0
        while self.now() < end and not self.halt:
            lines = self.t[n]["lines"]
            for t, ln in lines[i:]:
                if pred(ln):
                    return t
            i = len(lines)
            gridlab.sleep(0.1)
        return None

    def run(self):
        a = self.t["a"]
        while not self.halt:
            a["lines"].clear()
            a["c"].sendall(b"CONNECT STA STB\r")
            tc = self.wait("a", lambda ln: ln.startswith(("CONNECTED", "DISCONNECTED")), 400)
            if tc is None or not any(ln.startswith("CONNECTED") for _, ln in a["lines"]):
                gridlab.sleep(5)
                continue
            rec = [round(tc, 2), None]
            self.sessions.append(rec)
            a["d"].sendall(bytes(random.Random(int(tc)).getrandbits(8) for _ in range(SESSION_BYTES)))
            # Mercury's BUFFER reports are dropped above; give the transfer
            # time, then end the session
            self.wait("a", lambda ln: ln.startswith("DISCONNECTED"), 120 + SESSION_BYTES / 40.0)
            if not any(ln.startswith("DISCONNECTED") for _, ln in a["lines"]):
                a["c"].sendall(b"DISCONNECT\r")
                self.wait("a", lambda ln: ln.startswith("DISCONNECTED"), 120)
            rec[1] = round(self.now(), 2)
            gridlab.sleep(3)


def keyed(run_dir, node, offset):
    """[(t_on, t_off)] of `node` in harness time, from scansim's keying.log."""
    out, on = [], None
    try:
        for ln in open(os.path.join(run_dir, "keying.log")):
            p = ln.split()
            if len(p) >= 3 and p[1] == node:
                t = int(p[0]) * 0.02 + offset
                if p[2] == "on":
                    on = t
                elif on is not None:
                    out.append((on, t))
                    on = None
    except OSError:
        pass
    if on is not None:
        out.append((on, float("inf")))
    return out


def session_run(lab, run_dir, ns, t0, tag, profile, nch, mode, dwell, stop, retune, seed, rng):
    """AC 6: the scanner meets a session between two others on channel 0."""
    b = json.loads(lab.sim_cmd("chan s"))["block"]
    offset = ns.now() - b * 0.02
    pair = Pair(lab, t0)
    pair.start()
    sc = Scanner(lab, ns, nch, dwell, stop, rng, fixed=0 if mode == "base" else None)
    sc.start()
    t_start = ns.now()
    while ns.now() - t_start < IDLE_S:
        gridlab.sleep(1)
    span = ns.now() - t_start
    pair.halt = True
    sc.finish(t_start + span)
    gridlab.sleep(1)
    st = lab.stats()
    busy = keyed(run_dir, "a", offset) + keyed(run_dir, "b", offset)
    own = [iv for iv in keyed(run_dir, "s", offset) if iv[1] > t_start]
    on0 = [x for x in sc.stops if x["chan"] == 0]
    for x in on0:
        x["calls_heard"] = sorted({m.split("FROM=")[1].split()[0] for m in x["heard"] if "FROM=" in m})
        x["frames"] = sorted({" ".join(m.split()[:2]) for m in x["heard"]})
    sess = [x for x in pair.sessions if x[1] is not None]
    in_sess = sum(e - s for s, e in sess)
    out = {"schema": "oceanmail-s0-scan-busy-1", "evidence_level": "SIMULATOR", "not_on_air": True,
           "tag": tag, "profile": profile, "channels": nch, "mode": mode, "dwell_s": dwell, "stop": stop,
           "energy_db": ENERGY_DB if stop == "energy" else None, "retune_s": retune, "seed": seed,
           "span_s": round(span, 1), "sessions": len(sess), "session_s": round(in_sess, 1),
           "pair_keyed_s": round(sum(min(e, t_start + span) - max(s, t_start) for s, e in busy
                                     if e > t_start and s < t_start + span), 1),
           "hops": sc.hops, "stops_on_busy": len(on0),
           "held_on_busy_s": round(sum(x["held_s"] or 0 for x in on0), 1),
           "held_on_busy_share": round(sum(x["held_s"] or 0 for x in on0) / span, 4),
           "max_hold_s": max((x["held_s"] or 0 for x in on0), default=0),
           "stops_heard_a_call": sum(1 for x in on0 if x["calls_heard"]),
           "calls_heard": sorted({c for x in on0 for c in x["calls_heard"]}),
           "stops_elsewhere": len(sc.stops) - len(on0),
           "scanner_keyed_s": round(sum(e - s for s, e in own if e != float("inf")), 1),
           "scanner_keyups": len(own),
           "stops_heard_a_frame": sum(1 for x in on0 if x["heard"]),
           "stops": [{k: x[k] for k in ("t", "why", "held_s", "calls_heard", "frames")} for x in on0],
           "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"], "grid_speed": gridlab.SPEED}
    print(json.dumps(out), flush=True)


def main():
    a = sys.argv[1:]
    profile, nch, mode, dwell, stop, kind = a[0], int(a[1]), a[2], float(a[3]), a[4], a[5]
    seed, slot, calls = int(a[6]), int(a[7]), int(a[8])
    retune = float(a[9]) if len(a) > 9 else 0.2
    global RETUNE_S
    RETUNE_S = retune
    voice = os.environ.get("VOICE") == "1"
    edb = "-e%g" % ENERGY_DB if stop == "energy" and ENERGY_DB != 1.0 else ""
    edb += "-rt%d" % RETRIES if kind == "call" and RETRIES else ""
    edb += "-fnoise" if os.environ.get("SCAN_RETUNE_FILL") == "noise" else ""
    edb += "-settle" if SETTLE else ""
    tag = "scan-%s-n%d-%s-d%g-%s%s-%s-r%g-s%d%s" % (profile, nch, mode, dwell, stop, edb, kind, retune, seed,
                                                   "-voice" if voice else "")
    run_dir = os.path.join(os.environ.get("GRID_OUT", "/tmp/grid"), tag)
    subprocess.run(["rm", "-rf", run_dir])
    rng = random.Random(seed)
    nodes = ["c", "s"] if kind != "idle" else ["s"]
    links = [("c", "s")] if kind != "idle" else []
    if kind == "idle":
        nodes, links = ["s", "q"], [("q", "s")]  # q never keys: s0lib wants a link
    if kind == "session":
        nodes, links = ["s", "a", "b"], [("a", "b"), ("a", "s"), ("b", "s")]
    lab = start_lab(run_dir, nodes, links, profile, 1000 + seed, slot, {n: 0 for n in nodes}, retune)
    t0 = [time.time()]
    out = []
    try:
        ns = gridlab.Node(lab, "s", lambda *x: None, t0)
        if kind == "session":
            return session_run(lab, run_dir, ns, t0, tag, profile, nch, mode, dwell, stop, retune, seed, rng)
        nc = gridlab.Node(lab, nodes[0] if nodes[0] != "s" else "q", lambda *x: None, t0)
        nc.c.sendall(b"LISTEN OFF\r") if kind == "idle" else None
        b = json.loads(lab.sim_cmd("chan s"))["block"]
        offset = ns.now() - b * 0.02
        fixed = None
        if mode == "base":
            fixed = 0
        sc = Scanner(lab, ns, nch, dwell, stop, rng, fixed=fixed)
        sc.start()
        if kind == "idle":
            t_start = ns.now()
            while ns.now() - t_start < IDLE_S:
                if voice and rng.random() < POLL_S / 20.0:  # a voice spell every ~20 s
                    lab.sim_cmd("voice %d %.1f" % (rng.randrange(nch), rng.uniform(2, 15)))
                gridlab.sleep(POLL_S)
            span = ns.now() - t_start
            sc.finish(t_start + span)
            st = lab.stats()
            stops = [x for x in sc.stops if x["why"] not in ("decode",)]
            for x in stops:
                blk = (x["t"] - offset) / 0.02
                x["voice"] = any(v["chan"] == x["chan"] and v["from_block"] - 10 <= blk <= v["until"] + 10
                                 for v in st.get("voice", []))
            noise = [x for x in stops if not x["voice"]]
            spells = st.get("voice", [])
            out.append({"schema": "oceanmail-s0-scan-idle-1", "evidence_level": "SIMULATOR", "not_on_air": True,
                        "tag": tag, "profile": profile, "channels": nch, "mode": mode, "dwell_s": dwell,
                        "stop": stop, "energy_db": ENERGY_DB if stop == "energy" else None,
                        "retune_s": retune, "voice": voice, "seed": seed, "span_s": round(span, 1),
                        "hops": sc.hops, "false_stops": len(stops),
                        "false_stop_s": round(sum(x["held_s"] or 0 for x in stops), 1),
                        "false_stop_share": round(sum(x["held_s"] or 0 for x in stops) / span, 4),
                        "stops_on_noise": len(noise), "noise_stop_s": round(sum(x["held_s"] or 0 for x in noise), 1),
                        "stops_on_voice": len(stops) - len(noise),
                        "voice_stop_s": round(sum(x["held_s"] or 0 for x in stops if x["voice"]), 1),
                        "voice_spells": len(spells),
                        "voice_air_s": round(sum(v["until"] - v["from_block"] for v in spells) * 0.02, 1),
                        "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"], "grid_speed": gridlab.SPEED})
            print(json.dumps(out[-1]), flush=True)
            return
        for i in range(calls):
            # wait for a quiet channel, then a random start in the scan cycle
            lab.wait_quiet(quiet_s=gridlab.delay(4), timeout=gridlab.delay(400))
            ch = fixed if fixed is not None else rng.randrange(nch)
            lab.sim_cmd("tune c %d" % ch)
            gridlab.sleep(rng.uniform(0, max(nch * dwell, 1)))
            nstops0 = len(sc.stops)
            t_call = nc.now()
            nc.ctl_lines.clear()
            heard = None
            sends = 0
            if kind == "cq":
                nxt = t_call
                while nc.now() - t_call < CALL_MAX_S and heard is None:
                    if nc.now() >= nxt:
                        nc.c.sendall(b"CQFRAME STC 2300\r")
                        sends += 1
                        nxt += CQ_EVERY_S
                    gridlab.sleep(POLL_S)
                    heard = next((t for t, ln in ns.ctl_lines if "FROM=STC" in ln and t >= t_call), None)
            else:
                if RETRIES:
                    nc.c.sendall(b"RETRIES %d\r" % RETRIES)
                    gridlab.sleep(0.2)
                nc.c.sendall(b"CONNECT STC STS\r")
                connected_s = None
                while nc.now() - t_call < CALL_MAX_S + 60:
                    gridlab.sleep(POLL_S)
                    if heard is None:
                        heard = next((t for t, ln in ns.ctl_lines if "CALL FROM=STC" in ln and t >= t_call), None)
                    if connected_s is None:
                        connected_s = next((t for t, ln in ns.ctl_lines if ln.startswith("CONNECTED") and t >= t_call), None)
                    if connected_s is not None or any(ln.startswith("DISCONNECTED") for _, ln in nc.ctl_lines):
                        break
                nc.c.sendall(b"DISCONNECT\r")
                gridlab.sleep(15)
            t_end = nc.now()
            gridlab.sleep(1)  # let keying.log catch up
            k = [iv for iv in keyed(run_dir, "c", offset) if iv[1] > t_call - 0.5 and iv[0] < t_end]
            t_key0 = k[0][0] if k else None
            upto = heard if heard is not None else t_end
            before = [iv for iv in k if iv[0] < upto]
            stops = sc.stops[nstops0:]
            on_ch = [x for x in stops if x["chan"] == ch]
            row = {"schema": "oceanmail-s0-scan-1", "evidence_level": "SIMULATOR", "not_on_air": True,
                   "tag": tag, "call": i, "profile": profile, "channels": nch, "mode": mode, "dwell_s": dwell,
                   "stop": stop, "kind": kind, "retune_s": retune, "seed": seed, "caller_chan": ch,
                   "heard": heard is not None,
                   "time_to_heard_s": round(heard - t_key0, 2) if heard is not None and t_key0 is not None else None,
                   "keyups_before_heard": len(before),
                   "airtime_before_heard_s": round(sum(min(e, upto) - s for s, e in before), 2),
                   "cq_sent": sends if kind == "cq" else None,
                   "stopped_on_caller": bool(on_ch),
                   "miss": None if heard is not None else ("stopped_no_decode" if on_ch else "never_stopped"),
                   "false_stops": len([x for x in stops if x["chan"] != ch]),
                   "false_stop_s": round(sum(x["held_s"] or 0 for x in stops if x["chan"] != ch), 2)}
            if kind == "call":
                row["answered"] = connected_s is not None
                row["time_to_connected_s"] = (round(connected_s - t_key0, 2)
                                              if connected_s is not None and t_key0 is not None else None)
            out.append(row)
            print(json.dumps(row), flush=True)
        sc.halt = True
        st = lab.stats()
        hs = sorted(r["time_to_heard_s"] for r in out if r["time_to_heard_s"] is not None)
        summ = {"schema": "oceanmail-s0-scan-summary-1", "evidence_level": "SIMULATOR", "not_on_air": True,
                "tag": tag, "profile": profile, "channels": nch, "mode": mode, "dwell_s": dwell, "stop": stop,
                "energy_db": ENERGY_DB if stop == "energy" else None, "kind": kind,
                "retries": RETRIES if kind == "call" else None, "retune_s": retune, "seed": seed, "calls": len(out),
                "heard": sum(r["heard"] for r in out),
                "median_s": hs[len(hs) // 2] if hs else None,
                "p95_s": hs[min(len(hs) - 1, int(round(0.95 * (len(hs) - 1))))] if hs else None,
                "never_stopped": sum(r["miss"] == "never_stopped" for r in out),
                "stopped_no_decode": sum(r["miss"] == "stopped_no_decode" for r in out),
                "answered": sum(r.get("answered") or False for r in out) if kind == "call" else None,
                "hops": sc.hops, "late_blocks": st["late_blocks"], "max_late_ms": st["max_late_ms"],
                "grid_speed": gridlab.SPEED, "run_dir": run_dir}
        print(json.dumps(summ), flush=True)
    finally:
        lab.stop()


if __name__ == "__main__":
    main()
