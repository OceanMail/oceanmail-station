#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""OCP 0.1 (OceanMail Custody Protocol) prototype for the S0 simulator.

Wire format: oceanmail-project docs/specifications/ocp-draft.md (ADR-014).
The prototype announces version 0.1. Lab use only.

  ocp.py send --tnc-port P --mycall A --peer B --queue DIR --state DIR
      One caller session over Mercury (via mercury_tnc.py call). Offers every
      file in --queue, sends what the peer wants, records custody. Exit 0 when
      every offered item got custody, 1 when some did not, 3 when no session.

  ocp.py recv --store DIR --station NAME
      Responder for one session on stdin/stdout (run under
      `mercury_tnc.py listen -- ocp.py recv ...`).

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
        data = open(p, "rb").read()
        if len(data) != size or fingerprint(data) != fp:
            os.unlink(p)
            return 1
        os.rename(p, self.path(fp))
        dfd = os.open(self.d, os.O_RDONLY)
        os.fsync(dfd)
        os.close(dfd)
        return 0


def do_recv(a):
    inp, out = sys.stdin.buffer, sys.stdout.buffer
    store = Store(a.store)
    clog = os.path.join(a.store, "..", "custody-given.jsonl")

    def send(b):
        out.write(b)
        out.flush()

    t, body = read_msg(inp)
    if t != HELLO:
        log("recv", "no hello (%s)" % t)
        return 4
    peer = parse_hello(body)
    v = common_version(peer["versions"])
    if v is None:
        send(msg(ERROR, bytes([1]) + uvarint(0)))
        return 5
    if peer["sealing"] != a.sealing:
        send(msg(ERROR, bytes([2]) + uvarint(0)))
        return 5
    t, body = read_msg(inp)
    if t != OFFER:
        log("recv", "no offer (%s)" % t)
        return 4
    r = Reader(body)
    offer = []
    for _ in range(r.varint()):
        fp = r.raw(16)
        size = r.varint()
        band = r.u8()
        flags = r.u8()
        offer.append((fp, size, band, flags))
    already, want = [], []
    for i, (fp, size, band, flags) in enumerate(offer):
        if not store.complete(fp) and store.have(fp) >= size:
            # every byte arrived but the session broke before verification
            st = store.finish(fp, size)
            jlog(clog, {"peer": peer["station"], "fp": fp.hex(), "status": st, "late_verify": True})
        if store.complete(fp):
            already.append(i)
        else:
            want.append((i, store.have(fp)))
    resp = hello(a.station, a.band, a.sealing)
    if already:
        resp += msg(CUSTODY, uvarint(len(already)) + b"".join(uvarint(i) + bytes([0]) for i in already))
        for i in already:
            jlog(clog, {"peer": peer["station"], "fp": offer[i][0].hex(), "status": 0, "repeat": True})
    resp += msg(WANT, uvarint(len(want)) + b"".join(uvarint(i) + uvarint(1) + uvarint(off) + uvarint(0)
                                                      for i, off in want))
    send(resp)
    log("recv", "peer %s v%d.%d offer=%d already=%d want=%d" % (peer["station"], v[0], v[1], len(offer), len(already),
                                                            len(want)))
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
            if i not in got or off != got[i]:
                raise ProtocolError("unexpected item bytes %d@%d" % (i, off))
            store.write(offer[i][0], off, data)
            got[i] = off + len(data)
            if got[i] == offer[i][1]:
                st = store.finish(offer[i][0], offer[i][1])
                done.append((i, st))
                jlog(clog, {"peer": peer["station"], "fp": offer[i][0].hex(), "status": st})
        elif t == END:
            break
        else:
            raise ProtocolError("unexpected %s" % NAMES.get(t, t))
    send(msg(CUSTODY, uvarint(len(done)) + b"".join(uvarint(i) + bytes([st]) for i, st in done)))
    log("recv", "custody sent for %d items" % len(done))
    t, body = read_msg(inp)
    log("recv", "closing (%s)" % NAMES.get(t, "EOF"))
    return 0


# --- caller -----------------------------------------------------------------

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

    def rx():
        t, body = read_msg(inp)
        state["last_rx"] = time.time()
        return t, body

    def record(body):
        r = Reader(body)
        for _ in range(r.varint()):
            i = r.varint()
            st = r.u8()
            custody[i] = st
            jlog(clog, {"name": items[i]["name"], "fp": items[i]["fp"].hex(), "status": st})

    rc = 1
    try:
        out.write(hello(a.mycall, a.band, a.sealing) +
                  msg(OFFER, uvarint(len(items)) + b"".join(it["fp"] + uvarint(len(it["data"])) +
                                                             bytes([a.band, 0]) for it in items)))
        out.flush()
        t, body = rx()
        if t is None:
            log("send", "no session (connect failed or link lost before hello)")
            return 3
        if t == ERROR:
            log("send", "peer error %r" % body)
            return 5
        if t != HELLO:
            raise ProtocolError("expected HELLO, got %s" % t)
        peer = parse_hello(body)
        v = common_version(peer["versions"])
        if v is None or peer["sealing"] != a.sealing:
            out.write(msg(ERROR, bytes([1 if v is None else 2]) + uvarint(0)))
            return 5
        state["phase"] = "want"
        want = []
        while True:
            t, body = rx()
            if t is None:
                return 2
            if t == CUSTODY:
                record(body)
            elif t == WANT:
                r = Reader(body)
                for _ in range(r.varint()):
                    i = r.varint()
                    ranges = [(r.varint(), r.varint()) for _ in range(r.varint())]
                    want.append((i, ranges))
                break
            else:
                raise ProtocolError("unexpected %s" % NAMES.get(t, t))
        state["phase"] = "items"
        buf = bytearray()
        for i, ranges in want:
            data = items[i]["data"]
            for start, length in ranges:
                end = len(data) if length == 0 else min(len(data), start + length)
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
        elif t is not None:
            raise ProtocolError("expected CUSTODY, got %s" % NAMES.get(t, t))
        if t is not None:
            out.write(msg(BYE))
            out.flush()
        rc = 0 if all(custody.get(i) == 0 for i in range(len(items))) else 1
    except (BrokenPipeError, ProtocolError) as e:
        log("send", "session ended: %s" % e)
        rc = 2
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
    s.add_argument("--band", type=int, default=1)
    s.add_argument("--sealing", type=int, default=0)
    s.add_argument("--guard-s", type=int, default=900)
    s.add_argument("--connect-attempts", type=int, default=3)
    r = sub.add_parser("recv")
    r.add_argument("--store", required=True)
    r.add_argument("--station", required=True)
    r.add_argument("--band", type=int, default=1)
    r.add_argument("--sealing", type=int, default=0)
    a = p.parse_args()
    try:
        sys.exit(do_send(a) if a.mode == "send" else do_recv(a))
    except ProtocolError as e:
        log(a.mode, "protocol error: %s" % e)
        sys.exit(4)


if __name__ == "__main__":
    main()
