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

A frame cut off by the end of a capture (link lost mid-frame) is not
delivered to the protocol, so its bytes are reported apart as
`partial_frame_bytes` and are not counted as received item bytes.
evidence_level=SIMULATOR.
"""
OFFER = 0x02
ITEM = 0x04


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


def frames(data):
    """Split one captured stream into (type, body) frames.

    Returns (frames, partial_tail_bytes): the bytes of a final frame that the
    capture cut off are counted, not parsed."""
    out = []
    i = 0
    while i < len(data):
        start = i
        t = data[i]
        n, j = _varint(data, i + 1)
        if n is None or j + n > len(data):
            return out, len(data) - start
        out.append((t, data[j:j + n]))
        i = j + n
    return out, 0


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


def resent_item_bytes(paths):
    """Replay captured receiver streams in order; see the module docstring."""
    held = {}  # fingerprint -> merged [lo, hi) spans already received
    res = {"sessions": 0, "item_bytes_received": 0, "unique_item_bytes_received": 0,
           "resent_item_bytes_received": 0, "partial_frame_bytes": 0, "parse_errors": 0}
    for p in paths:
        with open(p, "rb") as f:
            data = f.read()
        if not data:
            continue  # a refused or idle data connection
        res["sessions"] += 1
        fs, tail = frames(data)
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
                    n = len(body) - i
                    spans = held.setdefault(offer[idx], [])
                    again = _overlap(spans, off, off + n)
                    res["item_bytes_received"] += n
                    res["resent_item_bytes_received"] += again
                    res["unique_item_bytes_received"] += n - again
                    _add(spans, off, off + n)
            except ValueError:
                res["parse_errors"] += 1
    return res
