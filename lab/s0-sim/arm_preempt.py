#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""S0 preempt arm: the radio claim (#688) ends a session mid-`items` (station #690).

    arm_preempt.py --ocp-bin BIN --profile P --seed S --out FILE
                   [--max-version 0.2|0.3] [--preempt-at SECONDS] [--item-kb N]
    arm_preempt.py --table RESULTS_DIR     (the README table, per level)

Two `oceanmail-ocp station` processes in lab mode (OCEANMAIL_LAB_MODE=1),
one per simulated Mercury: n0 (the caller) has one mail item queued for n1
(the answering Station). When the item is moving, the arm fires the #688 lab
hook on the caller: SIGUSR1 sets the radio claim. The caller ends the session
`Preempted` with drain 0 and ends the link: `ABORT` since #852 (a second
`ABORT` if Mercury stays silent), `DISCONNECT` before it. When its Mercury reports
DISCONNECTED the arm releases the claim (SIGUSR2); the caller calls again on
its next poll, and n1 resumes the item from the partial it stored.

--preempt-at SECONDS counts from the moment n1 first holds a stored partial
of the item (item bytes are arriving), so the claim always lands while the
item is in flight. The phase the caller names in its `preempted` log line
is reported, not assumed: a caller is in `items` only while it writes the
item to Mercury, which takes the whole item into its ARQ buffer at once
(up to 128 KiB), so a mid-transfer claim finds the caller in `custody`.

