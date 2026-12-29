#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""S0 broadcast send arm (station #840, slice E4 of #823).

    arm_broadcast.py --ocp-bin BIN --profile P --seed S --out FILE
                     [--item-bytes 2048] [--repairs 10] [--max-passes 3]
    arm_broadcast.py --table RESULTS_DIR

Four Mercury stations on one simulated channel, as ONE2MANY.md: A sends,
and B (LISTEN ON), C (LISTEN OFF) and D (LISTEN ON, MONITOR ON) listen.
Each listener runs `oceanmail-ocp broadcast-listen` on its Mercury's
broadcast port. A runs `oceanmail-ocp broadcast-send` (lab mode): one
CQFRAME, then the item's OCP FEC frames, originals first, then --repairs
repair frames. When the channel is quiet and a listener still lacks the
item, A sends the next pass (`--start-pass`): new repair indices only. At
most --max-passes passes.

One JSON file per run, schema oceanmail-s0-broadcast-1:

  listeners    per listener: rebuilt (bytes equal to the item), the pass
               after which it had the item, `s` from the first pass's start
               to the item written, and whether its Mercury
               reported A's CQFRAME on its control port
  passes       passes sent
  frames_sent  FEC frames sent in all; k and window (W) of the item
  airtime_s    A's airtime in the sim
  late_blocks  > 0 means the sim fell behind real time: discard (SIM-5)
  ok           every listener rebuilt the item, and late_blocks is 0

