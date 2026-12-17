# SPDX-License-Identifier: AGPL-3.0-only
"""Versioned synthetic mail corpus for S0 runs (measurement plan §5.1).

Deterministic: the same CORPUS_VERSION and seed always give byte-identical
mails. All addresses are synthetic (*.invalid). No real user data.
"""
import base64
import hashlib
import lzma
import random

CORPUS_VERSION = "s0-corpus-1"

WORDS = ("the boat crew harbour weather anchor sail engine fuel water food "
         "radio station tomorrow morning evening wind swell course position "
         "repair spare part arrive leave port island reef current tide "
         "family friends message thanks please call when where how long "
         "battery solar charge watch night day week plan route forecast").split()


def _text(rng, nbytes):
    out, n = [], 0
    while n < nbytes:
        line = " ".join(rng.choice(WORDS) for _ in range(rng.randint(6, 12)))
        line = line[0].upper() + line[1:] + "."
        out.append(line)
        n += len(line) + 2
    return "\r\n".join(out)[:nbytes]


def _headers(rng, i, subject, extra=""):
    mid = "<%s.%d@s0.oceanmail.invalid>" % (hashlib.sha256(b"%d" % rng.random()).hexdigest()[:16], i)
    # Typical Internet-side cruft that uuxcomp's allowlist strips.
    cruft = "".join(
        "Received: from relay%d.example.invalid (relay%d.example.invalid [192.0.2.%d])\r\n"
        "\tby mx.example.invalid with ESMTPS id %s; Fri, 4 Dec 2026 12:%02d:00 +0000\r\n"
        % (k, k, k, hashlib.md5(b"%d%d" % (i, k)).hexdigest()[:12], k) for k in range(3))
    cruft += "X-Spam-Score: 0.1\r\nDKIM-Signature: v=1; a=rsa-sha256; d=example.invalid; s=k1; b=%s\r\n" % (
        base64.b64encode(rng.randbytes(180)).decode())
    return (cruft +
            "From: Shore Sender <shore%d@example.invalid>\r\n"
            "To: Boat Crew <crew@boat.oceanmail.invalid>\r\n"
            "Subject: %s\r\n"
            "Date: Fri, 4 Dec 2026 12:00:%02d +0000\r\n"
            "Message-ID: %s\r\n"
            "MIME-Version: 1.0\r\n%s" % (i, subject, i % 60, mid, extra))


def small(rng, i):
    body = _text(rng, 700)
    return (_headers(rng, i, "Short note %d" % i,
                     "Content-Type: text/plain; charset=utf-8\r\n") + "\r\n" + body + "\r\n").encode()


def medium(rng, i):
    new = _text(rng, 2500)
    quoted = "\r\n".join("> " + l for l in _text(rng, 6000).split("\r\n"))
    body = new + "\r\n\r\nOn Thu, 3 Dec 2026, crew wrote:\r\n" + quoted
    return (_headers(rng, i, "Re: plans %d" % i,
                     "Content-Type: text/plain; charset=utf-8\r\n") + "\r\n" + body + "\r\n").encode()


def attachment(rng, i):
    # 72 KiB of incompressible bytes (stands in for a JPEG/PDF), base64 in MIME.
    blob = base64.encodebytes(rng.randbytes(72 * 1024)).decode().replace("\n", "\r\n")
    text = _text(rng, 600)
    b = "s0-boundary-%d" % i
    body = ("--%s\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n%s\r\n"
            "--%s\r\nContent-Type: image/jpeg\r\nContent-Transfer-Encoding: base64\r\n"
            "Content-Disposition: attachment; filename=\"photo%d.jpg\"\r\n\r\n%s--%s--\r\n"
            % (b, text, b, i, blob, b))
    return (_headers(rng, i, "Photo %d" % i,
                     "Content-Type: multipart/mixed; boundary=\"%s\"\r\n" % b) + "\r\n" + body).encode()


WORKLOADS = {
    "small": lambda rng: [small(rng, 1)],
    "medium": lambda rng: [medium(rng, 2)],
    "attach": lambda rng: [attachment(rng, 3)],
    "burst20": lambda rng: [small(rng, 100 + k) for k in range(20)],
}


def workload(name, seed):
    rng = random.Random("%s/%s/%d" % (CORPUS_VERSION, name, seed))
    return WORKLOADS[name](rng)


KEEP = {h.lower() for h in (
    "From To Cc Bcc Reply-To Subject Date Message-ID In-Reply-To References MIME-Version "
    "Content-Type Content-Transfer-Encoding Content-Disposition Content-ID Content-Description").split()}


def uuxcomp_like(msg, strip_headers=True):
    """Emulation of HERMES uuxcomp's documented transform at the pinned
    revision: header allowlist (README "Header handling"), then xz preset
    9|EXTREME with CRC64 (xz_compression.c). The uuxcomp binary itself is NOT
    run in S0; this is the size model only.

    With `strip_headers=False` every header is kept: the same xz settings
    on the same full message the Station compresses, which is the
    like-for-like baseline for a v2 item (station #264)."""
    head, sep, body = msg.partition(b"\r\n\r\n")
    if strip_headers:
        kept, cur = [], None
        for line in head.split(b"\r\n"):
            if line[:1] in (b" ", b"\t"):
                if cur is not None and cur[0]:
                    cur[1].append(line)
                continue
            name = line.split(b":", 1)[0].strip().lower().decode(errors="replace")
            cur = (name in KEEP or name.startswith("chat-"), [line])
            kept.append(cur)
        head = b"\r\n".join(b"\r\n".join(c[1]) for c in kept if c[0])
    stripped = head + sep + body.rstrip() + b"\r\n"
    return lzma.compress(stripped, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64,
                         preset=9 | lzma.PRESET_EXTREME)


