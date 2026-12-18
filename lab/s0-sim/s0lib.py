# SPDX-License-Identifier: AGPL-3.0-only
"""Shared plumbing for OceanMail S0 simulator runs.

Starts the channel simulator and one Mercury instance per node, and puts a
byte-counting TCP proxy in front of each Mercury TNC (control + data port), so
every arm is measured at the same boundary: the bytes a transport hands to
Mercury and the bytes Mercury hands back. Mercury's own framing is identical
for every arm and is accounted for by airtime (PTT time measured by the sim).

SIMULATOR ONLY. Results produced through this module are never on-air evidence.
"""
import json
import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
UPSTREAM = os.path.realpath(os.environ.get("S0_UPSTREAM", os.path.expanduser("~/s0-upstream")))  # setup.sh
MERCURY = os.environ.get("S0_MERCURY", os.path.join(UPSTREAM, "mercury", "mercury"))
WATTERSON = os.environ.get("S0_WATTERSON", os.path.join(UPSTREAM, "mercury", "utils", "watterson_test"))

# In-burst SNR3k = -No - CAL_DB for Mercury's default drive level through
# watterson_test (measured 2026-12-05: No -100 -> 89.4 dB in-burst; see README).
CAL_DB = 10.6

# profile -> (watterson preset, target in-burst SNR3k dB)
PROFILES = {
    "awgn-clean": (None, 60.0),
    "good": ("--ccir-good", 15.0),
    "moderate": ("--ccir-moderate", 8.0),
    "poor": ("--ccir-poor", 3.0),
    # ADR-007 Tier 0-1 (delivered rate below 0.3 kbps; station #213, gate
    # SIM-1): CCIR Poor fading at 0 dB in-burst SNR3k, low enough that
    # Mercury stays in its most robust modes. Measured rates: README.
    "tier01": ("--ccir-poor", 0.0),
    # ADR-007 Tier 1 (0.1 to 0.3 kbps; station #356): CCIR Moderate fading at
    # 5 dB, between `poor` and `moderate`. A medium item lands in Tier 1; a
    # small item stays in Tier 0, because the call set-up dominates it.
    # Measured rates: README.
    "tier1": ("--ccir-moderate", 5.0),
}


def sim_profile(profile):
    """s0sim's name for a profile's fading preset (s0sim takes No apart)."""
    return {None: "awgn-clean", "--ccir-good": "good", "--ccir-moderate": "moderate",
            "--ccir-poor": "poor"}[PROFILES[profile][0]]


def no_for(profile, snr_db=None):
    """Noise density for a profile; snr_db overrides the profile's target
    in-burst SNR3k (SNR sweeps keep the profile's multipath/Doppler preset)."""
    return -((PROFILES[profile][1] if snr_db is None else snr_db) + CAL_DB)