evidence_level=SIMULATOR. Nothing here is on-air evidence.
"""
import argparse
import glob
import hashlib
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

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
import s0lib  # noqa: E402

SCHEMA = "oceanmail-s0-broadcast-1"
SENDER = "A"
LISTENERS = {"B": ["LISTEN ON"], "C": ["LISTEN OFF"], "D": ["LISTEN ON", "MONITOR ON"]}
CALL = "STA"
# Mercury's broadcast port is its control port + 5 in s0lib's layout.
BC_OFFSET = 5
# DATAC3 frame time (ocp-draft §10.5) plus Mercury's preamble and gaps,
# from the ONE2MANY.md `fec` runs: 30 frames in about 115 s.
FRAME_S = 3.9


def item_bytes(n, seed):
    rng = random.Random("broadcast-%d" % seed)
    return bytes(rng.getrandbits(8) for _ in range(n))


class Ctl:
    """A listener's control connection: its setup commands, and every line
    its Mercury reports, with the time."""

    def __init__(self, port, call, cmds):
        self.s = socket.create_connection(("127.0.0.1", port))
        self.lines = []
        threading.Thread(target=self._read, daemon=True).start()
        for c in ["MYCALL " + call] + cmds:
            self.s.sendall((c + "\r").encode())
            time.sleep(0.1)

    def _read(self):
        buf = b""
        while True:
            try:
                d = self.s.recv(4096)
            except OSError:
                return
            if not d:
                return
            buf += d.replace(b"\n", b"\r")
            while b"\r" in buf:
                line, buf = buf.split(b"\r", 1)
                if line:
                    self.lines.append((time.time(), line.decode(errors="replace")))

    def heard_cq(self, call):
        return any(line.split()[:2] == ["CQFRAME", call] for _, line in self.lines)

    def close(self):
        try:
            self.s.close()
        except OSError:
            pass


def run(a):
    run_id = "broadcast-%s-r%d-s%d" % (a.profile, a.repairs, a.seed)
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    item = item_bytes(a.item_bytes, a.seed)
    item_path = os.path.join(run_dir, "item")
    with open(item_path, "wb") as f:
        f.write(item)
    fp = hashlib.sha256(item).hexdigest()
    nodes = [SENDER] + sorted(LISTENERS)
    lab = s0lib.Lab(run_dir, nodes, [(SENDER, n) for n in sorted(LISTENERS)], a.profile,
                    seed=1000 * a.seed + 840, slot=a.slot)
    result = {"schema": SCHEMA, "evidence_level": "SIMULATOR", "not_on_air": True, "scenario": "broadcast",
              "run_id": run_id, "profile": a.profile, "seed": a.seed, "item_bytes": len(item),
              "repairs_per_pass": a.repairs, "max_passes": a.max_passes, "implementation": "rust",
              "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1]}}
    env = dict(os.environ, OCEANMAIL_LAB_MODE="1")
    procs, ctls = {}, {}
    try:
        lab.start()
        for n, cmds in LISTENERS.items():
            ctls[n] = Ctl(lab.ports[n]["mercury"], "ST" + n, cmds)
            out = os.path.join(run_dir, "rx-" + n)
            procs[n] = subprocess.Popen(
                [a.ocp_bin, "broadcast-listen", "--bc-port", str(lab.ports[n]["mercury"] + BC_OFFSET),
                 "--out", out, "--items", "1"],
                stdout=subprocess.DEVNULL, stderr=open(os.path.join(run_dir, "listen-%s.log" % n), "w"),
                start_new_session=True)
        time.sleep(3)
        a0 = lab.stats()["airtime_s"][SENDER]
        t0 = time.time()
        done = {}
        passes = 0
        k = None
        while passes < a.max_passes and len(done) < len(LISTENERS):
            frames = (k or 0) + a.repairs if passes == 0 else a.repairs
            gap = (frames if k else 40) * FRAME_S + 10
            log = open(os.path.join(run_dir, "send-%d.log" % passes), "w")
            subprocess.run(
                [a.ocp_bin, "broadcast-send", "--tnc-port", str(lab.ports[SENDER]["mercury"]),
                 "--bc-port", str(lab.ports[SENDER]["mercury"] + BC_OFFSET), "--mycall", CALL,
                 "--item", item_path, "--shard", str(a.shard), "--repairs", str(a.repairs),
                 "--passes", "1", "--start-pass", str(passes), "--pass-gap-s", "%.0f" % gap],
                env=env, stdout=subprocess.DEVNULL, stderr=log, check=True, timeout=gap + 60)
            log.close()
            text = open(log.name).read()
            if k is None:
                for word in text.split():
                    if word.startswith("K="):
                        k = int(word[2:])
                    if word.startswith("W="):
                        result["window"] = int(word[2:])
                result["k"] = k
            passes += 1
            lab.wait_quiet(6, 600)
            for n in LISTENERS:
                got = glob.glob(os.path.join(run_dir, "rx-" + n, fp[:32]))
                if n not in done and got:
                    # When the listener wrote the item: from the first pass's start.
                    done[n] = {"pass": passes, "s": round(os.path.getmtime(got[0]) - t0, 1)}
        result["passes"] = passes
        result["frames_sent"] = (k or 0) + passes * a.repairs
        result["airtime_s"] = round(lab.stats()["airtime_s"][SENDER] - a0, 1)
        result["listeners"] = {}
        for n in sorted(LISTENERS):
            got = glob.glob(os.path.join(run_dir, "rx-" + n, "*"))
            same = False
            if got:
                with open(got[0], "rb") as f:
                    same = f.read() == item
            result["listeners"][n] = {"state": " + ".join(LISTENERS[n]), "rebuilt": same,
                                      "after_pass": done.get(n, {}).get("pass"),
                                      "s": done.get(n, {}).get("s"),
                                      "heard_cq": ctls[n].heard_cq(CALL)}
    finally:
        for p in procs.values():
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        for c in ctls.values():
            c.close()
        try:
            st = lab.stats()
            result["late_blocks"] = st["late_blocks"]
            result["max_late_ms"] = st["max_late_ms"]
        except OSError:
            pass
        lab.stop()
    result["discard"] = bool(result.get("late_blocks"))
    result["ok"] = (not result["discard"] and bool(result.get("listeners"))
                    and all(v["rebuilt"] for v in result["listeners"].values()))
    return result


def table(results_dir):
    """Markdown table per level from the rows in `results_dir`; rows with
    late_blocks > 0 are left out and named (SIM-5)."""
    rows, dropped = {}, []
    for path in sorted(glob.glob(os.path.join(results_dir, "*.json"))):
        try:
            with open(path) as f:
                r = json.load(f)
        except (OSError, ValueError):
            continue
        if not isinstance(r, dict) or r.get("schema") != SCHEMA:
            continue
        if r.get("late_blocks"):
            dropped.append(r.get("run_id", path))
            continue
        rows.setdefault(r["profile"], []).append(r)
    out = ["| Level (SIMULATOR) | Runs | Listeners that rebuilt it | After pass 1 / 2 / 3+ | "
           "CQFRAME heard | A's airtime, s: min / max |", "|---|---|---|---|---|---|"]
    known = ("good", "moderate", "poor", "tier01")
    for prof in [p for p in known if p in rows] + sorted(set(rows) - set(known)):
        rs = rows[prof]
        ls = [v for r in rs for v in r["listeners"].values()]
        by = [sum(1 for v in ls if v["rebuilt"] and v["after_pass"] == 1),
              sum(1 for v in ls if v["rebuilt"] and v["after_pass"] == 2),
              sum(1 for v in ls if v["rebuilt"] and (v["after_pass"] or 0) >= 3)]
        air = sorted(r["airtime_s"] for r in rs)
        out.append("| %s | %d | %d of %d | %d / %d / %d | %d of %d | %.0f / %.0f |" % (
            prof, len(rs), sum(v["rebuilt"] for v in ls), len(ls), by[0], by[1], by[2],
            sum(v["heard_cq"] for v in ls), len(ls), air[0], air[-1]))
    if dropped:
        out.append("")
        out.append("Left out (late_blocks > 0, SIM-5): %s." % ", ".join(sorted(dropped)))
    return "\n".join(out)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--table":
        print(table(sys.argv[2]))
        return 0
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--ocp-bin", required=True)
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--item-bytes", type=int, default=2048)
    p.add_argument("--shard", type=int, default=104, help="T: 104 fills a DATAC3 broadcast message")
    p.add_argument("--repairs", type=int, default=10, help="repair frames per pass")
    p.add_argument("--max-passes", type=int, default=3)
    p.add_argument("--out", required=True)
    a = p.parse_args()

    def stop(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        sys.exit(143)
    signal.signal(signal.SIGTERM, stop)
    result = run(a)
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1, sort_keys=True)
    print(json.dumps({k: result.get(k) for k in ("run_id", "passes", "frames_sent", "airtime_s",
                                                  "late_blocks", "ok")}))
    print(json.dumps(result.get("listeners")))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