def _varint(b, pos):
    """An xz multibyte integer at `pos`: (value, next position)."""
    v = shift = 0
    while True:
        c = b[pos]
        pos += 1
        v |= (c & 0x7F) << shift
        shift += 7
        if not c & 0x80:
            return v, pos


XZ_CHECK_BYTES = {0: 0, 1: 4, 4: 8, 10: 32}


def xz_container_bytes(stream):
    """Bytes of a one-block .xz stream that are not LZMA2 data: stream
    header and footer, block header, block padding, check and index.
    Read from the stream itself, so it is exact for any encoder (the
    Station's bundled liblzma included)."""
    if stream[:6] != b"\xfd7zXZ\0" or stream[-2:] != b"YZ":
        raise ValueError("not an xz stream")
    check = XZ_CHECK_BYTES[stream[7] & 0x0F]
    backward = (int.from_bytes(stream[-8:-4], "little") + 1) * 4
    index = stream[-12 - backward:-12]
    if index[:1] != b"\0":
        raise ValueError("no xz index before the footer")
    records, pos = _varint(index, 1)
    if records != 1:
        raise ValueError("expected one xz block, found %d" % records)
    unpadded, _ = _varint(index, pos)
    block_header = (stream[12] + 1) * 4
    return len(stream) - (unpadded - block_header - check)


def shared_precompress(msg):
    """Shared pre-compression used across arms (plan §5.1): xz preset 6, no
    header stripping. Separates protocol efficiency from compressor choice."""
    return lzma.compress(msg, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC32, preset=6)


# --- Station mail items (station #111, ADR-014) --------------------------------
# A Python model of `oceanmail-ocp enqueue` (src/bin/oceanmail-ocp.rs): the
# item layout, the v2 xz settings and the "v2 only when smaller" rule. Used by
# `summarize.py --items` (gate CMP-7) and test_corpus.py (CMP-1, CMP-2).
# Python's lzma links the host liblzma, not the bundled one the Station pins,
# so v2 sizes here may differ from the Station's by a few bytes;
# `summarize.py --items --ocp-bin` measures the Station binary itself.

ITEM_SENDER = "shore@example.invalid"
ITEM_RCPTS = ("crew@boat.oceanmail.invalid",)
ITEM_MAGIC = {1: "OCEANMAIL-MAIL 1", 2: "OCEANMAIL-MAIL 2"}


def xz_station(msg):
    """The Station's v2 body: one xz stream, preset 9|EXTREME, CRC64, every
    header kept (unlike uuxcomp_like, which strips headers first)."""
    return lzma.compress(msg, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64,
                         preset=9 | lzma.PRESET_EXTREME)


def mail_item(msg, version, sender=ITEM_SENDER, rcpts=ITEM_RCPTS):
    """An OCP mail item: magic line, `from`, one `rcpt` per recipient, an
    empty line, then the message (v1) or its xz stream (v2)."""
    head = "%s\nfrom %s\n" % (ITEM_MAGIC[version], sender or "<>")
    head += "".join("rcpt %s\n" % r for r in rcpts) + "\n"
    return head.encode() + (msg if version == 1 else xz_station(msg))


def station_item(msg, sender=ITEM_SENDER, rcpts=ITEM_RCPTS):
    """What `enqueue` queues: v2 when it is smaller than v1, otherwise v1."""
    v1 = mail_item(msg, 1, sender, rcpts)
    v2 = mail_item(msg, 2, sender, rcpts)
    return v2 if len(v2) < len(v1) else v1


def parse_item(item):
    """(version, sender, recipients, message) of a v1 or v2 mail item. A v2
    body must be exactly one xz stream with nothing after it."""
    head, sep, body = item.partition(b"\n\n")
    if not sep:
        raise ValueError("no empty line after the item header")
    lines = head.decode().split("\n")
    version = {v: k for k, v in ITEM_MAGIC.items()}.get(lines[0])
    if version is None:
        raise ValueError("unknown magic %r" % lines[0])
    if len(lines) < 3 or not lines[1].startswith("from "):
        raise ValueError("bad item header")
    if not all(l.startswith("rcpt ") for l in lines[2:]):
        raise ValueError("bad rcpt line")
    sender, rcpts = lines[1][5:], tuple(l[5:] for l in lines[2:])
    if version == 1:
        return version, sender, rcpts, body
    d = lzma.LZMADecompressor(format=lzma.FORMAT_XZ)
    msg = d.decompress(body)
    if not d.eof or d.unused_data:
        raise ValueError("v2 body is not exactly one xz stream")
    return version, sender, rcpts, msg


def all_messages(seeds=range(1, 6), workloads=None):
    """(workload, seed, index, message) for every mail of `s0-corpus-1` over
    the given seeds."""
    for w in workloads or sorted(WORKLOADS):
        for s in seeds:
            for i, m in enumerate(workload(w, s)):
                yield w, s, i, m


if __name__ == "__main__":
    for w in WORKLOADS:
        ms = workload(w, 1)
        raw = sum(len(m) for m in ms)
        ux = sum(len(uuxcomp_like(m)) for m in ms)
        sp = sum(len(shared_precompress(m)) for m in ms)
        print("%-8s n=%2d raw=%7d uuxcomp_like=%7d shared_xz=%7d" % (w, len(ms), raw, ux, sp))