class CountingProxy:
    """TCP forwarder 127.0.0.1:listen -> 127.0.0.1:target, counting bytes.

    For the control port it also timestamps every status line from Mercury.
    """

    def __init__(self, listen, target, name, log_lines=False, logf=None, capture_dir=None):
        self.listen, self.target, self.name = listen, target, name
        # capture_dir: write every byte Mercury hands the client (down) to
        # <capture_dir>/<name>-cNNN.down, one file per connection
        self.capture_dir = capture_dir
        self.n_conns = 0
        self.up = 0     # client -> Mercury
        self.down = 0   # Mercury -> client
        self.log_lines = log_lines
        self.logf = logf
        self.lines = []
        self.lock = threading.Lock()
        self.ln = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
        self.ln.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.ln.bind(("127.0.0.1", listen))
        self.ln.listen(8)
        self.stop = False
        self.conns = []
        threading.Thread(target=self._accept, daemon=True).start()

    def _accept(self):
        while not self.stop:
            try:
                c, _ = self.ln.accept()
            except OSError:
                return
            try:
                u = socket.create_connection(("127.0.0.1", self.target), timeout=5)
                u.settimeout(None)
            except OSError:
                c.close()
                continue
            self.conns += [c, u]
            cap = None
            if self.capture_dir:
                os.makedirs(self.capture_dir, exist_ok=True)
                cap = open(os.path.join(self.capture_dir, "%s-c%03d.down" % (self.name, self.n_conns)), "wb")
            self.n_conns += 1
            threading.Thread(target=self._pump, args=(c, u, True), daemon=True).start()
            threading.Thread(target=self._pump, args=(u, c, False, cap), daemon=True).start()

    def captures(self):
        """Capture files of this proxy, in connection order. Read them after
        the session ends (station #250): the pump threads append to the open
        file of a live connection, so a read during a session can end mid-frame."""
        if not self.capture_dir:
            return []
        return [os.path.join(self.capture_dir, "%s-c%03d.down" % (self.name, k)) for k in range(self.n_conns)]

    def _pump(self, src, dst, upward, cap=None):
        buf = ""
        while True:
            try:
                d = src.recv(65536)
            except OSError:
                d = b""
            if not d:
                if cap:
                    cap.close()
                try:
                    dst.shutdown(socket.SHUT_WR)
                except OSError:
                    pass
                return
            if cap:
                cap.write(d)
                cap.flush()
            with self.lock:
                if upward:
                    self.up += len(d)
                else:
                    self.down += len(d)
            if self.log_lines:
                buf += d.decode(errors="replace").replace("\n", "\r")
                while "\r" in buf:
                    line, buf = buf.split("\r", 1)
                    if line.strip():
                        rec = (time.time(), "up" if upward else "down", line.strip())
                        self.lines.append(rec)
                        if self.logf:
                            self.logf.write("%.3f %s %s\n" % rec)
                            self.logf.flush()
            try:
                dst.sendall(d)
            except OSError:
                if cap:
                    cap.close()
                return

    def counters(self):
        with self.lock:
            return {"up": self.up, "down": self.down}

    def close(self):
        self.stop = True
        try:
            self.ln.close()
        except OSError:
            pass
        for c in self.conns:
            try:
                c.close()
            except OSError:
                pass


