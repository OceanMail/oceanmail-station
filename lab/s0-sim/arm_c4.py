#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Arm C4: the OCP 0.1 prototype (ADR-014) in the S0 simulator, one hop or a chain.

Per hop: ocp.py send -> mercury_tnc.py call -> counting proxy -> Mercury
(-x sock) -> s0sim Watterson channel -> Mercury -> mercury_tnc.py listen ->
ocp.py recv -> durable store. A relay that took custody forwards the same
items to the next hop (the harness plays GRID/CONTROL's "next hop" choice).

Objects are the same uuxcomp-like objects M0 sends, so compression is
equal across arms. evidence_level=SIMULATOR; never present as on-air.
"""
import argparse
import hashlib
import json
import lzma
import math
import os
import shutil
import random
import re
import subprocess
import sys
import threading
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import ocp_rx  # noqa: E402
import s0lib   # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))


def fp(data):
    return hashlib.sha256(data).digest()[:16].hex()


# Station #295 (CMP-4): compressed mail items in S0. The envelope addresses
# are fixed lab names; the Station's item reader accepts them (addr_ok).
MAIL_V1_MAGIC = b"OCEANMAIL-MAIL 1"
MAIL_V2_MAGIC = b"OCEANMAIL-MAIL 2"
MAIL_V2_FROM = b"n0@s0.test"
MAIL_V2_RCPT = b"n1@s0.test"


def mail_v2_item(msg):
    """An `OCEANMAIL-MAIL 2` item (station #111) holding `msg`: the version 1
    header, then the message as one xz stream, preset 9|EXTREME with CRC64,
    as `oceanmail-ocp enqueue` writes it (xz_compress). The same bytes for
    the same message, so the fingerprint is fixed before the run starts."""
    head = b"%s\nfrom %s\nrcpt %s\n\n" % (MAIL_V2_MAGIC, MAIL_V2_FROM, MAIL_V2_RCPT)
    return head + lzma.compress(msg, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64,
                                preset=9 | lzma.PRESET_EXTREME)


def mail_v1_item(msg):
    """An `OCEANMAIL-MAIL 1` item holding `msg`: the same header as
    mail_v2_item, then the message as it is. The baseline for CMP-7, v2
    against v1 item bytes on the link (station #567)."""
    head = b"%s\nfrom %s\nrcpt %s\n\n" % (MAIL_V1_MAGIC, MAIL_V2_FROM, MAIL_V2_RCPT)
    return head + msg


def _mail_body(item, magic):
    """The body after a valid item header with version line `magic`, or
    None. Same header rules as the Station's reader (parse_mail_item): exact
    version line, one `from`, at least one `rcpt`, nothing else."""
    head, sep, body = item.partition(b"\n\n")
    lines = head.split(b"\n")
    if not sep or lines[0] != magic:
        return None
    senders = [x for x in lines[1:] if x.startswith(b"from ")]
    rcpts = [x for x in lines[1:] if x.startswith(b"rcpt ")]
    if len(senders) != 1 or not rcpts or len(senders) + len(rcpts) != len(lines) - 1:
        return None
    return body


def mail_v1_message(item):
    """The message in an `OCEANMAIL-MAIL 1` item, or None if the item is not
    one."""
    return _mail_body(item, MAIL_V1_MAGIC)


def mail_v2_message(item):
    """The message in an `OCEANMAIL-MAIL 2` item, or None if the item is not
    one: a valid header (see _mail_body), then one xz stream."""
    body = _mail_body(item, MAIL_V2_MAGIC)
    if body is None:
        return None
    try:
        d = lzma.LZMADecompressor(format=lzma.FORMAT_XZ)
        msg = d.decompress(body)
    except lzma.LZMAError:
        return None
    if not d.eof or d.unused_data:
        return None
    return msg


# --item-format values that are OCP mail items: (make item, read message back)
MAIL_FORMATS = {"mail-v1": (mail_v1_item, mail_v1_message),
                "mail-v2": (mail_v2_item, mail_v2_message)}


def _offer_entries(body):
    """[(fingerprint, size)] from an OFFER body (see ocp_rx._parse_offer)."""
    n, i = ocp_rx._varint(body, 0)
    out = []
    for _ in range(n or 0):
        f = bytes(body[i:i + 16])
        if len(f) != 16:
            raise ValueError("short OFFER")
        size, i = ocp_rx._varint(body, i + 16)
        if size is None:
            raise ValueError("short OFFER")
        i += 2  # band, flags
        out.append((f, size))
    if n is None or i != len(body):
        raise ValueError("malformed OFFER")
    return out


def _cut_item(raw):
    """(ITEM, body so far) for an ITEM frame the capture cut off after its
    index and offset; (None, b"") for any other cut-off frame."""
    if not raw or raw[0] != ocp_rx.ITEM:
        return None, b""
    n, j = ocp_rx._varint(raw, 1)
    if n is None:
        return None, b""
    # Never past the frame's own length: a 0.3 frame may be whole with only
    # its tag cut off (station #556).
    body = raw[j:j + n]
    idx, i = ocp_rx._varint(body, 0)
    off, i = ocp_rx._varint(body, i) if idx is not None else (None, i)
    return (ocp_rx.ITEM, body) if off is not None else (None, b"")


def resume_points(paths):
    """Mid-item resumes, from one receiver's captured sessions in order.

    A mid-item resume is a session whose first ITEM for an item starts at an
    offset above 0 and no further than the bytes the receiver held from
    earlier sessions, while it held fewer bytes than the item's size: the
    link dropped inside that item and the next session went on from an
    offset instead of from 0. The Rust receiver stores ITEM bytes as they
    arrive (ocp/src/session.rs), so the data in an ITEM frame the link cut
    off counts as held too; the resume offset is what it made durable, which
    is never more than that."""
    held = {}  # fingerprint -> bytes held from offset 0 without a gap
    out = {"sessions": 0, "mid_item_resumes": [], "parse_errors": 0,
           "first_items": [], "cut_tail_bytes": []}  # diagnostics, not in cmp4_check
    for p in paths:
        with open(p, "rb") as f:
            data = f.read()
        if not data:
            continue
        out["sessions"] += 1
        fs, tail, info = ocp_rx.split(data)
        if not info["ok"]:
            out["parse_errors"] += 1  # a corrupt capture (station #250)
            continue
        out["cut_tail_bytes"].append(tail)
        if tail:
            fs = fs + [_cut_item(data[len(data) - tail:])]
        offer, seen = [], set()
        for t, body in fs:
            if t is None:
                continue
            try:
                if t == ocp_rx.OFFER:
                    offer = _offer_entries(body)
                elif t == ocp_rx.ITEM:
                    idx, i = ocp_rx._varint(body, 0)
                    off, i = ocp_rx._varint(body, i)
                    if idx is None or off is None or idx >= len(offer):
                        raise ValueError("ITEM outside OFFER")
                    f, size = offer[idx]
                    h = held.get(f, 0)
                    if f not in seen:
                        seen.add(f)
                        out["first_items"].append({"session": out["sessions"], "fp": f.hex()[:8],
                                                   "offset": off, "held": h, "size": size})
                        if 0 < off <= h < size:
                            out["mid_item_resumes"].append(
                                {"fp": f.hex(), "session": out["sessions"], "offset": off, "size": size})
                    if off <= h:
                        held[f] = max(h, off + len(body) - i)
            except ValueError:
                out["parse_errors"] += 1
    return out


# Station #329: the cost of OCP 0.2 PROGRESS (spec §7.3). The Rust binary logs
# one line per session with its PROGRESS counts (src/bin/oceanmail-ocp.rs):
#   send: "... progress_rx=R | ... progress_tx=T rc=..."
#   recv: "... progress_tx=T | ... progress_rx=R end: ..."
PROGRESS = 0x08
_PROGRESS_LINE = {"send": re.compile(r"\[ocp-rs send [^]]*\].* progress_rx=(\d+) .* progress_tx=(\d+) rc="),
                  "recv": re.compile(r"\[ocp-rs recv [^]]*\].* progress_tx=(\d+) \| .* progress_rx=(\d+) end: ")}


def progress_counts(paths, role):
    """(sent, received, sessions): PROGRESS counts summed over the Rust
    session-summary lines of one role ("send" = caller, "recv" = responder)
    in these logs. (None, None, 0) when no such line exists: the Python
    prototype speaks OCP 0.1, which has no PROGRESS, and logs no such line."""
    sent = received = sessions = 0
    for path in paths:
        if not os.path.exists(path):
            continue
        with open(path, errors="replace") as fh:
            for line in fh:
                m = _PROGRESS_LINE[role].search(line)
                if not m:
                    continue
                a, b = int(m.group(1)), int(m.group(2))
                tx, rx = (b, a) if role == "send" else (a, b)
                sent += tx
                received += rx
                sessions += 1
    return (sent, received, sessions) if sessions else (None, None, 0)


# Station #543: session summaries by how far HELLO got. The caller logs
# "<end>: version Some((0, 2)) ..." once it has the responder's HELLO; the
# responder logs "... version Some((0, 2)) offer=..." once it has the caller's
# HELLO, before its own reply is known to have arrived (ocp/src/session.rs
# respond_inner). The caller sends its OFFER with its HELLO, so a responder
# "want@" mark proves nothing about the reply. In 0.2 and later the
# responder marks "items@" only after the caller's WANT arrived, and the
# caller sends WANT only after it has the HELLO reply. 0.1 has no such mark
# (and no PROGRESS), so 0.1 sessions are not counted there (#554 review).
# "version None" ended before HELLO.
_HELLO_DONE = {"send": re.compile(r"\[ocp-rs send [^]]*\].*: version Some\(.* progress_tx=\d+ rc="),
               "recv": re.compile(r"\[ocp-rs recv [^]]*\] peer .* version Some\(.* progress_tx=\d+ \| .* end: ")}
_PAST_WANT = re.compile(r"version Some\(\(0, (?:[2-9]|\d\d+)\)\).* timeline: .*\b(items|custody|return-items|return-custody|bye)@")


def hello_sessions(paths, role):
    """(hello, past_want): how many session summaries of one role ("send" =
    caller, "recv" = responder) in these logs got the peer's HELLO (version
    not None), and, for the responder, how many 0.2+ sessions also got the
    caller's WANT (None for the caller).

    From the Rust binary (station #543): the caller logs one summary per
    session that reached the data link, including one that ended before
    HELLO, and none when the TNC connect failed ("no session (connect
    failed)"). The responder logs one per session the TNC accepted, again
    before HELLO too. A connect one side saw and the other did not leaves a
    summary on one side only, so sessions before HELLO are never compared.

    With every summary present, a caller session with the HELLO reply has a
    responder session that got the caller's HELLO (caller hello <= responder
    hello), and a responder session that got the WANT has a caller session
    with the HELLO reply (responder past_want <= caller hello). A drop
    between those points makes the counts differ legitimately, so only these
    two inequalities are checked. PROGRESS needs HELLO, so a session without
    it never carries PROGRESS."""
    n = past = 0
    for path in paths:
        if not os.path.exists(path):
            continue
        with open(path, errors="replace") as fh:
            for line in fh:
                if _HELLO_DONE[role].search(line):
                    n += 1
                    past += bool(_PAST_WANT.search(line))
    return n, (past if role == "recv" else None)


def progress_frames(paths):
    """{"frames", "bytes", "parse_errors"}: PROGRESS frames in one node's
    captured sessions (what Mercury handed it, see ocp_rx.py) and their bytes
    on the link, type byte and length varint included, and in an OCP 0.3
    session its 16-byte tag (station #126). A frame the capture cut off was
    never delivered and does not count."""
    out = {"frames": 0, "bytes": 0, "parse_errors": 0}
    for path in paths:
        try:
            with open(path, "rb") as fh:
                fr, _, info = ocp_rx.split(fh.read())
        except OSError:
            out["parse_errors"] += 1
            continue
        if not info["ok"]:
            # a corrupt capture (station #250): frames and bytes become unknown
            out["parse_errors"] += 1
            continue
        # PROGRESS never comes before the handshake is done, so in a tagged
        # 0.3 stream every PROGRESS carries a tag.
        tag = ocp_rx.TAG_LEN if info["version_03"] and info["tags"] else 0
        for t, body in fr:
            if t == PROGRESS:
                out["frames"] += 1
                out["bytes"] += 1 + len(_varint_bytes(len(body))) + len(body) + tag
    return out


def _varint_bytes(n):
    b = bytearray()
    while True:
        c = n & 0x7F
        n >>= 7
        b.append(c | (0x80 if n else 0))
        if not n:
            return bytes(b)


def progress_cost(caller_logs, responder_logs, captures, required=("caller", "responder")):
    """The run's PROGRESS cost: what each side sent and received (Rust logs),
    the PROGRESS bytes that reached a node (captures, all nodes), and
    `extra_reverse_turns_max`, an upper bound on the link turnarounds PROGRESS
    cost. Each PROGRESS goes out at most once per interval (300 s default),
    far longer than one Mercury turn, so each can cost at most one turn; one
    that rides with other traffic from its side (CUSTODY, a returned ITEM)
    costs none, which the bound does not subtract. None where unknown.

    `required` names the sides that run the Rust binary and so must log a
    session summary. The bound is unknown (None), not a sum that reads a
    missing side as 0, when a required side logged no summary, or when one
    side received more PROGRESS than the other side's summaries say it sent
    (a summary is missing), or, when both sides are required, when the
    session counts show a missing summary: more caller sessions with the
    HELLO reply than responder sessions with the caller's HELLO, or more
    responder 0.2+ sessions that got the caller's WANT than caller sessions
    with the HELLO reply (station #543, see hello_sessions: catches a missing summary for a
    session whose PROGRESS was all lost). The counts are per run: summed over
    every hop. `missing_summaries`
    lists why (station #135)."""
    c_tx, c_rx, c_n = progress_counts(caller_logs, "send")
    r_tx, r_rx, r_n = progress_counts(responder_logs, "recv")
    missing = [side + ": no session summary" for side, n in (("caller", c_n), ("responder", r_n))
               if side in required and not n]
    if c_rx is not None and r_tx is not None and c_rx > r_tx:
        missing.append("caller received %d PROGRESS, responder summaries sent %d" % (c_rx, r_tx))
    if r_rx is not None and c_tx is not None and r_rx > c_tx:
        missing.append("responder received %d PROGRESS, caller summaries sent %d" % (r_rx, c_tx))
    c_hello = r_hello = r_want = None
    if "caller" in required and "responder" in required:
        c_hello, _ = hello_sessions(caller_logs, "send")
        r_hello, r_want = hello_sessions(responder_logs, "recv")
        if c_n and r_n:   # no summary at all is reported above
            if c_hello > r_hello:
                missing.append("caller logged %d sessions with the HELLO reply, responder %d with "
                               "the caller's HELLO" % (c_hello, r_hello))
            if r_want > c_hello:
                missing.append("responder logged %d sessions with the caller's WANT, caller %d with "
                               "the HELLO reply" % (r_want, c_hello))
    fr = {"frames": 0, "bytes": 0, "parse_errors": 0}
    for paths in captures:
        one = progress_frames(paths)
        for k in fr:
            fr[k] += one[k]
    sent = [x for x in (c_tx, r_tx) if x is not None]
    return {"caller_sent": c_tx, "caller_received": c_rx, "caller_sessions": c_n,
            "responder_sent": r_tx, "responder_received": r_rx, "responder_sessions": r_n,
            "caller_hello_sessions": c_hello, "responder_hello_sessions": r_hello,
            "responder_want_sessions": r_want,
            "frames_on_link": None if fr["parse_errors"] else fr["frames"],
            "bytes_on_link": None if fr["parse_errors"] else fr["bytes"],
            "parse_errors": fr["parse_errors"], "missing_summaries": missing,
            "extra_reverse_turns_max": sum(sent) if sent and not missing else None}


# Station #331 (gate OCP-5): radio turnarounds per session, from the TNC
# control transcripts (s0lib writes tnc-<node>-ctl.log: "<epoch> up|down
# <line>"). Mercury reports its transmit buffer as "BUFFER n"; it rises when
# the local OCP side writes and falls to 0 once the peer has confirmed the
# bytes. A side starts a turn when its BUFFER rises from 0 (or from no
# report). A session's turnarounds are the runs of such starts by the same
# side, in time order, from the caller's CONNECTED to its DISCONNECTED: the
# arrows of ocp-draft section 4 / 7.2 (five for a whole 0.1 or 0.2 session).
# This counts OCP's turns, not every key-up: Mercury's own ARQ turns inside
# one write are not turns here. A side that writes again before its buffer
# has drained (for example while Mercury lets the other side's PROGRESS
# through) starts no new turn, and a write that Mercury takes and confirms
# between two BUFFER reports is not seen, so the count can only be low.
_CTL_LINE = re.compile(r"^(\d+(?:\.\d+)?) (up|down) (.*)$")
_TNC_CONNECTED = re.compile(r"^\[ocp tnc (\d\d):(\d\d):(\d\d(?:\.\d+)?)\] CONNECTED ")
_SEND_LINE = re.compile(r"\[ocp-rs send [^]]*\] (.*?): version (None|Some\(\((\d+), (\d+)\)\)) .*"
                        r" progress_rx=(\d+) .* progress_tx=(\d+) rc=")
_RECV_LINE = re.compile(r"\[ocp-rs recv [^]]*\] peer .* progress_tx=(\d+) \|")
_TIMELINE = re.compile(r" timeline: (.*)$")
_MARK = re.compile(r"(\S+)@(\d+(?:\.\d+)?)s")
TURNAROUND_LIMIT = 5
# Station #646: a PROGRESS send (a "progress@" timeline mark, seconds after
# the side's TNC CONNECTED line, 0.1 s steps) starts the turn of the BUFFER
# rise that follows it within PROGRESS_RISE_S. PROGRESS_SLACK_S covers the
# mark's rounding and the gap between the CONNECTED line and session start.
PROGRESS_RISE_S = 2.0
PROGRESS_SLACK_S = 0.5


def _ctl_events(path):
    """[(epoch, "up"|"down", line)] from one tnc-<node>-ctl.log."""
    out = []
    if not os.path.exists(path):
        return out
    with open(path, errors="replace") as f:
        for ln in f:
            m = _CTL_LINE.match(ln.rstrip("\n"))
            if m:
                out.append((float(m.group(1)), m.group(2), m.group(3).strip()))
    return out


def _timeline(line):
    """[(mark, seconds after session start)] from a session-summary line."""
    m = _TIMELINE.search(line)
    return [(k, float(x)) for k, x in _MARK.findall(m.group(1))] if m else []


def _buffer_before(events, t):
    """This side's last BUFFER value reported before epoch t, None when
    there is none since its last CONNECTED or DISCONNECTED."""
    v = None
    for e, d, ln in events:
        if e >= t:
            break
        if d != "down":
            continue
        if ln.startswith("CONNECTED") or ln == "DISCONNECTED":
            v = None
        elif ln.startswith("BUFFER "):
            try:
                v = int(ln.split()[1])
            except (IndexError, ValueError):
                continue
    return v


# Station #676: with added delay Mercury reports "BUFFER 1" and "BUFFER 0" in
# the same millisecond with no OCP write behind it: no OCP frame is shorter
# than 2 bytes (type and length), and the peer's capture parses with no
# stray byte. Such a blip, a rise below MIN_OCP_FRAME back to 0 at most
# BLIP_MS logged milliseconds later, starts no turn. s0lib stamps each line
# with its own time.time() to 1 ms, so the two lines of one blip are 0 or
# 1 ms apart (#676 CI: 155 at 0 ms, 6 at 1 ms, none further). The gap is
# rounded to whole milliseconds, so the rule does not depend on the
# epoch's float error (#685 review).
MIN_OCP_FRAME = 2
BLIP_MS = 1


def _buffer_reports(events):
    """[(epoch, value or None)] of this side's "down" BUFFER reports, None
    at a CONNECTED or DISCONNECTED (no report since)."""
    out = []
    for t, d, ln in events:
        if d != "down":
            continue
        if ln.startswith("CONNECTED") or ln == "DISCONNECTED":
            out.append((t, None))
        elif ln.startswith("BUFFER "):
            try:
                out.append((t, int(ln.split()[1])))
            except (IndexError, ValueError):
                continue
    return out


def _turn_starts(events, blips=False):
    """Epochs at which this side's BUFFER rose from 0 (or from no report).
    A blip (see MIN_OCP_FRAME) is left out unless `blips`."""
    starts, prev = [], None
    rep = _buffer_reports(events)
    for i, (t, v) in enumerate(rep):
        if v is None:
            prev = None
            continue
        if v > 0 and not prev:
            nxt = rep[i + 1] if i + 1 < len(rep) else None
            if not blips and v < MIN_OCP_FRAME and nxt and nxt[1] == 0 and round((nxt[0] - t) * 1000) <= BLIP_MS:
                continue    # prev stays 0: the next rise is a start
            starts.append(t)
        prev = v
    return starts


def _runs(starts, start, end):
    """[(epoch, side)] run starts in [start, end] of time-ordered starts."""
    out, last = [], None
    for t, side in starts:
        if start <= t <= end and side != last:
            out.append((t, side))
            last = side
    return out


def _caller_windows(events):
    """[(connected_epoch, end_epoch, caller_sent_disconnect)] for the calls
    this node placed: an "up CONNECT" followed by "down CONNECTED", up to the
    next "down DISCONNECTED" (or the transcript's end)."""
    out, calling, start, bye = [], False, None, False
    for t, d, ln in events:
        if d == "up" and ln.startswith("CONNECT "):
            calling, start, bye = True, None, False
        elif d == "down" and ln.startswith("CONNECTED") and calling:
            start = t
        elif d == "up" and ln == "DISCONNECT" and start is not None:
            bye = True
        elif d == "down" and ln == "DISCONNECTED" and calling:
            if start is not None:
                out.append((start, t, bye))
            calling, start = False, None
    if calling and start is not None:
        out.append((start, events[-1][0] if events else start, bye))
    return out


def _caller_sessions(sender_logs):
    """[(seconds_of_day_utc, end, version, progress_frames, progress_received,
    progress_sent, timeline)] per Rust caller session, from the sender logs:
    the time of its TNC CONNECTED line and its session-summary line. A
    Python caller logs neither."""
    out = []
    for p in sender_logs:
        if not os.path.exists(p):
            continue
        sod = None
        with open(p, errors="replace") as f:
            for ln in f:
                m = _TNC_CONNECTED.search(ln)
                if m:
                    sod = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + float(m.group(3))
                    continue
                m = _SEND_LINE.search(ln)
                if m and sod is not None:
                    ver = "%s.%s" % (m.group(3), m.group(4)) if m.group(3) else None
                    rx, tx = int(m.group(5)), int(m.group(6))
                    out.append((sod, m.group(1), ver, rx + tx, rx, tx, _timeline(ln)))
                    sod = None
    return out


def _responder_sessions(listener_logs):
    """[(seconds_of_day_utc, progress_sent, timeline)] per Rust responder
    session (station #646), from its listener logs: the time of its TNC
    CONNECTED line and its session-summary line."""
    out = []
    for p in listener_logs:
        if not os.path.exists(p):
            continue
        sod = None
        with open(p, errors="replace") as f:
            for ln in f:
                m = _TNC_CONNECTED.search(ln)
                if m:
                    sod = int(m.group(1)) * 3600 + int(m.group(2)) * 60 + float(m.group(3))
                    continue
                m = _RECV_LINE.search(ln)
                if m and sod is not None:
                    out.append((sod, int(m.group(1)), _timeline(ln)))
                    sod = None
    return out


def _progress_turns(start, end, runs, sends, events, starts):
    """Station #646: the turn each PROGRESS send went out in. `runs` are the
    session's [(epoch, side)] run starts, `sends` its [(epoch, side,
    later_marks)] PROGRESS sends (`later_marks`: that side's other timeline
    marks after the send, as epochs), `events` and `starts` each side's
    control-transcript events and BUFFER rises.

    A send is in the turn of its side's BUFFER rise from 0 within
    PROGRESS_RISE_S after it. It opens that turn (`own_turn`) when the rise
    starts a new run. A send while its side's buffer still holds bytes goes
    in that side's current turn. Otherwise no turn is found (`turn` None).
    An opened turn is `progress_only` when the side enters no other phase
    from the send until the next run starts (or the call ends): while it
    receives ITEMs a side writes nothing but PROGRESS (ocp session.rs
    receive_items), so such a turn carries PROGRESS and nothing else. A
    phase entered within PROGRESS_SLACK_S of the next run's start may fall
    on either side of it: `progress_only` is then None (not decided)."""
    out = []
    for p, side, later in sends:
        lo = p - PROGRESS_SLACK_S
        rise = next((t for t in starts[side] if lo <= t <= p + PROGRESS_RISE_S and start <= t <= end), None)
        k = None
        if rise is not None:
            k = max(i for i, (t, _) in enumerate(runs) if t <= rise)
        elif (_buffer_before(events[side], lo) or 0) > 0:
            k = max((i for i, (t, sd) in enumerate(runs) if t <= p + PROGRESS_SLACK_S and sd == side),
                    default=None)
        own = rise is not None and k is not None and runs[k] == (rise, side)
        nxt = runs[k + 1][0] if k is not None and k + 1 < len(runs) else end
        only = own and not any(p <= m < nxt - PROGRESS_SLACK_S for m in later)
        if only and any(abs(m - nxt) < PROGRESS_SLACK_S for m in later):
            # a phase entered within the slack of the next run's start may
            # be inside this turn or after it: undecided (#655 review)
            only = None
        out.append({"at": round(p - start, 1), "side": side, "turn": None if k is None else k + 1,
                    "own_turn": own, "progress_only": only})
    return out


def _sends(timeline, side, epoch):
    """[(epoch, side, later_marks)] for each PROGRESS mark on one side's
    timeline; `later_marks` are the epochs of its other marks after it."""
    out = []
    for i, (k, x) in enumerate(timeline):
        if k == "progress":
            out.append((epoch(x), side, [epoch(y) for kk, y in timeline[i + 1:] if kk != "progress"]))
    return out


def _runs_without(runs, drop):
    """How many runs are left when the runs numbered (from 0) in `drop` are
    taken out and the same side's runs on either side of them join."""
    out, last = 0, None
    for i, (_, side) in enumerate(runs):
        if i in drop or side == last:
            continue
        out += 1
        last = side
    return out


def _connected_windows(events):
    """[(connected_epoch, end_epoch)] for every session in one transcript,
    placed or answered: "down CONNECTED" up to "down DISCONNECTED" (or the
    transcript's end)."""
    out, start = [], None
    for t, d, ln in events:
        if d != "down":
            continue
        if ln.startswith("CONNECTED"):
            start = t
        elif ln == "DISCONNECTED" and start is not None:
            out.append((start, t))
            start = None
    if start is not None:
        out.append((start, events[-1][0]))
    return out


# The session-summary lines (src/bin/oceanmail-ocp.rs): the caller's starts
# with its end, the responder's ends with "end: <end> timeline:".
_GUARD = {"caller": re.compile(r"\[ocp-rs send [^]]*\] guard timeout in phase "),
          "responder": re.compile(r"\[ocp-rs recv [^]]*\] peer .* end: guard timeout in phase ")}


# Station #715: the own TX time a Rust session reported (OCP Q81, from
# Mercury's PTT lines), on its send or recv summary line. "none": that TNC
# sent no PTT line on the connection.
_TX_LINE = re.compile(r"\[ocp-rs (send|recv) [^]]*\] .* tx_ms=(\d+|none) ptt_keydowns=(\d+)")
TX_CHECK_LIMIT_PCT = 2.0


def reported_tx(paths):
    """[{"role", "tx_ms", "ptt_keydowns"}] per Rust session summary line in
    `paths` (sender or listener logs), in order. `tx_ms` is None when the
    TNC sent no PTT line. A Python side logs none."""
    out = []
    for p in paths:
        if not os.path.exists(p):
            continue
        with open(p, errors="replace") as f:
            for ln in f:
                m = _TX_LINE.search(ln)
                if m:
                    out.append({"role": "caller" if m.group(1) == "send" else "responder",
                                "tx_ms": None if m.group(2) == "none" else int(m.group(2)),
                                "ptt_keydowns": int(m.group(3))})
    return out


def tx_check(node_logs, sim_airtime, run_dir, limit_pct=TX_CHECK_LIMIT_PCT):
    """Station #715: each node's own TX as its Rust sessions reported it
    (summed), beside the simulator's airtime_s for that node. A node is
    flagged when the two differ by more than `limit_pct` percent, or when a
    session reported no PTT figure. Nodes with no Rust session are left out;
    None when there is none. SIMULATOR evidence, no RF claim."""
    nodes = {}
    for n, paths in sorted(node_logs.items()):
        sessions = reported_tx(paths)
        if not sessions:
            continue
        known = [x["tx_ms"] for x in sessions if x["tx_ms"] is not None]
        no_ptt = len(sessions) - len(known)
        tx_s = round(sum(known) / 1000.0, 2) if known else None
        sim = sim_airtime.get(n)
        diff_s = round(tx_s - sim, 2) if tx_s is not None and sim is not None else None
        diff_pct = round(100.0 * (tx_s - sim) / sim, 2) if tx_s is not None and sim else None
        over = (diff_pct is not None and abs(diff_pct) > limit_pct) or (not sim and bool(tx_s))
        nodes[n] = {"sessions": len(sessions), "sessions_without_ptt": no_ptt,
                    "reported_tx_s": tx_s, "ptt_keydowns": sum(x["ptt_keydowns"] for x in sessions),
                    "sim_airtime_s": sim, "diff_s": diff_s, "diff_pct": diff_pct,
                    "flagged": bool(no_ptt or tx_s is None or over)}
    if not nodes:
        return None
    return {"schema": "oceanmail-s0-txcheck-1", "evidence_level": "SIMULATOR", "not_on_air": True,
            "limit_pct": limit_pct, "run_dir": run_dir, "nodes": nodes,
            "flagged": [n for n, x in nodes.items() if x["flagged"]]}


def guard_timeouts(caller_logs, responder_logs):
    """Station #326 (gate OCP-5): Rust sessions that ended on the idle guard
    (`SessionEnd::GuardTimeout`, logged "guard timeout in phase ..." in the
    session-summary line), per side: {"caller": n, "responder": n}. A side
    whose logs are all missing is None. A Python side logs no such line."""
    out = {}
    for side, paths in (("caller", caller_logs), ("responder", responder_logs)):
        seen, n = False, 0
        for path in paths:
            try:
                with open(path, errors="replace") as f:
                    seen = True
                    n += sum(1 for ln in f if _GUARD[side].search(ln))
            except FileNotFoundError:
                continue
        out[side] = n if seen else None
    return out


def turnarounds(caller_ctl, responder_ctl, sender_logs=(), listener_logs=()):
    """Station #331 (gate OCP-5): the radio turnarounds of every call from
    the caller node to the responder node, from both TNC control transcripts.

    Per session: `turnarounds` (see the comment above), and, when the Rust
    caller's summary line for it is found, its `end`, `version` and
    `progress` (PROGRESS frames sent and received by the caller). A session
    is checked when it ran OCP 0.2 or later and ended `complete` (no drop).
    `check` is PASS at five turnarounds or fewer and FAIL above five, but
    only when the transcripts can establish the count (station #139):
    otherwise it is INSUFFICIENT, with the `reason`, never PASS. That is the
    case when the responder's transcript is missing or shows no session
    during the call, when one side's turns are not seen in it, when a Rust
    caller session has no call in the caller's transcript, and when a
    session is over five with a PROGRESS frame whose turn is not found.

    Station #646: each PROGRESS frame is placed in a turn from its send time
    on the sender's timeline (the caller's sender logs, the responder's
    `listener_logs`): `progress_turns`, see `_progress_turns`. A turn that
    carries PROGRESS and nothing else is the reverse turn ocp-draft §7.3
    prices separately ("each PROGRESS costs a short reverse turn"), not one
    of §7.2's five, so `turnarounds_without_progress` counts the session
    without such turns, and a session over five with PROGRESS is decided on
    that count. A PROGRESS frame with no turn found (no send time logged,
    no responder summary, no BUFFER rise after it) keeps such a session
    INSUFFICIENT."""
    c_ev, r_ev = _ctl_events(caller_ctl), _ctl_events(responder_ctl)
    c_starts, r_starts = _turn_starts(c_ev), _turn_starts(r_ev)
    starts = sorted([(t, "caller") for t in c_starts] + [(t, "responder") for t in r_starts])
    raw_starts = sorted([(t, "caller") for t in _turn_starts(c_ev, blips=True)]
                        + [(t, "responder") for t in _turn_starts(r_ev, blips=True)])
    r_windows = _connected_windows(r_ev)
    rust = _caller_sessions(sender_logs)
    r_rust = _responder_sessions(listener_logs)
    sessions, sods = [], []
    for start, end, bye in _caller_windows(c_ev):
        run_abs = _runs(starts, start, end)
        runs = len(run_abs)
        run_starts = [[round(t - start, 2), side] for t, side in run_abs]
        # turn_starts: [seconds after CONNECTED, side] of each run (station #330)
        # turnarounds_raw: the count with Mercury's BUFFER blips (station #676)
        s = {"turnarounds": runs, "turnarounds_raw": len(_runs(raw_starts, start, end)),
             "blips": sum(1 for t, _ in raw_starts if start <= t <= end) - sum(1 for t, _ in starts if start <= t <= end),
             "turn_starts": run_starts, "caller_disconnected": bye, "end": None,
             "version": None, "progress": None, "progress_turns": [], "turnarounds_without_progress": None,
             "check": None, "reason": None}
        sod = time.gmtime(start)
        sod = sod.tm_hour * 3600 + sod.tm_min * 60 + sod.tm_sec + (start % 1)

        def at(x):
            # a time of day in the logs as an epoch near this call
            return start + ((x - sod + 43200) % 86400 - 43200)
        sends, unplaced = [], 0
        for i, (r_sod, r_end, r_ver, r_prog, c_rx, c_tx, c_tl) in enumerate(rust):
            if abs((r_sod - sod + 43200) % 86400 - 43200) <= 1.0:
                s.update(end=r_end, version=r_ver, progress=r_prog)
                del rust[i]
                sends += _sends(c_tl, "caller", lambda x, r_sod=r_sod: at(r_sod + x))
                unplaced += max(0, c_tx - sum(1 for k, _ in c_tl if k == "progress"))
                # the responder's session: its CONNECTED within this call
                j = next((j for j, x in enumerate(r_rust) if start - 5 <= at(x[0]) <= end + 5), None)
                if j is None:
                    unplaced += c_rx
                else:
                    x_sod, r_tx, r_tl = r_rust.pop(j)
                    sends += _sends(r_tl, "responder", lambda x, x_sod=x_sod: at(x_sod + x))
                    unplaced += max(0, r_tx - sum(1 for k, _ in r_tl if k == "progress"))
                break
        sends.sort()
        pt = _progress_turns(start, end, run_abs, sends, {"caller": c_ev, "responder": r_ev},
                             {"caller": c_starts, "responder": r_starts})
        s["progress_turns"] = pt
        unplaced += sum(1 for x in pt if x["turn"] is None or x["progress_only"] is None)
        s["turnarounds_without_progress"] = _runs_without(
            run_abs, {x["turn"] - 1 for x in pt if x["progress_only"]})
        if s["end"] == "complete" and s["version"] not in (None, "0.1"):
            # Mercury reports CONNECTED to the two sides a few seconds apart.
            answered = any(a <= end + 5 and b >= start - 5 for a, b in r_windows)
            if not r_ev:
                s["reason"] = "no responder transcript"
            elif not answered:
                s["reason"] = "no session in the responder transcript"
            elif not any(start <= t <= end for t in c_starts):
                s["reason"] = "no caller turn seen"
            elif not any(start - 5 <= t <= end for t in r_starts):
                s["reason"] = "no responder turn seen"
            elif runs > TURNAROUND_LIMIT and s["progress"] and unplaced:
                s["reason"] = "over %d with %d PROGRESS frame(s) not matched to a turn or not decided" % (
                    TURNAROUND_LIMIT, unplaced)
            if s["reason"]:
                s["check"] = "INSUFFICIENT"
            else:
                s["check"] = "PASS" if s["turnarounds_without_progress"] <= TURNAROUND_LIMIT else "FAIL"
        sessions.append(s)
        sods.append(sod)
    # A whole Rust session with no call in the caller's transcript. It goes
    # in its place by time of day, not at the end: resume_wait() matches
    # captures to these sessions by position.
    for r_sod, r_end, r_ver, r_prog, _, _, _ in rust:
        if r_end == "complete" and r_ver not in (None, "0.1"):
            sessions.append({"turnarounds": None, "turnarounds_raw": None, "blips": None, "turn_starts": [],
                             "caller_disconnected": None, "end": r_end,
                             "version": r_ver, "progress": r_prog, "progress_turns": [],
                             "turnarounds_without_progress": None, "check": "INSUFFICIENT",
                             "reason": "no call in the caller transcript"})
            sods.append(r_sod)
    if sods:
        # seconds from the first session, across midnight (runs are short)
        order = sorted(range(len(sessions)), key=lambda i: (sods[i] - sods[0] + 43200) % 86400)
        sessions = [sessions[i] for i in order]
    checked = [s for s in sessions if s["check"]]
    decided = [s for s in checked if s["check"] != "INSUFFICIENT"]
    return {"limit": TURNAROUND_LIMIT, "sessions": sessions, "checked": len(checked),
            "failed": sum(1 for s in checked if s["check"] == "FAIL"),
            "insufficient": sum(1 for s in checked if s["check"] == "INSUFFICIENT"),
            "max_checked": max((s["turnarounds_without_progress"] for s in decided), default=None)}


def pc_share(f):
    """A --profile-change share (at most 4 decimals) as percent for the run
    id: 0.3 -> "30", 0.3015 -> "30.15"."""
    return "%g" % round(100 * f, 2)


RUN_ROOT = "/tmp/s0runs"
# AF_UNIX sun_path is 108 bytes on Linux, its NUL included; the longest
# socket Lab puts in a run_dir is sim-ctl.sock
SOCK_PATH_MAX = 107


def sock_path_fits(run_id):
    return len(os.path.join(RUN_ROOT, run_id, "sim-ctl.sock").encode()) <= SOCK_PATH_MAX


def pc_tag(pchanges, run_id_without):
    """The run id's --profile-change part (station #216): every change and
    its share in percent, e.g. -pc-poor30-good70. If that would make the
    run_dir's control socket path too long for AF_UNIX, -pc plus 10 hex
    digits of its SHA-256 instead (#517 Codex review); the result JSON keeps
    the full schedule either way. `run_id_without` is the run id with no
    profile-change part, to measure the room left."""
    if not pchanges:
        return ""
    full = "-pc-" + "-".join("%s%s" % (n, pc_share(f)) for f, n in pchanges)
    if sock_path_fits(run_id_without + full):
        return full
    return "-pc" + hashlib.sha256(full.encode()).hexdigest()[:10]


def resume_wait(rp, ta):
    """Station #330 (ocp-draft section 7.5, speculative resume): for each
    mid-item resume of `resume_points` (`rp`, one receiver's captures), how
    long the session took from the caller's CONNECTED to the turn that
    carried the first resumed ITEM, and how many turnarounds came before it.

    `ta` is that hop's `turnarounds()` result. Capture sessions and calls are
    matched in order; if their counts differ nothing is matched (`matched`
    False). Without speculative resume the caller sends ITEM only after the
    responder's WANT, so the ITEM turn is the caller's first turn after a
    responder turn. `saving_max_s` is the time from the caller's first turn to
    that one: the most a speculative resume, which sends ITEM in the first
    turn, could save (it saves `turnarounds_before_item` turnarounds). Times
    are the TNC transmit-buffer reports (see the turnaround comment above):
    when a side started writing, not when its bytes reached the other side.
    A write can fall between two reports and go unseen, so the ITEM turn is
    only named when the first turn seen is the caller's (its HELLO/OFFER)
    and the responder's CUSTODY turn after the ITEM was seen too (at least
    four turns): a missed WANT or ITEM report merges two turns of one side
    and leaves three, where the third would be the BYE. Otherwise the three
    values are None. A missed report in a session that carries more items
    after the resumed one can still go undetected."""
    calls = (ta or {}).get("sessions") or []
    out = {"matched": rp.get("sessions") == len(calls), "sessions": []}
    if not out["matched"]:
        return out
    for r in rp.get("mid_item_resumes") or []:
        runs = calls[r["session"] - 1].get("turn_starts") or []
        # the caller speaks first; if its opening turn went unseen, or a WANT
        # or ITEM report was missed (fewer than four turns), a later caller
        # turn (the BYE, say) would pass for the ITEM turn
        first = 0 if len(runs) >= 4 and runs[0][1] == "caller" else None
        item = next((i for i, (_, side) in enumerate(runs)
                     if side == "caller" and first is not None and i > first), None)
        out["sessions"].append({
            "session": r["session"], "fp": r["fp"][:8], "offset": r["offset"], "size": r["size"],
            "connect_to_item_s": runs[item][0] if item is not None else None,
            "turnarounds_before_item": item,
            "saving_max_s": round(runs[item][0] - runs[first][0], 2) if item is not None else None})
    return out


_VERSION_LINE = re.compile(r"\[ocp-rs (send|recv|listen) [^]]*\] (.*)")
_VERSION = re.compile(r"version Some\(\((\d+), (\d+)\)\)")


def session_versions(paths):
    """Station #312: the OCP version and peer authentication of each Rust
    session, from the session-summary lines of these logs. Returns per role
    ("caller" = send lines, "responder" = recv/listen lines) a count of
    sessions by version ("0.3", "0.2", ... or "none") and, for responders,
    how many logged the peer as authenticated or unauthenticated (the caller
    line does not say; a 0.3 session is authenticated by construction)."""
    out = {"caller": {"versions": {}}, "responder": {"versions": {}, "authenticated": 0, "unauthenticated": 0}}
    for p in paths:
        if not os.path.exists(p):
            continue
        with open(p, errors="replace") as f:
            lines = f.readlines()
        for line in lines:
            m = _VERSION_LINE.search(line)
            if not m:
                continue
            v = _VERSION.search(m.group(2))
            if not v and "version None" not in m.group(2):
                continue
            r = out["caller" if m.group(1) == "send" else "responder"]
            key = "%s.%s" % v.groups() if v else "none"
            r["versions"][key] = r["versions"].get(key, 0) + 1
            if m.group(1) != "send":
                if "(authenticated(" in m.group(2):
                    r["authenticated"] += 1
                elif "(unauthenticated)" in m.group(2):
                    r["unauthenticated"] += 1
    return out


# ADR-026's estimates of the 0.3 cost, for the S0 comparison (station #312)
ADR026_HANDSHAKE_BYTES_PER_SIDE = 50
ADR026_TAG_BYTES_PER_MESSAGE = 16


def _pct(part, whole):
    return round(100.0 * part / whole, 3) if whole else None


def peer_auth_cost(policy, caller_logs, responder_logs, captures):
    """Station #312: what peer authentication cost on the link in one run.
    captures: every node's receive captures (ocp_rx.auth_cost tells the
    sender's role from the stream layout). Per side: 0.3 sessions, handshake
    bytes per 0.3 session, tags, tag bytes, ITEM tag overhead and auth bytes
    as a share of that side's link bytes; next to ADR-026's estimates."""
    cost = ocp_rx.auth_cost([c for caps in captures for c in caps])
    sides = {}
    for role in ("caller", "responder"):
        r = cost[role]
        auth = r["handshake_bytes"] + r["tag_bytes"]
        sides[role] = dict(r, **{
            "handshake_bytes_per_session": (round(r["handshake_bytes"] / r["sessions_03"], 1)
                                            if r["sessions_03"] else None),
            "tag_bytes_per_tagged_message": ocp_rx.TAG_LEN if r["tags"] else None,
            "item_tag_overhead_pct": _pct(r["item_tag_bytes"], r["item_frame_bytes"]),
            "auth_bytes": auth,
            "auth_pct_of_link": _pct(auth, r["link_bytes"]),
        })
    return {"policy": policy,
            "sessions": session_versions(caller_logs + responder_logs),
            "sides": sides,
            "unknown_role_sessions": cost["unknown"]["sessions"],
            "parse_errors": cost["parse_errors"],
            "adr026_estimate": {"handshake_bytes_per_side": ADR026_HANDSHAKE_BYTES_PER_SIDE,
                                "tag_bytes_per_message": ADR026_TAG_BYTES_PER_MESSAGE}}


def make_lab_keys(ocp_bin, run_dir, names):
    """One lab-key directory per node, each holding its own pair and every
    other node's public key (station #312). An empty-queue send makes a
    station's pair on first use and sends nothing."""
    tmp = os.path.join(run_dir, "keys-tmp")
    for sub in ("queue", "sent", "state"):
        os.makedirs(os.path.join(tmp, sub), exist_ok=True)
    kd = {}
    for n in names:
        kd[n] = os.path.join(run_dir, "keys-" + n)
        os.makedirs(kd[n])
        subprocess.run([ocp_bin, "send", "--stdio", "--mycall", n, "--lab-keys", kd[n],
                        "--queue", os.path.join(tmp, "queue"), "--sent", os.path.join(tmp, "sent"),
                        "--state", os.path.join(tmp, "state")],
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        if not os.path.exists(os.path.join(kd[n], n + ".pub")):
            raise RuntimeError("oceanmail-ocp made no lab key for %s in %s" % (n, kd[n]))
    for n in names:
        for m in names:
            if m != n:
                shutil.copy(os.path.join(kd[m], m + ".pub"), kd[n])
    return kd


def leg_plan(hops, two_way):
    """Station #203 (gate G-6): the calls of one run, in order, as
    [(hop, direction)]. Every call is made by the node nearer N0
    (names[hop]) to names[hop + 1], so the chain keeps one calling
    direction. "fwd" legs run hop 0 to the last one. On a two-way chain the
    return mail starts at the far end: the last forward call already pulls
    it one hop, and "ret" legs then bring it back from hop H-2 down to hop 0,
    one hop per call. One hop, or one way: the forward legs only, as before."""
    legs = [(h, "fwd") for h in range(hops)]
    if two_way:
        legs += [(h, "ret") for h in reversed(range(hops - 1))]
    return legs


def jsonl_since(path, offset):
    """The records appended to a JSON-lines file after byte `offset`, and the
    new offset. A file that does not exist yet has none."""
    try:
        with open(path, "rb") as f:
            f.seek(offset)
            data = f.read()
    except FileNotFoundError:
        return [], offset
    return [json.loads(x) for x in data.decode().splitlines() if x.strip()], offset + len(data)


def verified_copies(directory, wanted):
    """The fingerprints in `wanted` that `directory` holds as a file of that
    name whose content still hashes to it (a .part never counts)."""
    out = set()
    try:
        names = os.listdir(directory)
    except FileNotFoundError:
        return out
    for f in names:
        if f in wanted:
            with open(os.path.join(directory, f), "rb") as fh:
                if fp(fh.read()) == f:
                    out.add(f)
    return out


def multihop_check(hops, completion, return_completion, relays, legs):
    """Station #203 (gate G-6) on one run: the mail crossed unchanged (every
    item at the far end, and every return item at N0, under its fingerprint),
    every relay kept a verified copy of what it passed on, and every call
    recorded custody for each item it moved (status 0, once per item and
    leg). `relays` is {node: {"forward_kept": n, "forward_expected": n,
    "return_kept": n|None, "return_expected": n|None}}; `legs` the
    per-call records with "custody_ok" and "custody_expected". PASS needs
    all three; one hop has no relay and only the custody check."""
    unchanged = completion == 1.0 and return_completion in (None, 1.0)
    kept = all(r["forward_kept"] == r["forward_expected"]
               and r["return_kept"] == r["return_expected"] for r in relays.values())
    custody = bool(legs) and all(x["custody_ok"] == x["custody_expected"] for x in legs)
    return {"hops": hops, "items_unchanged": unchanged, "relays_keep_copies": kept,
            "custody_every_hop": custody,
            "check": "PASS" if unchanged and kept and custody else "FAIL"}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--profile", default="good", choices=sorted(s0lib.PROFILES))
    p.add_argument("--workload", default="small", choices=sorted(corpus.WORKLOADS))
    p.add_argument("--hops", type=int, default=1)
    p.add_argument("--seed", type=int, default=1)
    p.add_argument("--drop-at", type=float, default=None)
    p.add_argument("--blackout-s", type=int, default=240,
                   help="blackout length for --drop-at, and for --blackouts (the shortest, with --blackout-s-max)")
    p.add_argument("--blackouts", type=int, default=0,
                   help="station #215 (gate SIM-3): N blackouts of every link, timed on the first hop's receiver: "
                        "seed-driven points between 10%% and 90%% of its bytes, at least 10%% apart; the same seed gives the "
                        "same schedule (s0lib.blackout_schedule). Not with --drop-at")
    p.add_argument("--profile-change", default=None, metavar="PROFILE@SHARE,...",
                   help="station #216 (gate SIM-4): change every link's profile part-way, e.g. "
                        "'poor@0.3,good@0.7' starts on --profile, goes to poor once the first hop's receiver "
                        "has been handed 30%% of the object bytes and back at 70%%")
    p.add_argument("--blackout-s-max", type=int, default=None,
                   help="--blackouts: draw each blackout's length from --blackout-s..this (seeded); "
                        "default every blackout is --blackout-s")
    p.add_argument("--drop-hop", type=int, default=0,
                   help="station #203 (gate G-6): the hop whose call the --drop-at or --blackouts plan watches, "
                        "timed on that hop's receiver (0 = the first hop, as before; 1 on a 3-hop chain = the "
                        "middle hop). The blackout is of the whole simulated channel, so it lands on the call "
                        "that is running")
    p.add_argument("--attempts", type=int, default=3)
    p.add_argument("--retry-wait-s", type=int, default=30)
    p.add_argument("--guard-s", type=int, default=900)
    p.add_argument("--one-way-delay-s", type=float, default=0.0,
                   help="station #326 (gate OCP-5): added one-way delay on every link, in seconds "
                        "(s0sim, gate SIM-2; whole 20 ms blocks); 0 = none")
    p.add_argument("--session-timeout", type=int, default=5400)
    p.add_argument("--start-jitter-s", type=float, default=0.0,
                   help="wait a seeded random 0..N s before each call, so the session start does not sit at the "
                        "same phase of Mercury's internal timers for every run (0 = off, as before)")
    p.add_argument("--slot", type=int, default=0)
    p.add_argument("--impl", default="python", choices=["python", "rust", "rust-caller", "rust-responder"],
                   help="OCP implementation: the Python prototype (ocp.py), the Station's Rust "
                        "oceanmail-ocp with its own Mercury TNC adapter (rust), or Rust on one side "
                        "only (rust-caller, rust-responder) to tell the two apart")
    p.add_argument("--ocp-bin", help="--impl rust: path to the oceanmail-ocp binary")
    p.add_argument("--max-version", default=None, choices=["0.1", "0.2", "0.3"],
                   help="Rust sides speak up to this OCP version (the Python prototype is 0.1 only); "
                        "default 0.3 with --peer-auth, else 0.2")
    p.add_argument("--peer-auth", default=None, choices=["off", "prefer", "require"],
                   help="OCP 0.3 peer authentication (ADR-026, station #312; --impl rust only): every node "
                        "gets lab keys and both sides run with this policy. off is the same run without "
                        "authentication (0.2), for the paired cost comparison. Default: no keys, as before")
    p.add_argument("--return-workload", default=None, choices=sorted(corpus.WORKLOADS),
                   help="OCP 0.2 two-way test (--impl rust, one hop): N1 also holds this workload "
                        "for N0 and offers it back in the same calls")
    p.add_argument("--item-format", default="uuxcomp-like", choices=["uuxcomp-like", "mail-v1", "mail-v2"],
                   help="uuxcomp-like: the size model shared with M0. mail-v2: OCEANMAIL-MAIL 2 items "
                        "(xz, station #111) for the CMP-4 resume check (station #295), always version 2 "
                        "even where enqueue would keep version 1 (xz not smaller), so its byte counts "
                        "are not typical compression. mail-v1: OCEANMAIL-MAIL 1 items (no compression), the same "
                        "header as mail-v2, for CMP-7 (v2 against v1 item bytes, station #567)")
    p.add_argument("--check-out", default=None,
                   help="also write the run's deterministic CMP-4 check (no times or byte counts "
                        "that depend on timing) to this file, for comparing two runs of one seed")
    p.add_argument("--out", required=True)
    a = p.parse_args()
    rust_caller = a.impl in ("rust", "rust-caller")
    rust_responder = a.impl in ("rust", "rust-responder")
    if a.impl != "python" and not (a.ocp_bin and os.access(a.ocp_bin, os.X_OK)):
        p.error("--impl %s needs --ocp-bin pointing at an executable oceanmail-ocp" % a.impl)
    if a.peer_auth and a.impl != "rust":
        p.error("--peer-auth needs --impl rust (there is no Python 0.3)")
    if a.blackouts and a.drop_at is not None:
        p.error("--blackouts and --drop-at are two blackout plans: pick one")
    if a.blackout_s_max is not None and not a.blackouts:
        p.error("--blackout-s-max needs --blackouts")
    try:
        schedule = (s0lib.blackout_schedule(a.seed, a.blackouts, a.blackout_s, a.blackout_s_max)
                    if a.blackouts else [])
    except ValueError as e:
        p.error(str(e))
    try:
        pchanges = s0lib.profile_schedule(a.profile_change, a.profile) if a.profile_change else []
    except ValueError as e:
        p.error(str(e))
    if pchanges and a.drop_at is not None:
        p.error("--profile-change is timed like --blackouts; it does not go with --drop-at")
    if a.max_version is None:
        a.max_version = "0.3" if a.peer_auth else "0.2"
    if a.peer_auth and a.max_version != "0.3":
        p.error("--peer-auth needs --max-version 0.3")
    if a.max_version == "0.3" and not a.peer_auth:
        p.error("--max-version 0.3 needs --peer-auth (0.3 is only spoken with lab keys)")
    proto = a.max_version if a.impl == "rust" and a.max_version in ("0.2", "0.3") else "0.1"
    if a.return_workload and (proto not in ("0.2", "0.3") or a.impl != "rust"):
        p.error("--return-workload needs --impl rust and --max-version 0.2 or 0.3")
    if not 0 <= a.drop_hop < a.hops:
        p.error("--drop-hop must name a hop of the chain: 0..%d" % (a.hops - 1))
    if a.drop_hop and a.drop_at is None and not a.blackouts:
        p.error("--drop-hop needs a blackout plan (--drop-at or --blackouts)")
    if not math.isfinite(a.one_way_delay_s) or a.one_way_delay_s < 0:
        p.error("--one-way-delay-s must be a finite number >= 0")
    if a.one_way_delay_s > 60:
        # s0sim's MAX_ONE_WAY_DELAY_S (station #794), refused here before any run starts
        p.error("--one-way-delay-s must be at most 60 s")
    vargs = ["--max-version", a.max_version]
    def make_run_id(pc):
        return "c4-%s-%s-%s-h%d-s%d%s%s%s%s%s%s%s%s%s%s" % (
            a.profile, a.workload, a.item_format, a.hops, a.seed, "-drop%02d" % int(a.drop_at * 100) if a.drop_at else "",
            "-dh%d" % a.drop_hop if a.drop_hop else "",
            "-bo%d" % a.blackout_s if a.drop_at and a.blackout_s != 240 else "",
            # every input of the schedule, so two plans never share a run_dir (#485 review)
            "-rb%d-bo%d%s" % (a.blackouts, a.blackout_s, "-%d" % a.blackout_s_max if a.blackout_s_max else "")
            if a.blackouts else "",
            # station #216: shares have at most 4 decimals, so two plans
            # never share a run_dir (#517 review); see pc_tag
            pc,
            {"python": "", "rust": "-rs", "rust-caller": "-rsc", "rust-responder": "-rsr"}[a.impl],
            "-v01" if a.impl != "python" and a.max_version == "0.1" else "",
            "-ret-" + a.return_workload if a.return_workload else "",
            "-pa-" + a.peer_auth if a.peer_auth else "",
            # station #326: runs with another delay never share a run_dir
            "-owd%g" % a.one_way_delay_s if a.one_way_delay_s else "")
    run_id = make_run_id("")
    run_id = make_run_id(pc_tag(pchanges, run_id))
    if not sock_path_fits(run_id):
        p.error("run id %s is too long for the simulator's control socket (%d bytes at most for %s)"
                % (run_id, SOCK_PATH_MAX, os.path.join(RUN_ROOT, "RUN_ID", "sim-ctl.sock")))
    run_dir = os.path.join(RUN_ROOT, run_id)
    shutil.rmtree(run_dir, ignore_errors=True)
    os.makedirs(run_dir)
    names = ["N%d" % i for i in range(a.hops + 1)]
    links = [(names[i], names[i + 1]) for i in range(a.hops)]
    msgs = corpus.workload(a.workload, a.seed)
    make_obj = MAIL_FORMATS[a.item_format][0] if a.item_format in MAIL_FORMATS else corpus.uuxcomp_like
    objs = [make_obj(m) for m in msgs]
    msg_by_fp = {fp(o): m for o, m in zip(objs, msgs)}
    obj_bytes_by_fp = {fp(o): len(o) for o in objs}
    expected = {fp(o): len(m) for o, m in zip(objs, msgs)}
    result = {"schema": "oceanmail-s0-result-1", "evidence_level": "SIMULATOR", "not_on_air": True,
              "arm": "C4-OCP-" + proto + ("-auth-" + a.peer_auth if a.peer_auth else ""), "candidate": True, "protocol": "OCP %s (prototype)" % proto,
              "implementation": {"python": "python-prototype", "rust": "rust-station",
                                 "rust-caller": "rust-caller+python-responder",
                                 "rust-responder": "python-caller+rust-responder"}[a.impl],
              "run_id": run_id, "profile": a.profile,
              "profile_def": {"preset": s0lib.PROFILES[a.profile][0],
                              "target_inburst_snr3k_db": s0lib.PROFILES[a.profile][1],
                              "No_dBHz": s0lib.no_for(a.profile)},
              "workload": a.workload, "corpus": corpus.CORPUS_VERSION, "compression": a.item_format,
              "hops": a.hops, "seed": a.seed, "drop_at": a.drop_at,
              "drop_hop": a.drop_hop if (a.drop_at is not None or a.blackouts) else None, "start_jitter_s": a.start_jitter_s,
              "blackout_s": a.blackout_s if a.drop_at else None,
              # station #215: the planned schedule; what fired is in drop.blackouts
              "blackout_schedule": [{"at": f, "blackout_s": b} for f, b in schedule] or None,
              # station #216: planned profile changes; what fired is in profile_changes
              "profile_schedule": [{"at": f, "profile": n, "No_dBHz": s0lib.no_for(n)}
                                   for f, n in pchanges] or None,
              "mail_count": len(msgs), "payload_bytes": sum(len(m) for m in msgs),
              "object_bytes": sum(len(o) for o in objs),
              "peer_auth_policy": a.peer_auth,
              # station #326: the delay asked for; sim_final has what the sim applied
              "one_way_delay_s": a.one_way_delay_s,
              "started_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
    dirs = {}
    for n in names:
        d = os.path.join(run_dir, "ocp-" + n)
        dirs[n] = d
        for sub in ("queue", "sent", "store", "state", "outbox", "outbox-sent", "inbox"):
            os.makedirs(os.path.join(d, sub))
    for k, o in enumerate(objs):
        open(os.path.join(dirs["N0"], "queue", "mail-%03d" % k), "wb").write(o)
    ret_expected = {}
    if a.return_workload:
        rmsgs = corpus.workload(a.return_workload, a.seed + 1000)
        robjs = [make_obj(m) for m in rmsgs]
        ret_expected = {fp(o): len(m) for o, m in zip(robjs, rmsgs)}
        for k, o in enumerate(robjs):
            open(os.path.join(dirs[names[-1]], "outbox", "ret-%03d" % k), "wb").write(o)
        result.update({"return_workload": a.return_workload, "return_mail_count": len(rmsgs),
                       "return_payload_bytes": sum(len(m) for m in rmsgs),
                       "return_object_bytes": sum(len(o) for o in robjs)})
    keys = make_lab_keys(a.ocp_bin, run_dir, names) if a.peer_auth else {}

    def auth_args(n):
        return ["--lab-keys", keys[n], "--peer-auth", a.peer_auth] if a.peer_auth else []
    # capture_data: receiver-side ITEM accounting (resent_item_bytes_received)
    lab = s0lib.Lab(run_dir, names, links, a.profile, seed=1000 * a.seed + 7, slot=a.slot, capture_data=True)
    listeners = []
    lmap = {}
    hops = []
    ret_hops = []
    drop_state = {}
    pc_state = {}
    legs = leg_plan(a.hops, bool(a.return_workload))
    # custody records are appended per node; each call reads what it added
    clog_off = {}

    def custody_since(n, name):
        path = os.path.join(dirs[n], "state", name)
        recs, clog_off[(n, name)] = jsonl_since(path, clog_off.get((n, name), 0))
        return recs

    def start_listener(n):
        lp = os.path.join(dirs[n], "listener.log")
        if rust_responder:
            lcmd = [a.ocp_bin, "listen", "--tnc-port", str(lab.ports[n]["tnc"]), "--store",
                    os.path.join(dirs[n], "store"), "--station", n] + vargs + auth_args(n)
            if a.return_workload:
                lcmd += ["--outbox", os.path.join(dirs[n], "outbox"),
                         "--outbox-sent", os.path.join(dirs[n], "outbox-sent")]
        else:
            lcmd = [sys.executable, os.path.join(HERE, "mercury_tnc.py"), "listen", "--port",
                    str(lab.ports[n]["tnc"]), "--mycall", n, "--",
                    sys.executable, os.path.join(HERE, "ocp.py"), "recv", "--store",
                    os.path.join(dirs[n], "store"), "--station", n]
        # append: a relay that listens again (return legs) keeps its first log
        lmap[n] = subprocess.Popen(
            lcmd,
            stdout=subprocess.DEVNULL, stderr=open(lp, "a"), start_new_session=True)
        listeners.append(lmap[n])
        return lp

    def stop_listener(n):
        proc = lmap.pop(n, None)
        if proc is None:
            return
        try:
            os.killpg(proc.pid, 9)
        except ProcessLookupError:
            pass
        proc.wait()
        time.sleep(3)

    def wait_listening(lp, seen):
        t_end = time.time() + 120
        while time.time() < t_end and open(lp).read().count("listening") <= seen:
            time.sleep(0.5)

    try:
        # s0sim reads the added delay from its environment (gate SIM-2)
        os.environ["S0_ONE_WAY_DELAY_S"] = repr(a.one_way_delay_s)
        lab.start()
        for n in names[1:]:
            start_listener(n)
        for n in names[1:]:
            wait_listening(os.path.join(dirs[n], "listener.log"), 0)
        snap0 = lab.snapshot()
        for h, direction in legs:
            src, dst = names[h], names[h + 1]
            # Mercury serves one TNC client: the caller must not be listening
            # (a relay stops listening before it calls; a Station would
            # multiplex), and the node it calls must be
            stop_listener(src)
            if dst not in lmap:
                lp = os.path.join(dirs[dst], "listener.log")
                seen = open(lp).read().count("listening")
                start_listener(dst)
                wait_listening(lp, seen)
            if direction == "fwd" and h > 0:
                # relay forwards what it holds custody of
                st = os.path.join(dirs[src], "store")
                for f in sorted(os.listdir(st)):
                    # .meta sidecars (Rust store) describe an item; they are not items
                    if not f.endswith((".part", ".meta")):
                        shutil.copy(os.path.join(st, f), os.path.join(dirs[src], "queue", f))
            if direction == "ret":
                # relay offers back the return mail it took custody of; its
                # inbox keeps its own copy
                ib = os.path.join(dirs[dst], "inbox")
                for f in sorted(os.listdir(ib)):
                    # .meta sidecars (Rust inbox) describe an item; they are not items
                    if not f.startswith(".") and not f.endswith((".part", ".meta")):
                        shutil.copy(os.path.join(ib, f), os.path.join(dirs[dst], "outbox", f))
            hs = lab.snapshot()
            watch = direction == "fwd" and h == a.drop_hop
            if watch and (a.drop_at is not None or schedule):
                drop_state["done"] = False
            if a.drop_at is not None and watch:
                threading.Thread(target=s0lib.drop_watcher, args=(lab, dst, result["object_bytes"], a.drop_at,
                                                            a.blackout_s, drop_state), daemon=True).start()
            if schedule and watch:
                threading.Thread(target=s0lib.blackout_watcher, args=(lab, dst, result["object_bytes"], schedule,
                                                                      drop_state), daemon=True).start()
            if pchanges and direction == "fwd" and h == 0:
                threading.Thread(target=s0lib.profile_watcher, args=(lab, dst, result["object_bytes"], pchanges,
                                                                     pc_state), daemon=True).start()
            attempts = []
            for att in range(a.attempts):
                if a.start_jitter_s > 0:
                    time.sleep(random.Random(a.seed * 1000 + h * 10 + att).uniform(0, a.start_jitter_s))
                t0 = time.time()
                # own process group so a timeout also takes down the
                # mercury_tnc.py caller that ocp.py send spawned
                sender = [a.ocp_bin] if rust_caller else [sys.executable, os.path.join(HERE, "ocp.py")]
                extra = vargs + auth_args(src) if rust_caller else []
                if a.return_workload:
                    extra = extra + ["--inbox", os.path.join(dirs[src], "inbox")]
                # "sender-H-A.log" (forward) and "sender-H-rA.log" (return) both
                # match the per-hop "sender-H-" pattern turnarounds() reads
                slog = "sender-%d-%s%d.log" % (h, "r" if direction == "ret" else "", att)
                sp = subprocess.Popen(
                    sender + ["send"] + extra + ["--tnc-port",
                     str(lab.ports[src]["tnc"]), "--mycall", src, "--peer", dst,
                     "--queue", os.path.join(dirs[src], "queue"), "--sent", os.path.join(dirs[src], "sent"),
                     "--state", os.path.join(dirs[src], "state"), "--guard-s", str(a.guard_s),
                     "--tnc-log", os.path.join(dirs[src], "caller-tnc.log")],
                    stdout=subprocess.DEVNULL,
                    stderr=open(os.path.join(dirs[src], slog), "w"),
                    start_new_session=True)
                try:
                    rc = sp.wait(timeout=a.session_timeout)
                except subprocess.TimeoutExpired:
                    rc = "timeout"
                    try:
                        os.killpg(sp.pid, 9)
                    except ProcessLookupError:
                        pass
                    sp.wait()
                lab.wait_quiet(6, 300)
                left = [f for f in os.listdir(os.path.join(dirs[src], "queue")) if not f.startswith(".")]
                if a.return_workload:
                    left += [f for f in os.listdir(os.path.join(dirs[dst], "outbox")) if not f.startswith(".")]
                attempts.append({"rc": rc, "wall_s": round(time.time() - t0, 1), "items_left": len(left)})
                if not left:
                    break
                if watch and drop_state.get("reply") and att == 0:
                    rem = drop_state["drop_wall"] + a.blackout_s + 5 - time.time()
                    if rem > 0:
                        time.sleep(rem)
                elif any(b["wall"] >= t0 for b in drop_state.get("blackouts", [])):
                    pass  # a scheduled blackout hit this attempt: waited out just below
                else:
                    time.sleep(a.retry_wait_s)
                # Never call into a running scheduled blackout, also one that
                # started during the wait or right after the last one ended
                # (#485 review). One that starts after this check is a real
                # blackout hitting the next attempt.
                while schedule and time.time() < drop_state.get("blackout_end", 0) + 5:
                    time.sleep(1)
                lab.wait_quiet(6, 300)
            if watch:
                drop_state["done"] = True
            if direction == "fwd" and h == 0:
                pc_state["done"] = True
            he = lab.snapshot()
            # Station #203: custody this call recorded, per direction. Forward:
            # the callee gave the caller custody (caller's custody-received).
            # Return: the caller gave the callee custody (caller's custody-given).
            got_c = [c for c in custody_since(src, "custody-received.jsonl") if c.get("status") == 0]
            gave_c = [c for c in custody_since(src, "custody-given.jsonl") if c.get("status") == 0]
            rec = {"hop": h, "direction": direction, "from": src, "to": dst, "attempts": attempts,
                   "custody_received": len(got_c), "custody_given": len(gave_c),
                   "custody_received_fps": len({c["fp"] for c in got_c}),
                   "custody_given_fps": len({c["fp"] for c in gave_c}),
                   **s0lib.delta(hs, he, run_dir)}
            (hops if direction == "fwd" else ret_hops).append(rec)
        snap1 = lab.snapshot()
        result["hop_results"] = hops
        result["total"] = s0lib.delta(snap0, snap1, run_dir)
        result["drop"] = {k: v for k, v in drop_state.items() if k != "done"} or None
        if pchanges:
            # station #216: the changes that fired, and the sim's own record
            # of the block each one took effect at
            result["profile_changes"] = pc_state.get("profile_changes", [])
            result["profile_changes_sim"] = snap1["sim"].get("profile_changes")
        final = os.path.join(dirs[names[-1]], "store")
        got = set()
        for f in os.listdir(final):
            if f.endswith(".part"):
                continue
            data = open(os.path.join(final, f), "rb").read()
            if fp(data) == f and f in expected:
                got.add(f)
        result["delivered"] = len(got)
        if a.return_workload:
            rgot = set()
            inbox = os.path.join(dirs["N0"], "inbox")
            for f in os.listdir(inbox):
                if f in ret_expected and fp(open(os.path.join(inbox, f), "rb").read()) == f:
                    rgot.add(f)
            result["return_delivered"] = len(rgot)
            result["return_completion"] = len(rgot) / len(ret_expected)
            result["return_delivered_payload_bytes"] = sum(ret_expected[f] for f in rgot)
            both = result["return_delivered_payload_bytes"] + sum(expected[f] for f in got)
            result["airtime_s_per_delivered_kb_both_ways"] = (
                round(result["total"]["airtime_total_s"] / (both / 1024.0), 3) if both else None)
        # Station #203 (gate G-6): every relay keeps a verified copy of what it
        # passed on (forward: its store; return: its inbox), and every call
        # recorded custody for each item it moved. The last forward call also
        # pulls the return mail one hop.
        result["return_hop_results"] = ret_hops or None
        relays = {}
        for n in names[1:-1]:
            relays[n] = {"forward_kept": len(verified_copies(os.path.join(dirs[n], "store"), expected)),
                         "forward_expected": len(expected),
                         "return_kept": (len(verified_copies(os.path.join(dirs[n], "inbox"), ret_expected))
                                         if a.return_workload else None),
                         "return_expected": len(ret_expected) if a.return_workload else None}
        result["relay_copies"] = relays or None
        for rec in hops + ret_hops:
            moves_ret = bool(a.return_workload) and (rec["direction"] == "ret" or rec["hop"] == a.hops - 1)
            rec["custody_expected"] = ((len(expected) if rec["direction"] == "fwd" else 0)
                                       + (len(ret_expected) if moves_ret else 0))
            rec["custody_ok"] = ((rec["custody_received_fps"] if rec["direction"] == "fwd" else 0)
                                 + (rec["custody_given_fps"] if moves_ret else 0))
        result["multihop_check"] = multihop_check(a.hops, len(got) / len(msgs), result.get("return_completion"),
                                                  relays, hops + ret_hops)
        result["duplicates"] = 0  # store is keyed by fingerprint: a repeat is a no-op by construction
        result["completion"] = len(got) / len(msgs)
        result["delivered_payload_bytes"] = sum(expected[f] for f in got)
        dkb = result["delivered_payload_bytes"] / 1024.0
        result["airtime_s_per_delivered_kb"] = round(result["total"]["airtime_total_s"] / dkb, 3) if dkb else None
        # every call, the return calls of a two-way chain included (as airtime)
        occ = sum(x["occupancy_s"] or 0 for x in hops + ret_hops)
        result["occupancy_s"] = round(occ, 2)
        result["occupancy_s_per_delivered_kb"] = round(occ / dkb, 3) if dkb else None
        up = sum(v["up"] for v in result["total"]["tnc_bytes"].values())
        result["tnc_bytes_up_total"] = up
        result["tnc_up_per_payload"] = round(up / result["payload_bytes"], 3)
        result["tnc_up_per_object"] = round(up / result["object_bytes"], 3)
        if drop_state.get("reply") or drop_state.get("blackouts"):
            # Bytes N0 wrote to its TNC beyond the object bytes. Includes bytes
            # Mercury dropped from its TX buffer on link loss, which never went
            # on air, so it is not a re-send count (was resume_waste_bytes).
            # Counted over the watched call only (Adama on #516): on a two-way
            # chain its sender is also the callee of a return call, so its
            # whole-run upload would include the return mail. For one hop the
            # watched call is the run, as before.
            watched = next(x for x in hops if x["hop"] == a.drop_hop)
            result["tnc_write_excess_bytes"] = max(
                0, watched["tnc_bytes"][watched["from"]]["up"] - result["object_bytes"])
        # Receiver side: ITEM bytes each node got more than once, from the
        # bytes Mercury handed it (see ocp_rx.py). None if a capture did not parse.
        rx = {n: ocp_rx.resent_item_bytes(lab.proxies[n]["data"].captures()) for n in names}
        result["receiver_items"] = rx
        result["resent_item_bytes_received"] = (
            None if any(v["parse_errors"] for v in rx.values())
            else sum(v["resent_item_bytes_received"] for v in rx.values()))
        crec = os.path.join(dirs["N0"], "state", "custody-received.jsonl")
        custody = [json.loads(x) for x in open(crec)] if os.path.exists(crec) else []
        # Station #295 (CMP-4): did each item resume inside itself after the
        # drop, arrive once with its fingerprint, and still decode?
        # (on the receiver of the hop the plan watched: N1 unless --drop-hop)
        rp = resume_points(lab.proxies[names[a.drop_hop + 1]]["data"].captures())
        resumed = {r["fp"] for r in rp["mid_item_resumes"]}
        ok_custody = [c["fp"] for c in custody if c["status"] == 0]
        result["resume_points"] = rp
        # Station #329: PROGRESS sent and received per side, its bytes, its turns
        result["progress"] = progress_cost(
            [os.path.join(dirs[n], f) for n in names[:-1] for f in sorted(os.listdir(dirs[n]))
             if f.startswith("sender-") and f.endswith(".log")],
            [os.path.join(dirs[n], "listener.log") for n in names[1:]],
            [lab.proxies[n]["data"].captures() for n in names],
            required={"rust": ("caller", "responder"), "rust-caller": ("caller",),
                      "rust-responder": ("responder",)}.get(a.impl, ()))
        # Station #326 (gate OCP-5): sessions that ended on the idle guard
        result["guard_timeouts"] = guard_timeouts(
            [os.path.join(dirs[n], f) for n in names[:-1] for f in sorted(os.listdir(dirs[n]))
             if f.startswith("sender-") and f.endswith(".log")],
            [os.path.join(dirs[n], "listener.log") for n in names[1:]])
        # Station #331 (gate OCP-5): radio turnarounds per session, per hop
        result["turnarounds"] = {
            "%s-%s" % (names[h], names[h + 1]): turnarounds(
                os.path.join(run_dir, "tnc-%s-ctl.log" % names[h]),
                os.path.join(run_dir, "tnc-%s-ctl.log" % names[h + 1]),
                [os.path.join(dirs[names[h]], f) for f in sorted(os.listdir(dirs[names[h]]))
                 if f.startswith("sender-%d-" % h) and f.endswith(".log")],
                [os.path.join(dirs[names[h + 1]], "listener.log")])
            for h in range(len(names) - 1)}
        # Station #330: what the watched hop's resumes waited before the ITEM
        # turn (`rp` is that hop's receiver: N1 unless --drop-hop)
        result["resume_wait"] = resume_wait(
            rp, result["turnarounds"]["%s-%s" % (names[a.drop_hop], names[a.drop_hop + 1])])
        if a.peer_auth:
            result["peer_auth"] = peer_auth_cost(
                a.peer_auth,
                [os.path.join(dirs[n], f) for n in names[:-1] for f in sorted(os.listdir(dirs[n]))
                 if f.startswith("sender-") and f.endswith(".log")],
                [os.path.join(dirs[n], "listener.log") for n in names[1:]],
                [lab.proxies[n]["data"].captures() for n in names])
        # Station #715: each Rust side's reported own TX beside the sim's
        # airtime for that node (the whole run's, every call of it)
        result["tx_check"] = tx_check(
            {n: [os.path.join(dirs[n], f) for f in sorted(os.listdir(dirs[n]))
                 if (f.startswith("sender-") and f.endswith(".log")) or f == "listener.log"]
             for n in names},
            result["total"]["airtime_s"], run_dir)
        check_items = []
        for f in sorted(expected):
            matches = None
            if f in got and a.item_format in MAIL_FORMATS:
                matches = MAIL_FORMATS[a.item_format][1](open(os.path.join(final, f), "rb").read()) == msg_by_fp[f]
            check_items.append({"fp": f, "object_bytes": obj_bytes_by_fp[f],
                                "delivered": f in got, "message_matches": matches,
                                "mid_item_resumed": f in resumed,
                                "custody_records": ok_custody.count(f)})
        result["cmp4_check"] = {
            "schema": "oceanmail-s0-cmp4-1", "evidence_level": "SIMULATOR", "not_on_air": True,
            "run_id": run_id, "item_format": a.item_format, "seed": a.seed, "drop_at": a.drop_at,
            "item_version": {"mail-v1": "forced-1", "mail-v2": "forced-2"}.get(a.item_format),
            "items": check_items,
            "all_delivered_once": all(x["delivered"] and x["custody_records"] == 1 for x in check_items),
            "all_resumed_mid_item": bool(check_items) and all(x["mid_item_resumed"] for x in check_items),
            "all_messages_match": (all(x["message_matches"] for x in check_items)
                                   if a.item_format in MAIL_FORMATS else None),
            "parse_errors": rp["parse_errors"],
        }
        result["evidence"] = {
            "sender_observable": "custody_at_next_hop" if len({c["fp"] for c in custody if c["status"] == 0})
            == len(objs) else "partial_custody",
            "custody_records_at_origin": len(custody),
            "sender_cannot_observe": ["in_remote_mailbox", "receipt_returned"],
            "harness_ground_truth": "verified_at_final_store" if result["completion"] == 1.0 else "partial",
            "note": "OCP custody = the next hop holds a fingerprint-verified durable copy; "
                    "end-to-end delivery needs an OMail receipt object (not run in S0).",
        }
        result["sim_final"] = lab.stats()
    finally:
        for lp in listeners:
            try:
                os.killpg(lp.pid, 9)
            except ProcessLookupError:
                pass
        lab.stop()
    result["finished_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, "w") as f:
        json.dump(result, f, indent=1)
    if a.check_out and "cmp4_check" in result:
        with open(a.check_out, "w") as f:
            json.dump(result["cmp4_check"], f, indent=1, sort_keys=True)
            f.write("\n")
    print(json.dumps({k: result.get(k) for k in ("run_id", "completion", "airtime_s_per_delivered_kb",
                                                 "occupancy_s_per_delivered_kb", "tnc_up_per_object",
                                                 "tnc_write_excess_bytes", "resent_item_bytes_received", "progress",
                                                 "return_completion", "peer_auth",
                                                 "airtime_s_per_delivered_kb_both_ways", "multihop_check")}
                     | {"tx_check_flagged": (result.get("tx_check") or {}).get("flagged")}))


if __name__ == "__main__":
    main()