One JSON file per run goes to --out, schema oceanmail-s0-preempt-1:

  end                       `Preempted` when the caller logged the preempt
                            line, else `not preempted`
  phase                     the phase the caller named
  mercury_buffer_at_claim   the caller Mercury's last BUFFER before the claim
                            (bytes it still holds to send)
  hangup_commands           the caller's link-ending commands after the
                            claim, in order: DISCONNECT or ABORT (#852)
  claim_to_disconnect_cmd_s SIGUSR1 to the first of them
  claim_to_disconnected_s   SIGUSR1 to the caller Mercury's DISCONNECTED
                            line, wall clock (the sim is paced to it), and
                            claim_to_disconnected_virtual_s in sim time
  stored_offset_at_claim    n1's partial when the claim was set
  delivered_by_preempted_session  n1's hand-offs before the caller dials
                            again; stored_offset_at_next_call the partial left
  resume                    how the next session got the item: handed off
                            already, from a stored offset, or from 0. The
                            offset is the one the next session's first ITEM
                            for the item carried on the air (n1's data capture,
                            arm_c4.resume_points), not the partial on disk;
                            resume_offset is that offset, resume_points the
                            capture's detail
  answered_sessions         n1's summary of each session it answered
  deliveries                times n1 handed the item to sendmail (1 wanted)
  negotiated_version        the OCP version the sessions spoke

Runs with late_blocks > 0 are flagged `discard` (SIM-5): the sim fell behind
real time, so their times are not evidence. The station mail path takes no
link keys (`station` refuses --lab-keys, #381), so with --max-version 0.3
it offers 0.3 and the sessions speak 0.2; the row says which was spoken.

evidence_level=SIMULATOR. Nothing here is on-air evidence.
"""
import argparse
import base64
import glob
import json
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import arm_c4  # noqa: E402  (resume_points)
import s0lib  # noqa: E402

SCHEMA = "oceanmail-s0-preempt-1"
CALLER, ANSWER = "n0", "n1"  # station peer names are lower case
HANGUP = ("DISCONNECT", "ABORT")  # the caller's link-ending commands (#852 sends ABORT)
SENDMAIL = """#!/bin/sh
# S0 preempt arm: record each hand-off to Postfix instead of mailing it.
d="$(dirname "$0")/delivered"
mkdir -p "$d"
f="$(mktemp "$d/m.XXXXXX")"
cat > "$f"
exit 0
"""
PREEMPT_RE = re.compile(r"call (\S+): preempted by the scheduler in phase (\S+) \(emergency\)")
# n1's one summary line per answered session (`ocp-rs recv`)
RECV_RE = re.compile(r"\[ocp-rs recv [^]]*\] .*? version Some\(\((\d), (\d)\)\) offer=(\d+) want=(\d+) "
                     r"declined=\d+ custody=(\d+) .*? end: (.*?) timeline:")


def mail_item(kb, seed):
    rng = random.Random("preempt-%d" % seed)
    body = base64.encodebytes(bytes(rng.getrandbits(8) for _ in range(kb * 1024 * 3 // 4))).decode()
    return ("OCEANMAIL-MAIL 1\nfrom a@n0.test\nrcpt b@n1.test\n\n" + body).encode()


def spool(run_dir, me, peer, sendmail):
    root = os.path.join(run_dir, "ocp-" + me)
    for sub in ("out/" + peer, "in", "state"):
        os.makedirs(os.path.join(root, sub), exist_ok=True)
    with open(sendmail, "w") as f:
        f.write(SENDMAIL)
    os.chmod(sendmail, 0o755)
    return root


def station(a, lab, me, root, sendmail, poll_s):
    env = dict(os.environ, OCEANMAIL_LAB_MODE="1")
    env.pop("OCEANMAIL_TNC_HOST", None)
    log = open(os.path.join(root, "station.log"), "w")
    return subprocess.Popen(
        [a.ocp_bin, "station", "--spool", root, "--mycall", me, "--tnc-port", str(lab.ports[me]["tnc"]),
         "--poll-s", str(poll_s), "--pull-s", "0", "--stop-grace-s", "2", "--connect-attempts", "1",
         "--max-version", a.max_version, "--sendmail", sendmail, "--accept-rcpt-domains", "*"],
        env=env, stdout=subprocess.DEVNULL, stderr=log, start_new_session=True)


def read(path):
    try:
        with open(path, errors="replace") as f:
            return f.read()
    except OSError:
        return ""


def partial_size(root):
    sizes = [os.path.getsize(p) for p in glob.glob(os.path.join(root, "in", "*.part"))]
    return max(sizes) if sizes else 0


def wait_for(pred, timeout, step=0.1):
    end = time.time() + timeout
    while time.time() < end:
        v = pred()
        if v:
            return v
        time.sleep(step)
    return None


def ctl_lines(lab, node, since, direction, prefix):
    return [w for (w, d, line) in list(lab.proxies[node]["ctl"].lines)
            if w >= since and d == direction and line.startswith(prefix)]


def hangups(lab, node, since):
    """(time, command) of each link-ending command `node` sent to its
    Mercury from `since` on: exactly DISCONNECT or ABORT."""
    return [(w, line) for (w, d, line) in list(lab.proxies[node]["ctl"].lines)
            if w >= since and d == "up" and line in HANGUP]


def classify_resume(result, rp):
    """(resume, resume_offset) for a run: `rp` is arm_c4.resume_points of
    n1's captured sessions. A resume counts only when a session sent the
    item's first ITEM from an offset above 0 that n1 held (on the air), not
    just because a partial was on disk when the next call began."""
    if result.get("delivered_by_preempted_session"):
        return "not needed: the preempted session got the item handed off", None
    mids = rp.get("mid_item_resumes") or []
    if mids:
        return "from stored offset %d" % mids[0]["offset"], mids[0]["offset"]
    if rp.get("parse_errors"):
        return "not established: %d capture(s) did not parse" % rp["parse_errors"], None
    if result.get("stored_offset_at_next_call"):
        return "from 0: the stored partial of %d bytes was not used" % result["stored_offset_at_next_call"], 0
    return "from 0: no partial stored", 0


def run(a):
    run_id = "preempt-%s-v%s-at%g-s%d" % (a.profile, a.max_version, a.preempt_at, a.seed)
    run_dir = os.path.join("/tmp/s0runs", run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    result = {"schema": SCHEMA, "evidence_level": "SIMULATOR", "not_on_air": True, "scenario": "preempt",
              "run_id": run_id, "profile": a.profile, "seed": a.seed, "max_version": a.max_version,
              "preempt_at_s": a.preempt_at, "item_kb": a.item_kb, "implementation": "rust-station",
              "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1]}}
    sm = {n: os.path.join(run_dir, "sendmail-" + n) for n in (CALLER, ANSWER)}
    croot = spool(run_dir, CALLER, ANSWER, sm[CALLER])
    aroot = spool(run_dir, ANSWER, CALLER, sm[ANSWER])
    item = mail_item(a.item_kb, a.seed)
    result["item_bytes"] = len(item)
    lab = s0lib.Lab(run_dir, [CALLER, ANSWER], [(CALLER, ANSWER)], a.profile, seed=1000 * a.seed + 69,
                    slot=a.slot, capture_data=True)
    procs = {}
    try:
        lab.start()
        procs[ANSWER] = station(a, lab, ANSWER, aroot, sm[ANSWER], 3600)
        procs[CALLER] = station(a, lab, CALLER, croot, sm[CALLER], a.poll_s)
        clog, alog = os.path.join(croot, "station.log"), os.path.join(aroot, "station.log")
        if not wait_for(lambda: "effective config" in read(alog) and "effective config" in read(clog), 60):
            raise RuntimeError("stations did not start (see %s)" % run_dir)
        # Queue the item only now: the first call starts on the next poll.
        tmp = os.path.join(croot, "out", ANSWER, ".m1.tmp")
        with open(tmp, "wb") as f:
            f.write(item)
        os.rename(tmp, os.path.join(croot, "out", ANSWER, "m1"))
        snap0 = lab.snapshot()
        t_queue = time.time()
        if not wait_for(lambda: partial_size(aroot) > 0, a.session_timeout_s, 0.05):
            raise RuntimeError("no ITEM chunk stored within %d s (see %s)" % (a.session_timeout_s, run_dir))
        t_first = time.time()
        result["queue_to_first_chunk_s"] = round(t_first - t_queue, 2)
        time.sleep(max(0.0, t_first + a.preempt_at - time.time()))
        done_before = not glob.glob(os.path.join(croot, "out", ANSWER, "m1"))
        st_claim = lab.stats()
        result["stored_offset_at_claim"] = partial_size(aroot)
        t_claim = time.time()
        os.kill(procs[CALLER].pid, signal.SIGUSR1)
        bufs = [line for (w, d, line) in list(lab.proxies[CALLER]["ctl"].lines)
                if w < t_claim and d == "down" and line.startswith("BUFFER ")]
        result["mercury_buffer_at_claim"] = int(bufs[-1].split()[1]) if bufs else None
        result["item_done_before_claim"] = done_before
        w = wait_for(lambda: ctl_lines(lab, CALLER, t_claim, "down", "DISCONNECTED"), a.disconnect_timeout_s, 0.02)
        st_disc = lab.stats()
        cmd = hangups(lab, CALLER, t_claim)
        result["hangup_commands"] = [c for (_, c) in cmd]
        result["claim_to_disconnect_cmd_s"] = round(cmd[0][0] - t_claim, 2) if cmd else None
        result["claim_to_disconnected_s"] = round(w[0] - t_claim, 2) if w else None
        result["claim_to_disconnected_virtual_s"] = (round(st_disc["virtual_s"] - st_claim["virtual_s"], 2)
                                                     if w else None)
        result["stored_offset_at_disconnected"] = partial_size(aroot)
        result["delivered_before_disconnected"] = len(glob.glob(os.path.join(run_dir, "delivered", "*")))
        os.kill(procs[CALLER].pid, signal.SIGUSR2)
        t_release = time.time()
        # What the preempted session got across: n1's hand-offs before the
        # caller dials again.
        wait_for(lambda: ctl_lines(lab, CALLER, t_release, "up", "CONNECT "), a.poll_s + 30, 0.05)
        result["delivered_by_preempted_session"] = len(glob.glob(os.path.join(run_dir, "delivered", "*")))
        result["stored_offset_at_next_call"] = partial_size(aroot)
        m = wait_for(lambda: PREEMPT_RE.search(read(clog)), 10)
        result["end"] = "Preempted" if m else "not preempted"
        result["phase"] = m.group(2) if m else None
        # The next call: the item must arrive whole, handed off once.
        got = wait_for(lambda: not os.path.exists(os.path.join(croot, "out", ANSWER, "m1"))
                       and glob.glob(os.path.join(run_dir, "delivered", "*")),
                       a.session_timeout_s, 0.2)
        result["release_to_custody_s"] = round(time.time() - t_release, 2) if got else None
        lab.wait_quiet(4, 120)
        time.sleep(2)
        delivered = glob.glob(os.path.join(run_dir, "delivered", "*"))
        body = item.split(b"\n\n", 1)[1]
        same = []
        for path in delivered:
            with open(path, "rb") as f:
                if f.read().endswith(body):
                    same.append(path)
        result["deliveries"] = len(same)
        result["deliveries_other"] = len(delivered) - len(same)
        result["custody"] = not os.path.exists(os.path.join(croot, "out", ANSWER, "m1"))
        atext, ctext = read(alog), read(clog)
        sessions = [{"version": "%s.%s" % m[:2], "offer": int(m[2]), "want": int(m[3]), "custody": int(m[4]),
                     "end": m[5]} for m in RECV_RE.findall(atext)]
        result["answered_sessions"] = sessions
        vers = sorted({x["version"] for x in sessions})
        result["negotiated_version"] = vers[-1] if vers else None
        # OCP-2 resume: when the preempted session left a partial, the next
        # session must WANT the item and n0 send it on from that offset. The
        # captures are whole once the sessions have ended (wait_quiet above).
        rp = arm_c4.resume_points(lab.proxies[ANSWER]["data"].captures())
        result["resume_points"] = {k: rp[k] for k in ("sessions", "mid_item_resumes", "first_items",
                                                      "parse_errors")}
        result["resume"], result["resume_offset"] = classify_resume(result, rp)
        result["preempted_line_count"] = len(PREEMPT_RE.findall(ctext))
        result["total"] = s0lib.delta(snap0, lab.snapshot(), run_dir)
    finally:
        for p in procs.values():
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        for p in procs.values():
            try:
                p.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(p.pid, signal.SIGKILL)
        try:
            st = lab.stats()
            result["sim_final"] = st
            result["late_blocks"] = st["late_blocks"]
            result["max_late_ms"] = st["max_late_ms"]
        except OSError:
            pass
        lab.stop()
    result["discard"] = bool(result.get("late_blocks"))
    # Mid-transfer: n1 held a partial at the claim (a finished item has
    # none, so 0 is "too late" as well as "too early").
    result["ok"] = (result.get("end") == "Preempted" and result.get("phase") in ("items", "custody")
                    and 0 < result.get("stored_offset_at_claim", 0) < result.get("item_bytes", 0)
                    and not result.get("item_done_before_claim")
                    and result.get("claim_to_disconnected_s") is not None and result.get("custody")
                    and result.get("deliveries") == 1
                    and not str(result.get("resume", "")).startswith(("from 0: the stored", "not established")))
    return result


def table(results_dir):
    """Markdown table of the preempt rows in `results_dir`, per level. Rows
    with late_blocks > 0 are left out and named (SIM-5). Failed rows are
    left out of the times and named, but "Delivered twice" counts every row
    with late_blocks 0, failed or not: a double hand-off fails the run, and
    the column is there to show it."""
    rows, dropped, twice, levels = {}, [], {}, set()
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
        levels.add(r["profile"])
        twice[r["profile"]] = twice.get(r["profile"], 0) + ((r.get("deliveries") or 0) > 1)
        if not r.get("ok"):
            dropped.append(r.get("run_id", path))
            continue
        rows.setdefault(r["profile"], []).append(r)
    out = ["| Level (SIMULATOR) | Runs | Claim to DISCONNECTED, s: min / median / max | "
           "Handed off before the next call | Resumed from a stored offset | Delivered twice (all runs) |",
           "|---|---|---|---|---|---|"]
    order = [p for p in ("good", "moderate", "poor", "tier01") if p in levels] + sorted(levels - {
        "good", "moderate", "poor", "tier01"})
    for prof in order:
        rs = rows.get(prof, [])
        if not rs:
            out.append("| %s | 0 | - | - | - | %d |" % (prof, twice[prof]))
            continue
        t = sorted(r["claim_to_disconnected_s"] for r in rs)
        whole = sum(1 for r in rs if r.get("delivered_by_preempted_session"))
        resumed = sum(1 for r in rs if str(r.get("resume", "")).startswith("from stored offset"))
        out.append("| %s | %d | %.0f / %.0f / %.0f | %d | %d | %d |" % (
            prof, len(rs), t[0], t[len(t) // 2] if len(t) % 2 else (t[len(t) // 2 - 1] + t[len(t) // 2]) / 2,
            t[-1], whole, resumed, twice[prof]))
    if dropped:
        out.append("")
        out.append("Left out (late_blocks > 0, SIM-5, or the run failed): %s." % ", ".join(sorted(dropped)))
    return "\n".join(out)


def main():
    if len(sys.argv) == 3 and sys.argv[1] == "--table":
        print(table(sys.argv[2]))
        return 0
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--ocp-bin", required=True, help="the Rust oceanmail-ocp binary")
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--max-version", default="0.2", choices=["0.2", "0.3"])
    p.add_argument("--preempt-at", type=float, default=5.0,
                   help="seconds after n1 stores its first ITEM chunk")
    p.add_argument("--item-kb", type=int, default=16, help="item body size, KiB of base64 text")
    p.add_argument("--poll-s", type=int, default=5, help="caller station --poll-s")
    p.add_argument("--session-timeout-s", type=int, default=1800)
    p.add_argument("--disconnect-timeout-s", type=int, default=1200)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    # A stopped run must still stop its sim, Mercurys and stations (finally).
    # A second SIGTERM (`timeout` and a process-group kill both send one)
    # must not cut that clean-up short.
    def stop(*_):
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        sys.exit(143)
    signal.signal(signal.SIGTERM, stop)
    if not os.access(a.ocp_bin, os.X_OK):
        raise SystemExit("--ocp-bin must be an executable oceanmail-ocp")
    result = run(a)
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    keys = ("run_id", "end", "phase", "hangup_commands", "claim_to_disconnected_s", "mercury_buffer_at_claim", "resume",
            "deliveries", "negotiated_version", "late_blocks", "ok")
    print(json.dumps({k: result.get(k) for k in keys}))
    return 0 if result["ok"] else 1


if __name__ == "__main__":
    sys.exit(main())