class Lab:
    """One simulated radio network: sim + Mercury per node + counting proxies."""

    def __init__(self, run_dir, nodes, links, profile, seed, slot=0, snr_db=None, capture_data=False):
        self.snr_db = snr_db
        self.capture_data = capture_data
        tnc_base = 20000 + 200 * slot
        mercury_base = 40000 + 200 * slot
        self.run_dir = run_dir
        os.makedirs(run_dir, exist_ok=True)
        self.nodes = nodes
        self.links = links
        self.profile = profile
        self.seed = seed
        self.procs = []
        self.proxies = {}
        self.ports = {}
        for i, n in enumerate(nodes):
            self.ports[n] = {"tnc": tnc_base + 10 * i, "mercury": mercury_base + 10 * i}
        self.ctl = os.path.join(run_dir, "sim-ctl.sock")

    def start(self):
        rd = self.run_dir
        sim_args = [sys.executable, os.path.join(HERE, "s0sim.py"),
                    "--nodes", ",".join(self.nodes),
                    "--links", ",".join("%s-%s" % l for l in self.links),
                    "--profile", "good",
                    "--no", "%.2f" % no_for(self.profile, self.snr_db),
                    "--seed", str(self.seed),
                    "--watterson", WATTERSON, "--run-dir", rd, "--control", self.ctl]
        # s0sim maps its own profile names; pass the preset through by name
        sim_args[sim_args.index("--profile") + 1] = sim_profile(self.profile)
        self.sim = subprocess.Popen(sim_args, stdout=open(os.path.join(rd, "sim.out"), "w"),
                                    stderr=subprocess.STDOUT, start_new_session=True)
        self.procs.append(self.sim)
        for _ in range(100):
            if os.path.exists(os.path.join(rd, "sim-ready")):
                break
            time.sleep(0.05)
        for n in self.nodes:
            mdir = os.path.join(rd, "mercury-%s" % n)
            os.makedirs(mdir, exist_ok=True)
            env = dict(os.environ, MERCURY_AUDIO_SOCK=os.path.join(rd, "%s.sock" % n))
            mp = self.ports[n]["mercury"]
            p = subprocess.Popen([MERCURY, "-x", "sock", "-p", str(mp), "-b", str(mp + 5)],
                                 cwd=mdir, env=env, stdout=open(os.path.join(mdir, "mercury.log"), "w"),
                                 stderr=subprocess.STDOUT, start_new_session=True)
            self.procs.append(p)
        # wait for sim to be running (all stations connected)
        for _ in range(600):
            try:
                if open(os.path.join(rd, "sim-ready")).read().startswith("running"):
                    break
            except OSError:
                pass
            time.sleep(0.05)
        else:
            raise RuntimeError("sim did not start")
        for n in self.nodes:
            mp, tp = self.ports[n]["mercury"], self.ports[n]["tnc"]
            for _ in range(100):
                try:
                    socket.create_connection(("127.0.0.1", mp), timeout=1).close()
                    break
                except OSError:
                    time.sleep(0.1)
            logf = open(os.path.join(rd, "tnc-%s-ctl.log" % n), "w")
            self.proxies[n] = {
                "ctl": CountingProxy(tp, mp, "%s-ctl" % n, log_lines=True, logf=logf),
                "data": CountingProxy(tp + 1, mp + 1, "%s-data" % n,
                                      capture_dir=os.path.join(rd, "capture") if self.capture_data else None),
            }

    def sim_cmd(self, cmd):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(10)
        s.connect(self.ctl)
        s.sendall((cmd + "\n").encode())
        buf = b""
        while not buf.endswith(b"\n"):
            d = s.recv(65536)
            if not d:
                break
            buf += d
        s.close()
        return buf.decode().strip()

    def stats(self):
        return json.loads(self.sim_cmd("stats"))

    def set_profile(self, profile):
        """Station #216 (gate SIM-4): switch every link to `profile` (a name
        in PROFILES: its preset and its No) from the sim's next block."""
        return self.sim_cmd("profile %s %.2f" % (sim_profile(profile), no_for(profile, self.snr_db)))

    def snapshot(self):
        st = self.stats()
        data = {n: self.proxies[n]["data"].counters() for n in self.nodes}
        return {"wall": time.time(), "sim": st, "data": data}

    def wait_quiet(self, quiet_s=6.0, timeout=180):
        """Wait until no station has keyed for quiet_s of virtual time."""
        t_end = time.time() + timeout
        last = None
        quiet_since = time.time()
        while time.time() < t_end:
            st = self.stats()
            air = sum(st["airtime_s"].values())
            if air != last:
                last = air
                quiet_since = time.time()
            elif time.time() - quiet_since >= quiet_s:
                return True
            time.sleep(0.5)
        return False

    def stop(self):
        try:
            self.sim_cmd("stop")
        except OSError:
            pass
        time.sleep(0.5)
        for pr in self.proxies.values():
            for p in pr.values():
                p.close()
        for p in self.procs:
            try:
                os.killpg(p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                pass
        for p in self.procs:
            try:
                p.wait(timeout=5)
            except subprocess.TimeoutExpired:
                pass


def occupancy(run_dir, b0, b1):
    """Channel occupancy inside blocks [b0, b1): first key-up to last key-down
    of any station, from the sim's keying log (sample time, outside Mercury)."""
    first = last = None
    on = {}
    try:
        lines = open(os.path.join(run_dir, "keying.log")).read().split("\n")
    except OSError:
        return None
    for ln in lines:
        p = ln.split()
        if len(p) != 3:
            continue
        k, n, ev = int(p[0]), p[1], p[2]
        if k < b0 or k >= b1:
            continue
        if ev == "on":
            first = k if first is None else first
            on[n] = k
        else:
            last = k
    if first is None:
        return 0.0
    if last is None or last < first:
        last = b1
    return round((last - first) * 0.02, 2)


def delta(a, b, run_dir=None):
    """Difference between two snapshots (b - a)."""
    air = {n: round(b["sim"]["airtime_s"][n] - a["sim"]["airtime_s"][n], 2) for n in b["sim"]["airtime_s"]}
    data = {n: {k: b["data"][n][k] - a["data"][n][k] for k in ("up", "down")} for n in b["data"]}
    return {
        "virtual_s": round(b["sim"]["virtual_s"] - a["sim"]["virtual_s"], 2),
        "wall_s": round(b["wall"] - a["wall"], 2),
        "airtime_s": air,
        "airtime_total_s": round(sum(air.values()), 2),
        "tnc_bytes": data,
        "occupancy_s": occupancy(run_dir, a["sim"]["block"], b["sim"]["block"]) if run_dir else None,
    }


def drop_watcher(lab, node, expected, frac, blackout_s, state):
    """Black out the channel once `node` (the receiver) has been handed
    frac*expected bytes by its Mercury, i.e. bytes that really crossed the
    simulated air. Bytes the sender has merely queued into Mercury do not count."""
    base = lab.proxies[node]["data"].counters()["down"]
    target = base + int(expected * frac)
    while not state.get("done"):
        now = lab.proxies[node]["data"].counters()["down"]
        if now >= target:
            state["drop_at_rx_bytes"] = now - base
            state["drop_wall"] = time.time()
            state["reply"] = lab.sim_cmd("blackout all %d" % blackout_s)
            return
        time.sleep(0.05)


def blackout_schedule(seed, count, blackout_s, blackout_s_max=None, first=0.1, last=0.9, min_gap=0.1):
    """A seed-driven blackout schedule (station #215, gate SIM-3): `count`
    blackouts as [(frac, seconds), ...], sorted by frac. Each frac is a share
    of the expected bytes the receiver has been handed (as drop_watcher), drawn
    from [first, last] with at least `min_gap` between two. Seconds are
    `blackout_s`, or a whole number drawn from [blackout_s, blackout_s_max].
    The same arguments always give the same schedule. SIMULATOR only."""
    if count < 1:
        raise ValueError("blackout count must be 1 or more, got %d" % count)
    if blackout_s < 1 or (blackout_s_max is not None and blackout_s_max < blackout_s):
        raise ValueError("blackout seconds: need 1 <= min <= max, got %r..%r" % (blackout_s, blackout_s_max))
    if (count - 1) * min_gap > last - first:
        raise ValueError("%d blackouts %.2f apart do not fit in %.2f..%.2f" % (count, min_gap, first, last))
    # Integer seed only: str/bytes seeding is not the same across Python versions.
    rng = random.Random(215_000_003 * seed + count)
    # Draw in the slack left once the gaps are taken out, then put them back:
    # always succeeds, and every spacing of the gaps is possible.
    slack = (last - first) - (count - 1) * min_gap
    picks = sorted(rng.uniform(0, slack) for _ in range(count))
    fracs = [round(first + x + i * min_gap, 4) for i, x in enumerate(picks)]
    secs = [blackout_s if blackout_s_max is None else rng.randint(blackout_s, blackout_s_max) for _ in fracs]
    return list(zip(fracs, secs))


def blackout_watcher(lab, node, expected, schedule, state):
    """Run a blackout_schedule: black out the channel each time `node` (the
    receiver) has been handed frac*expected bytes by its Mercury, counted from
    when the watcher starts. A blackout never starts while the one before it
    is still running. Each one that fires is appended to state["blackouts"];
    state["blackout_end"] is when the latest one ends (wall clock)."""
    base = lab.proxies[node]["data"].counters()["down"]
    state.setdefault("blackouts", [])
    for frac, secs in schedule:
        target = base + int(expected * frac)
        while not state.get("done"):
            now = lab.proxies[node]["data"].counters()["down"]
            if now >= target and time.time() >= state.get("blackout_end", 0):
                t = time.time()
                reply = lab.sim_cmd("blackout all %d" % secs)
                state["blackouts"].append({"at": frac, "blackout_s": secs, "rx_bytes": now - base,
                                           "wall": t, "reply": reply})
                state["blackout_end"] = t + secs
                break
            time.sleep(0.05)
        if state.get("done"):
            return


def profile_schedule(spec, start):
    """Parse `--profile-change` (station #216, gate SIM-4): "poor@0.3,good@0.7"
    is [(0.3, "poor"), (0.7, "good")]: switch to `poor` once the receiver has
    been handed 30% of the expected bytes, back to `good` at 70%. Shares must
    rise strictly inside (0, 1), names must be in PROFILES, and each change
    must differ from the profile before it (`start` for the first)."""
    out, prev, last = [], start, 0.0
    for part in [x.strip() for x in spec.split(",") if x.strip()]:
        name, sep, frac = part.partition("@")
        if not sep:
            raise ValueError("profile change %r: want PROFILE@SHARE, e.g. poor@0.3" % part)
        if name not in PROFILES:
            raise ValueError("profile change %r: unknown profile %r (have %s)"
                             % (part, name, ", ".join(sorted(PROFILES))))
        try:
            f = float(frac)
        except ValueError:
            raise ValueError("profile change %r: share %r is not a number" % (part, frac))
        if round(f, 4) != f:
            # the run id spells each share in percent to 2 decimals (#517 review)
            raise ValueError("profile change %r: give the share to at most 4 decimals" % part)
        if not (last < f < 1.0):
            raise ValueError("profile change %r: shares must rise strictly between 0 and 1" % part)
        if name == prev:
            raise ValueError("profile change %r: already %s by then" % (part, name))
        out.append((f, name))
        prev, last = name, f
    if not out:
        raise ValueError("--profile-change is empty")
    return out


def profile_watcher(lab, node, expected, schedule, state):
    """Run a profile_schedule as blackout_watcher runs a blackout schedule:
    change every link's profile each time `node` (the receiver) has been
    handed frac*expected bytes, counted from when the watcher starts. Each
    change made is appended to state["profile_changes"]."""
    base = lab.proxies[node]["data"].counters()["down"]
    state.setdefault("profile_changes", [])
    for frac, name in schedule:
        target = base + int(expected * frac)
        while not state.get("done"):
            now = lab.proxies[node]["data"].counters()["down"]
            if now >= target:
                reply = lab.set_profile(name)
                state["profile_changes"].append({"at": frac, "profile": name, "rx_bytes": now - base,
                                                 "wall": time.time(), "reply": reply})
                break
            time.sleep(0.05)
        if state.get("done"):
            return


def keyed_intervals(run_dir, end_block):
    """{node: [(on_block, off_block), ...]} from the sim's keying log. A
    station still keyed at the end is closed at end_block."""
    out, on = {}, {}
    try:
        lines = open(os.path.join(run_dir, "keying.log")).read().split("\n")
    except OSError:
        return out
    for ln in lines:
        p = ln.split()
        if len(p) != 3:
            continue
        k, n, ev = int(p[0]), p[1], p[2]
        if ev == "on":
            on[n] = k
        elif n in on:
            out.setdefault(n, []).append((on.pop(n), k))
    for n, k in on.items():
        out.setdefault(n, []).append((k, end_block))
    return out


def keyed_blocks_within(intervals, spans):
    """Blocks of `intervals` (one station's keyed intervals) that fall inside
    the union of `spans` ([b0, b1) block ranges)."""
    merged = []
    for b0, b1 in sorted(spans):
        if merged and b0 <= merged[-1][1]:
            merged[-1][1] = max(merged[-1][1], b1)
        else:
            merged.append([b0, b1])
    total = 0
    for k0, k1 in intervals:
        for b0, b1 in merged:
            total += max(0, min(k1, b1) - max(k0, b0))
    return total
