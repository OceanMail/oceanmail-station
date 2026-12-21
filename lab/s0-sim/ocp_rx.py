#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Receiver-side OCP accounting from captured TNC data streams (S0 only).

The counting proxy can capture every byte Mercury hands a transport on its
data port, one file per data connection. A listener opens a fresh data
connection for each session (mercury_tnc.py listen, oceanmail-ocp listen), so
each file holds one session as the receiver got it.

`resent_item_bytes(paths)` replays those files in order and counts ITEM bytes
the receiver got more than once: bytes of an item (by fingerprint) at offsets
it had already received in an earlier ITEM. That is the honest "re-sent"
number; bytes the sender wrote to the TNC that never reached the receiver do
not count. Framing is the same in OCP 0.1 and 0.2 (type, varint length,
body), and ITEM indices refer to the OFFER the same peer sent earlier in the
session, so the parser needs no version.

OCP 0.3 (peer authentication, ADR-026) adds a 16-byte tag after every
message but HELLO and ERROR, once the handshake is done: a caller's HELLO and
the OFFER it sends with it go out untagged, a responder tags everything after
its HELLO. Both HELLOs carry the handshake fields after `sealing`. `split`
finds this from the stream itself (a HELLO with those fields, and whether the
next frame is the caller's OFFER), checks the result parses, and drops the
tags, so `frames` and everything built on it read 0.3 captures as before.
`auth_cost` counts what authentication added (station #312).

A capture that does not parse (a frame type OCP does not have, or a length
varint past 63 bits) counts as one `parse_errors` for that capture, in
`resent_item_bytes` and `auth_cost`; it never stops the run (station #250).

A frame cut off by the end of a capture (link lost mid-frame) is reported
as `partial_frame_bytes`. When it is an ITEM cut after its index and offset,
the item data it carried did reach the receiver (station #556): it counts in
`item_bytes_received` and `cut_item_bytes_received`, and any of those bytes
received again later counts as re-sent. A 0.2 receiver stores a cut ITEM's
bytes as they arrive and resumes after them, so this adds nothing there. A
0.3 receiver checks an ITEM's tag before storing any of it (ocp-draft §9),
so its resume starts at the last whole ITEM and re-sends the cut tail: up to
one ITEM message per cut. `resent_after_cut_bytes` is the part of
`resent_item_bytes_received` that fell on such a cut tail.
evidence_level=SIMULATOR.
"""
HELLO = 0x01
OFFER = 0x02
ITEM = 0x04
ERROR = 0x0F
KNOWN_TYPES = frozenset(range(0x01, 0x09)) | {ERROR}
TAG_LEN = 16       # 0.3: tag after each message, and in the HELLO
EPHEMERAL_LEN = 32  # 0.3: X25519 ephemeral key in the HELLO


def _varint(b, i):
    n = shift = 0
    while True:
        if i >= len(b):
            return None, i
        c = b[i]
        i += 1
        n |= (c & 0x7F) << shift
        if not c & 0x80:
            return n, i
        shift += 7
        if shift > 63:
            raise ValueError("varint too long")


def hello_fields(body):
    """{"versions": [(major, minor)], "ext_bytes": n} for a HELLO body, where
    `ext_bytes` is what follows `sealing` (the 0.3 handshake fields, ocp
    wire.rs HelloAuth); None if the body is not a HELLO, or not a well-formed one."""
    try:
        return _hello_fields(body)
    except ValueError:
        return None


def _hello_fields(body):
    if body[:3] != b"OCP" or len(body) < 4:
        return None
    n = body[3]
    i = 4 + 2 * n
    if i > len(body):
        return None
    versions = [(body[4 + 2 * k], body[5 + 2 * k]) for k in range(n)]
    caps, i = _varint(body, i)
    for _ in range(caps or 0):
        _, i = _varint(body, i)
    if caps is None:
        return None
    ln, i = _varint(body, i)  # station
    if ln is None or i + ln + 2 > len(body):
        return None
    i += ln + 2  # station, band, sealing
    return {"versions": versions, "ext_bytes": len(body) - i}


def _split(data, untagged):
    """Frames of `data` with a tag after each frame from index `untagged` on
    (ERROR excepted); None as `untagged` means no tags. Returns (frames, tail,
    tags, ok): ok is False when a frame type is not an OCP type, which is how
    a wrong guess about the tags shows."""
    out, tags, i = [], 0, 0
    while i < len(data):
        start = i
        t = data[i]
        if t not in KNOWN_TYPES:
            return out, len(data) - start, tags, False
        try:
            n, j = _varint(data, i + 1)
        except ValueError:
            # A length no OCP frame can have (varint past 63 bits): the
            # capture is corrupt, not cut off (station #250).
            return out, len(data) - start, tags, False
        if n is None or j + n > len(data):
            return out, len(data) - start, tags, True
        end = j + n
        tagged = untagged is not None and len(out) >= untagged and t != ERROR
        if tagged:
            if end + TAG_LEN > len(data):
                # The tag was cut off: the frame was never verified, so it was
                # not delivered either.
                return out, len(data) - start, tags, True
            tags += 1
        out.append((t, data[j:end]))
        i = end + (TAG_LEN if tagged else 0)
    return out, 0, tags, True


def split(data):
    """Split one captured stream into frames, OCP 0.1 to 0.3.

    Returns (frames, partial_tail_bytes, info). `info`: "version_03" (the
    stream's HELLO carries the 0.3 handshake fields and the frames after it
    parse with tags), "role" ("caller" or "responder", from whether the frame
    after HELLO is the untagged OFFER, for a 0.3 stream; else None), "tags",
    "hello_bytes" (the framed HELLO), "hello_ext_bytes" (its handshake fields)
    and "ok" (False: the stream did not parse either way, or its HELLO
    frame is not a well-formed HELLO)."""
    plain = _split(data, None)
    info = {"version_03": False, "role": None, "tags": 0, "hello_bytes": None,
            "hello_ext_bytes": 0, "ok": plain[3]}
    fs = plain[0]
    if not fs or fs[0][0] != HELLO:
        return plain[0], plain[1], info
    hello = hello_fields(fs[0][1])
    _, hj = _varint(data, 1)  # parsed once already by _split: cannot raise
    info["hello_bytes"] = hj + len(fs[0][1])
    if hello is None:
        # A HELLO frame whose body is not a well-formed HELLO: the capture is
        # corrupt, not a valid session (station Q28, #493 review).
        info["ok"] = False
        return plain[0], plain[1], info
    if not hello["ext_bytes"] or (0, 3) not in hello["versions"]:
        return plain[0], plain[1], info
    # This side offered 0.3. Try the caller's layout (OFFER untagged), then
    # the responder's; fall back to no tags (the peer did not take 0.3).
    tries = []
    if len(fs) > 1 and fs[1][0] == OFFER:
        tries.append(("caller", 2))
    tries.append(("responder", 1))
    for role, untagged in tries:
        got = _split(data, untagged)
        if got[3]:
            # A lone HELLO fits either layout: a caller whose capture was cut
            # before its OFFER looks like a responder, so give it no role.
            info.update(version_03=got[2] > 0 or len(got[0]) <= untagged,
                        role=role if len(got[0]) > 1 else None, tags=got[2],
                        hello_ext_bytes=hello["ext_bytes"], ok=True)
            return got[0], got[1], info
    # A 0.3 HELLO whose stream fits neither tagged layout: a parse error,
    # not a plain session.
    info["ok"] = False
    return plain[0], plain[1], info


def frames(data):
    """Split one captured stream into (type, body) frames, 0.3 tags dropped.

    Returns (frames, partial_tail_bytes): the bytes of a final frame that the
    capture cut off are counted, not parsed."""
    fs, tail, _ = split(data)
    return fs, tail


def _frame_len(body):
    """Bytes of a frame on the link without its tag: type, length, body."""
    n, out = len(body), 1
    while True:
        out += 1
        n >>= 7
        if not n:
            return out + len(body)


def auth_cost(paths):
    """What OCP 0.3 peer authentication added in these captured streams, by
    the role of the side that sent them (station #312). Per role: sessions,
    sessions_03, handshake_bytes (the HELLO's handshake fields plus the 2-byte
    0.3 entry in its version list), tags and tag_bytes (16 each), item_frames,
    item_frame_bytes and item_tag_bytes, and link_bytes (every byte of those
    sessions). A stream that does not parse counts in parse_errors only."""
    zero = {"sessions": 0, "sessions_03": 0, "handshake_bytes": 0, "tags": 0, "tag_bytes": 0,
            "item_frames": 0, "item_frame_bytes": 0, "item_tag_bytes": 0, "link_bytes": 0}
    out = {"caller": dict(zero), "responder": dict(zero), "unknown": dict(zero), "parse_errors": 0}
    for p in paths:
        with open(p, "rb") as f:
            data = f.read()
        if not data:
            continue
        fs, tail, info = split(data)
        if not info["ok"]:
            out["parse_errors"] += 1
            continue
        # A 0.3 stream without a role is a lone HELLO (split): either side.
        role = info["role"] or ("unknown" if info["version_03"] else
                                "caller" if len(fs) > 1 and fs[1][0] == OFFER else
                                "responder" if fs and fs[0][0] == HELLO else "unknown")
        r = out[role]
        r["sessions"] += 1
        r["link_bytes"] += len(data) - tail
        if not info["version_03"]:
            continue
        r["sessions_03"] += 1
        r["handshake_bytes"] += info["hello_ext_bytes"] + 2
        r["tags"] += info["tags"]
        r["tag_bytes"] += TAG_LEN * info["tags"]
        for t, body in fs:
            if t == ITEM:
                r["item_frames"] += 1
                r["item_frame_bytes"] += _frame_len(body)
                r["item_tag_bytes"] += TAG_LEN
    return out


def _parse_offer(body):
    n, i = _varint(body, 0)
    fps = []
    for _ in range(n or 0):
        fp = body[i:i + 16]
        if len(fp) != 16:
            raise ValueError("short OFFER")
        _, i = _varint(body, i + 16)  # size
        i += 2  # band, flags
        fps.append(bytes(fp))
    if n is None or i != len(body):
        raise ValueError("malformed OFFER")
    return fps


def _overlap(spans, lo, hi):
    """Bytes of [lo, hi) already covered by the merged list `spans`."""
    return sum(max(0, min(hi, b) - max(lo, a)) for a, b in spans)


def _add(spans, lo, hi):
    spans.append((lo, hi))
    spans.sort()
    merged = []
    for a, b in spans:
        if merged and a <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(merged[-1][1], b))
        else:
            merged.append((a, b))
    spans[:] = merged


def cut_item(raw):
    """(index, offset, data) of an ITEM frame that `raw`, the cut-off tail of
    a capture, starts with: the item data that arrived before the cut, never
    past the frame's own length (a 0.3 frame may be whole with its tag cut).
    None when the tail is not an ITEM, or was cut before its offset."""
    if not raw or raw[0] != ITEM:
        return None
    try:
        n, j = _varint(raw, 1)
        if n is None:
            return None
        body = raw[j:j + n]
        idx, i = _varint(body, 0)
        if idx is None:
            return None
        off, i = _varint(body, i)
    except ValueError:
        return None
    if off is None:
        return None
    return idx, off, body[i:]


def resent_item_bytes(paths):
    """Replay captured receiver streams in order; see the module docstring."""
    held = {}  # fingerprint -> merged [lo, hi) spans received, cut tails too
    whole = {}  # fingerprint -> merged [lo, hi) spans received in whole ITEMs
    res = {"sessions": 0, "item_bytes_received": 0, "unique_item_bytes_received": 0,
           "resent_item_bytes_received": 0, "resent_after_cut_bytes": 0,
           "cut_item_bytes_received": 0, "partial_frame_bytes": 0, "parse_errors": 0}

    def received(fp, off, n, cut):
        spans = held.setdefault(fp, [])
        again = _overlap(spans, off, off + n)
        res["item_bytes_received"] += n
        res["resent_item_bytes_received"] += again
        res["unique_item_bytes_received"] += n - again
        # Bytes held only from a cut tail, received again (station #556).
        res["resent_after_cut_bytes"] += again - _overlap(whole.get(fp, []), off, off + n)
        if cut:
            res["cut_item_bytes_received"] += n
        else:
            _add(whole.setdefault(fp, []), off, off + n)
        _add(spans, off, off + n)

    for p in paths:
        with open(p, "rb") as f:
            data = f.read()
        if not data:
            continue  # a refused or idle data connection
        res["sessions"] += 1
        fs, tail, info = split(data)
        if not info["ok"]:
            # A corrupt capture (a frame type OCP does not have, a length no
            # frame can have): a parse error for this capture, never an
            # aborted run (station #250). Its frames are not counted.
            res["parse_errors"] += 1
            continue
        res["partial_frame_bytes"] += tail
        offer = []
        for t, body in fs:
            try:
                if t == OFFER:
                    offer = _parse_offer(body)
                elif t == ITEM:
                    idx, i = _varint(body, 0)
                    off, i = _varint(body, i)
                    if idx is None or off is None or idx >= len(offer):
                        raise ValueError("ITEM outside OFFER")
                    received(offer[idx], off, len(body) - i, cut=False)
            except ValueError:
                res["parse_errors"] += 1
        cut = cut_item(data[len(data) - tail:]) if tail else None
        if cut and cut[0] < len(offer) and cut[2]:
            received(offer[cut[0]], cut[1], len(cut[2]), cut=True)
    return res
