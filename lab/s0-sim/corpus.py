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


def uuxcomp_like(msg):
    """Emulation of HERMES uuxcomp's documented transform at the pinned
    revision: header allowlist (README "Header handling"), then xz preset
    9|EXTREME with CRC64 (xz_compression.c). The uuxcomp binary itself is NOT
    run in S0; this is the size model only."""
    head, sep, body = msg.partition(b"\r\n\r\n")
    kept, cur = [], None
    for line in head.split(b"\r\n"):
        if line[:1] in (b" ", b"\t"):
            if cur is not None and cur[0]:
                cur[1].append(line)
            continue
        name = line.split(b":", 1)[0].strip().lower().decode(errors="replace")
        cur = (name in KEEP or name.startswith("chat-"), [line])
        kept.append(cur)
    newhead = b"\r\n".join(b"\r\n".join(c[1]) for c in kept if c[0])
    stripped = newhead + sep + body.rstrip() + b"\r\n"
    return lzma.compress(stripped, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC64,
                         preset=9 | lzma.PRESET_EXTREME)


def shared_precompress(msg):
    """Shared pre-compression used across arms (plan §5.1): xz preset 6, no
    header stripping. Separates protocol efficiency from compressor choice."""
    return lzma.compress(msg, format=lzma.FORMAT_XZ, check=lzma.CHECK_CRC32, preset=6)


if __name__ == "__main__":
    for w in WORKLOADS:
        ms = workload(w, 1)
        raw = sum(len(m) for m in ms)
        ux = sum(len(uuxcomp_like(m)) for m in ms)
        sp = sum(len(shared_precompress(m)) for m in ms)
        print("%-8s n=%2d raw=%7d uuxcomp_like=%7d shared_xz=%7d" % (w, len(ms), raw, ux, sp))
