#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""OCP 0.1 (OceanMail Custody Protocol) prototype for the S0 simulator.

Wire format: oceanmail-project docs/specifications/ocp-draft.md (ADR-014).
The prototype announces version 0.1. Lab use only.

  ocp.py send --tnc-port P --mycall A --peer B --queue DIR --state DIR
      One caller session over Mercury (via mercury_tnc.py call). Offers every
      file in --queue, sends what the peer wants, records custody. Exit 0 when
      every offered item got custody, 1 when some did not, 2 when the session
      broke or the peer was malformed (ERROR 4 sent), 3 when no session, 5
      when refused (ERROR received, or ERROR 1/2 sent).

  ocp.py recv --store DIR --station NAME
      Responder for one session on stdin/stdout (run under
      `mercury_tnc.py listen -- ocp.py recv ...`). --accept-bands limits the
      bands it takes (default all); a hello or offered item of another band
      gets ERROR 3. Malformed input (bad framing, index outside the OFFER,
      bytes outside the item) gets ERROR 4 and the session closes.

No retransmission, no fragmentation, no per-message acks: in-session
reliability is Mercury's ARQ. Guard timers only end a stuck session.
"""
import argparse
import hashlib
import json
import os
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
MAGIC = b"OCP"
VERSIONS = [(0, 1)]  # OCP 0.1 (prototype); 1.0 = first owner-declared finished version
CHUNK = 8192

HELLO, OFFER, WANT, ITEM, END, CUSTODY, BYE, ERROR = 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x0F
NAMES = {HELLO: "HELLO", OFFER: "OFFER", WANT: "WANT", ITEM: "ITEM", END: "END", CUSTODY: "CUSTODY",
         BYE: "BYE", ERROR: "ERROR"}


class ProtocolError(Exception):
    pass


# --- encoding ---------------------------------------------------------------

def uvarint(n):
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)


class Reader:
    def __init__(self, buf):
        self.b, self.i = buf, 0

    def u8(self):
        if self.i >= len(self.b):
            raise ProtocolError("short message")
        v = self.b[self.i]
        self.i += 1
        return v

    def varint(self):
        shift = v = 0
        while True:
            c = self.u8()
            v |= (c & 0x7F) << shift
            if not c & 0x80:
                return v
            shift += 7
            if shift > 63:
                raise ProtocolError("varint too long")

    def raw(self, n):
        if self.i + n > len(self.b):
            raise ProtocolError("short message")
        v = self.b[self.i:self.i + n]
        self.i += n
        return v

    def str(self):
        return self.raw(self.varint()).decode()

    def rest(self):
        v = self.b[self.i:]
        self.i = len(self.b)
        return v


def msg(t, body=b""):
    return bytes([t]) + uvarint(len(body)) + body


def read_exact(f, n):
    buf = bytearray()
    while len(buf) < n:
        d = f.read(n - len(buf))
        if not d:
            return None
        buf += d
    return bytes(buf)


def read_msg(f):
    t = f.read(1)
    if not t:
        return None, None
    shift = n = 0
    while True:
        c = f.read(1)
        if not c:
            return None, None
        n |= (c[0] & 0x7F) << shift
        if not c[0] & 0x80:
            break
        shift += 7
        if shift > 63:
            raise ProtocolError("length varint too long")
    body = read_exact(f, n) if n else b""
    if body is None:
        return None, None
    return t[0], body


def fingerprint(data):
    return hashlib.sha256(data).digest()[:16]


def hello(station, band, sealing):
    s = station.encode()
    return msg(HELLO, MAGIC + bytes([len(VERSIONS)] + [x for v in VERSIONS for x in v]) + uvarint(0) + uvarint(len(s)) + s +
               bytes([band, sealing]))


def parse_hello(body):
    r = Reader(body)
    if r.raw(3) != MAGIC:
        raise ProtocolError("bad magic")
    vers = [(r.u8(), r.u8()) for _ in range(r.u8())]
    caps = [r.varint() for _ in range(r.varint())]
    return {"versions": vers, "caps": caps, "station": r.str(), "band": r.u8(), "sealing": r.u8()}


def common_version(theirs):
    both = set(VERSIONS) & set(theirs)
    return max(both) if both else None


def log(role, m):
    sys.stderr.write("[ocp %s %s] %s\n" % (role, time.strftime("%H:%M:%S"), m))
    sys.stderr.flush()


def jlog(path, rec):
    rec["ts"] = round(time.time(), 3)
    with open(path, "a") as f:
        f.write(json.dumps(rec) + "\n")
        f.flush()
        os.fsync(f.fileno())


# --- responder --------------------------------------------------------------

class Store:
    """Durable item store keyed by fingerprint. Partial items survive a
    broken session as <fp>.part and are resumed from their stored length."""

    def __init__(self, d):
        self.d = d
        os.makedirs(d, exist_ok=True)

    def path(self, fp, part=False):
        return os.path.join(self.d, fp.hex() + (".part" if part else ""))

    def complete(self, fp):
        return os.path.exists(self.path(fp))

    def have(self, fp):
        try:
            return os.path.getsize(self.path(fp, True))
        except OSError:
            return 0

    def write(self, fp, offset, data):
        p = self.path(fp, True)
        with open(p, "r+b" if os.path.exists(p) else "wb") as f:
            if offset > os.fstat(f.fileno()).st_size:
                raise ProtocolError("gap in item")
            f.seek(offset)
            f.write(data)
            f.truncate(offset + len(data))
            f.flush()
            os.fsync(f.fileno())

    def finish(self, fp, size):
        p = self.path(fp, True)
        if size == 0 and not os.path.exists(p):
            # a zero-length item has no ITEM bytes, so no partial file yet
            with open(p, "wb") as f:
                os.fsync(f.fileno())
        with open(p, "rb") as f:
            data = f.read()
        if len(data) != size or fingerprint(data) != fp:
            os.unlink(p)
            return 1
        os.rename(p, self.path(fp))
        dfd = os.open(self.d, os.O_RDONLY)
        os.fsync(dfd)
        os.close(dfd)
        return 0


class PeerError(Exception):
    """The peer sent ERROR; carries its code."""

    def __init__(self, code, reason):
        super().__init__("peer error %d: %s" % (code, reason))
        self.code = code


class Refused(Exception):
    """This side refuses the session with an ERROR code other than 4."""

    def __init__(self, code, reason):
        super().__init__(reason)
        self.code = code


E_NO_VERSION, E_SEALING, E_BAND, E_MALFORMED = 1, 2, 3, 4


def error_msg(code, reason=""):
    r = reason.encode()[:200]
    return msg(ERROR, bytes([code]) + uvarint(len(r)) + r)


def parse_error(body):
    r = Reader(body)
    code = r.u8()
    try:
        reason = r.str()
    except (ProtocolError, UnicodeDecodeError):
        reason = ""
    return code, reason


def parse_offer(body):
    r = Reader(body)
    offer = []
    for _ in range(r.varint()):
        fp = bytes(r.raw(16))
        size = r.varint()
        band = r.u8()
        flags = r.u8()
        offer.append((fp, size, band, flags))
    if r.i != len(r.b):
        raise ProtocolError("trailing bytes in OFFER")
    return offer


def parse_want(body, sizes):
    """WANT against the caller's own OFFER: every index must be in the offer,
    every start inside the item (start == size is an empty tail, allowed)."""
    r = Reader(body)
    want = []
    for _ in range(r.varint()):
        i = r.varint()
        if i >= len(sizes):
            raise ProtocolError("WANT index %d outside OFFER of %d" % (i, len(sizes)))
        ranges = []
        for _ in range(r.varint()):
            start, length = r.varint(), r.varint()
            if start > sizes[i] or start + length > sizes[i]:
                raise ProtocolError("WANT range %d+%d outside item %d of %d bytes" % (start, length, i, sizes[i]))
            ranges.append((start, length))
        want.append((i, ranges))
    if r.i != len(r.b):
        raise ProtocolError("trailing bytes in WANT")
    return want


def parse_custody(body, n_offered):
    r = Reader(body)
    recs = []
    for _ in range(r.varint()):
        i = r.varint()
        if i >= n_offered:
            raise ProtocolError("CUSTODY index %d outside OFFER of %d" % (i, n_offered))
        st = r.u8()
        if st not in (0, 1, 2):
            raise ProtocolError("CUSTODY status %d unknown" % st)
        recs.append((i, st))
    if r.i != len(r.b):
        raise ProtocolError("trailing bytes in CUSTODY")
    return recs


def parse_bands(s):
    bands = {int(x) for x in s.split(",") if x.strip() != ""}
    if not bands <= {0, 1, 2, 3}:
        raise ValueError("bands are 0-3")
    return bands


# --- responder --------------------------------------------------------------

def responder_session(inp, out, store, station, band, sealing, accept_bands, clog):
    """One responder session over byte streams. Returns an exit code:
    0 done, 2 link closed mid-session, 4 malformed (ERROR 4 sent),
    5 refused (ERROR 1/2/3 sent)."""

    def send(b):
        out.write(b)
        out.flush()

    try:
        return _responder(inp, send, store, station, band, sealing, accept_bands, clog)
    except Refused as e:
        log("recv", "refused (ERROR %d): %s" % (e.code, e))
        send(error_msg(e.code, str(e)))
        return 5
    except (ProtocolError, UnicodeDecodeError) as e:
        log("recv", "malformed (ERROR 4): %s" % e)
        try:
            send(error_msg(E_MALFORMED, str(e)))
        except OSError:
            pass
        return 4


def _responder(inp, send, store, station, band, sealing, accept_bands, clog):
    t, body = read_msg(inp)
    if t is None:
        log("recv", "link closed before hello")
        return 2
    if t != HELLO:
        raise ProtocolError("expected HELLO, got %s" % NAMES.get(t, t))
    peer = parse_hello(body)
    v = common_version(peer["versions"])
    if v is None:
        raise Refused(E_NO_VERSION, "no common version")
    if peer["sealing"] != sealing:
        raise Refused(E_SEALING, "sealing mismatch")
    if peer["band"] > 3:
        raise ProtocolError("band %d outside 0-3" % peer["band"])
    if peer["band"] not in accept_bands:
        raise Refused(E_BAND, "band %d refused" % peer["band"])
    t, body = read_msg(inp)
    if t is None:
        log("recv", "link closed before offer")
        return 2
    if t != OFFER:
        raise ProtocolError("expected OFFER, got %s" % NAMES.get(t, t))
    offer = parse_offer(body)
    for fp, size, iband, flags in offer:
        # the session carries one band (hello); an item of another band,
        # or of a band this station does not accept, refuses the session
        if iband != peer["band"] or iband not in accept_bands:
            raise Refused(E_BAND, "item band %d refused in a band %d session" % (iband, peer["band"]))
    already, want, refused = [], [], []
    dups = {}  # index wanted -> later offer indices with the same fingerprint
    first_of = {}  # fingerprint -> first offer index that carries it
    for i, (fp, size, iband, flags) in enumerate(offer):
        if fp in first_of and offer[i] != offer[first_of[fp]]:
            # rule 4: same fingerprint with a different size, band or flags:
            # the later entry is refused (CUSTODY 2), never wanted
            refused.append(i)
            continue
        first_of.setdefault(fp, i)
        if not store.complete(fp) and store.have(fp) >= size:
            # every byte arrived but the session broke before verification
            st = store.finish(fp, size)
            jlog(clog, {"peer": peer["station"], "fp": fp.hex(), "status": st, "late_verify": True})
        if store.complete(fp):
            already.append(i)
        elif any(fp == offer[j][0] for j, _ in want):
            # same item offered twice: want it once, give custody to every
            # index that carries it once it is verified
            first = next(j for j, _ in want if offer[j][0] == fp)
            dups.setdefault(first, []).append(i)
            continue
        else:
            want.append((i, store.have(fp)))
    resp = hello(station, band, sealing)
    if already or refused:
        early = sorted([(i, 0) for i in already] + [(i, 2) for i in refused])
        resp += msg(CUSTODY, uvarint(len(early)) + b"".join(uvarint(i) + bytes([st]) for i, st in early))
        for i in already:
            jlog(clog, {"peer": peer["station"], "fp": offer[i][0].hex(), "status": 0, "repeat": True})
        for i in refused:
            jlog(clog, {"peer": peer["station"], "fp": offer[i][0].hex(), "status": 2, "conflicting_duplicate": True})
    resp += msg(WANT, uvarint(len(want)) + b"".join(uvarint(i) + uvarint(1) + uvarint(off) + uvarint(0)
                                                      for i, off in want))
    send(resp)
    log("recv", "peer %s v%d.%d band %d offer=%d already=%d want=%d" % (
        peer["station"], v[0], v[1], peer["band"], len(offer), len(already), len(want)))
    got = {i: off for i, off in want}
    done = []
    while True:
        t, body = read_msg(inp)
        if t is None:
            log("recv", "link closed mid-session; partial items kept")
            return 2
        if t == ITEM:
            r = Reader(body)
            i = r.varint()
            off = r.varint()
            data = r.rest()
            if i >= len(offer):
                raise ProtocolError("ITEM index %d outside OFFER of %d" % (i, len(offer)))
            if i not in got:
                raise ProtocolError("ITEM %d was not wanted or is complete" % i)
            if off != got[i]:
                raise ProtocolError("ITEM %d offset %d, expected %d" % (i, off, got[i]))
            size = offer[i][1]
            if not data or off + len(data) > size:
                raise ProtocolError("ITEM %d bytes %d+%d outside item of %d bytes" % (i, off, len(data), size))
            store.write(offer[i][0], off, data)
            got[i] = off + len(data)
            if got[i] == size:
                st = store.finish(offer[i][0], size)
                done.append((i, st))
                done.extend((j, st) for j in dups.get(i, []))
                del got[i]
                jlog(clog, {"peer": peer["station"], "fp": offer[i][0].hex(), "status": st})
        elif t == END:
            if body:
                raise ProtocolError("END with a body")
            break
        elif t == ERROR:
            code, reason = parse_error(body)
            log("recv", "peer error %d: %s" % (code, reason))
            return 5
        else:
            raise ProtocolError("unexpected %s" % NAMES.get(t, t))
    send(msg(CUSTODY, uvarint(len(done)) + b"".join(uvarint(i) + bytes([st]) for i, st in done)))
    log("recv", "custody sent for %d items" % len(done))
    t, body = read_msg(inp)
    log("recv", "closing (%s)" % NAMES.get(t, "EOF"))
    return 0


def do_recv(a):
    store = Store(a.store)
    clog = os.path.join(a.store, "..", "custody-given.jsonl")
    return responder_session(sys.stdin.buffer, sys.stdout.buffer, store, a.station, a.band, a.sealing,
                             parse_bands(a.accept_bands), clog)


# --- caller -----------------------------------------------------------------

def caller_session(inp, out, items, station, band, sealing, on_custody, state=None):
    """One caller session over byte streams. `items` are dicts with data and
    fp; on_custody(index, status) is called for each custody record. Returns
    0 every item has custody, 1 some have not, 2 session broke or the peer
    was malformed (ERROR 4 sent), 3 no session, 5 refused by the peer or by
    us (ERROR received or ERROR 1/2 sent)."""
    state = state if state is not None else {}
    custody = {}

    def rx():
        t, body = read_msg(inp)
        state["last_rx"] = time.time()
        return t, body

    def record(body):
        for i, st in parse_custody(body, len(items)):
            custody[i] = st
            on_custody(i, st)

    def peer_error(body):
        code, reason = parse_error(body)
        raise PeerError(code, reason)

    try:
        out.write(hello(station, band, sealing) +
                  msg(OFFER, uvarint(len(items)) + b"".join(it["fp"] + uvarint(len(it["data"])) +
                                                             bytes([band, 0]) for it in items)))
        out.flush()
        state["phase"] = "hello"
        t, body = rx()
        if t is None:
            log("send", "no session (connect failed or link lost before hello)")
            return 3
        if t == ERROR:
            peer_error(body)
        if t != HELLO:
            raise ProtocolError("expected HELLO, got %s" % NAMES.get(t, t))
        peer = parse_hello(body)
        v = common_version(peer["versions"])
        if v is None:
            raise Refused(E_NO_VERSION, "no common version")
        if peer["sealing"] != sealing:
            raise Refused(E_SEALING, "sealing mismatch")
        state["phase"] = "want"
        while True:
            t, body = rx()
            if t is None:
                return 2
            if t == CUSTODY:
                record(body)
            elif t == WANT:
                want = parse_want(body, [len(it["data"]) for it in items])
                break
            elif t == ERROR:
                peer_error(body)
            else:
                raise ProtocolError("unexpected %s" % NAMES.get(t, t))
        state["phase"] = "items"
        buf = bytearray()
        for i, ranges in want:
            data = items[i]["data"]
            for start, length in ranges:
                end = len(data) if length == 0 else start + length
                for o in range(start, end, CHUNK):
                    buf += msg(ITEM, uvarint(i) + uvarint(o) + data[o:min(end, o + CHUNK)])
        buf += msg(END)
        out.write(bytes(buf))
        out.flush()
        log("send", "v%d.%d: %d wanted, %d bytes framed" % (v[0], v[1], len(want), len(buf)))
        state["phase"] = "custody"
        state["last_rx"] = time.time()
        t, body = rx()
        if t == CUSTODY:
            record(body)
        elif t == ERROR:
            peer_error(body)
        elif t is not None:
            raise ProtocolError("expected CUSTODY, got %s" % NAMES.get(t, t))
        if t is not None:
            out.write(msg(BYE))
            out.flush()
        return 0 if all(custody.get(i) == 0 for i in range(len(items))) else 1
    except PeerError as e:
        log("send", str(e))
        return 5
    except Refused as e:
        log("send", "refused (ERROR %d): %s" % (e.code, e))
        _try_send(out, error_msg(e.code, str(e)))
        return 5
    except (ProtocolError, UnicodeDecodeError) as e:
        log("send", "malformed peer (ERROR 4): %s" % e)
        _try_send(out, error_msg(E_MALFORMED, str(e)))
        return 2
    except BrokenPipeError as e:
        log("send", "session ended: %s" % e)
        return 2


def _try_send(out, b):
    try:
        out.write(b)
        out.flush()
    except (OSError, ValueError):
        pass


def do_send(a):
    os.makedirs(a.state, exist_ok=True)
    clog = os.path.join(a.state, "custody-received.jsonl")
    names = sorted(f for f in os.listdir(a.queue) if not f.startswith("."))
    items = []
    for n in names:
        data = open(os.path.join(a.queue, n), "rb").read()
        items.append({"name": n, "data": data, "fp": fingerprint(data)})
    if not items:
        return 0
    # Link progress from the modem adapter: touched whenever the peer's ARQ
    # confirms bytes. Lab-side only; nothing of it goes on the wire.
    progress_file = os.path.join(a.state, "link-progress")
    try:
        os.unlink(progress_file)
    except OSError:
        pass
    proc = subprocess.Popen([sys.executable, os.path.join(HERE, "mercury_tnc.py"), "call", "--port",
                             str(a.tnc_port), "--mycall", a.mycall, "--peer", a.peer,
                             "--connect-attempts", str(a.connect_attempts),
                             "--progress-file", progress_file],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=open(a.tnc_log, "a"),
                            bufsize=0)
    inp, out = proc.stdout, proc.stdin
    custody = {}
    state = {"last_rx": time.time(), "phase": "hello"}

    def last_progress():
        try:
            return os.path.getmtime(progress_file)
        except OSError:
            return 0.0

    def guard():
        # End the session only when the link itself has stalled: no OCP
        # message from the peer AND no bytes confirmed by the peer's ARQ for
        # guard_s. During a long ITEM stream the peer sends no OCP message
        # until CUSTODY, so peer silence alone is not a dead link.
        while proc.poll() is None:
            if time.time() - max(state["last_rx"], last_progress()) > a.guard_s:
                log("send", "guard timeout in phase %s (no peer message or link progress for %ds); "
                    "ending session" % (state["phase"], a.guard_s))
                try:
                    out.close()
                except OSError:
                    pass
                time.sleep(200)
                if proc.poll() is None:
                    proc.kill()
                return
            time.sleep(1)
    threading.Thread(target=guard, daemon=True).start()

    def on_custody(i, st):
        custody[i] = st
        jlog(clog, {"name": items[i]["name"], "fp": items[i]["fp"].hex(), "status": st})

    try:
        rc = caller_session(inp, out, items, a.mycall, a.band, a.sealing, on_custody, state)
    finally:
        try:
            out.close()
        except OSError:
            pass
        try:
            proc.wait(timeout=400)
        except subprocess.TimeoutExpired:
            proc.kill()
    for i, st in custody.items():
        if st == 0:
            os.makedirs(a.sent, exist_ok=True)
            src = os.path.join(a.queue, items[i]["name"])
            if os.path.exists(src):
                os.rename(src, os.path.join(a.sent, items[i]["name"]))
    log("send", "custody %d/%d rc=%d" % (sum(1 for s in custody.values() if s == 0), len(items), rc))
    return rc


def main():
    p = argparse.ArgumentParser()
    sub = p.add_subparsers(dest="mode", required=True)
    s = sub.add_parser("send")
    s.add_argument("--tnc-port", type=int, required=True)
    s.add_argument("--mycall", required=True)
    s.add_argument("--peer", required=True)
    s.add_argument("--queue", required=True)
    s.add_argument("--sent", required=True)
    s.add_argument("--state", required=True)
    s.add_argument("--tnc-log", default="/dev/null")
    s.add_argument("--band", type=int, default=1, choices=range(4))
    s.add_argument("--sealing", type=int, default=0, choices=(0, 1))
    s.add_argument("--guard-s", type=int, default=900)
    s.add_argument("--connect-attempts", type=int, default=3)
    r = sub.add_parser("recv")
    r.add_argument("--store", required=True)
    r.add_argument("--station", required=True)
    r.add_argument("--band", type=int, default=1, choices=range(4))
    r.add_argument("--sealing", type=int, default=0, choices=(0, 1))
    r.add_argument("--accept-bands", default="0,1,2,3",
                   help="comma list of bands this responder accepts; others get ERROR 3 (band refused)")
    a = p.parse_args()
    try:
        sys.exit(do_send(a) if a.mode == "send" else do_recv(a))
    except ProtocolError as e:
        log(a.mode, "protocol error: %s" % e)
        sys.exit(4)


if __name__ == "__main__":
    main()
