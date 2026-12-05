#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Drive one ARQ transfer between two Mercury instances over their VARA-style
TCP TNC ports and require a confirmed teardown on both ends.

A = caller TESTA (control 8300, data 8301); B = listener TESTB (8400/8401).

Runs inside the Mercury lab container (piped to `python3 -`). OceanMail-owned
replacement for Mercury's utils/loopsim/drive.py, which still expects the
pre-1.9.23 DISCONNECT notice pattern.

How many DISCONNECTED lines the caller gets after DISCONNECT depends on the
Mercury build (DISCONNECT_NOTICES):
  2  up to 1.9.22: one at once (command accepted), one when the air-side
     teardown ends.
  1  1.9.23 and later: one only, sent when the air-side teardown ends
     (Mercury docs/TNC.md, "DISCONNECT").
The listener gets one in both cases, when its own teardown ends.

Exit 0: payload intact and teardown confirmed on both ends.
Exit 2: payload intact, teardown not confirmed within TEARDOWN_TIMEOUT.
Exit 1: no connect or payload mismatch.
"""
import os
import socket
import sys
import time

A_CTRL, A_DATA = 8300, 8301
B_CTRL, B_DATA = 8400, 8401
PAYLOAD = int(os.environ.get("PAYLOAD", "1024"))
TIMEOUT = float(os.environ.get("TIMEOUT", "180"))
NOTICES = int(os.environ.get("DISCONNECT_NOTICES", "1"))
# Matches HERMES uucpd's 90 s no-DISCONNECTED fallback: a lab teardown slower
# than this would also be misjudged by uucpd.
TEARDOWN_TIMEOUT = float(os.environ.get("TEARDOWN_TIMEOUT", "90"))
if NOTICES not in (1, 2):
    sys.exit("DISCONNECT_NOTICES must be 1 or 2")


class Control:
    def __init__(self, port):
        self.sock = socket.create_connection(("127.0.0.1", port), timeout=5)
        self.pending = ""

    def send(self, command):
        self.sock.sendall((command + "\r").encode())

    def wait_for(self, seconds, accept):
        """Return the first whole status line accepted within `seconds`."""
        deadline = time.monotonic() + seconds
        while True:
            self.pending = self.pending.replace("\n", "\r")
            while "\r" in self.pending:
                line, self.pending = self.pending.split("\r", 1)
                line = line.strip()
                if line and accept(line):
                    return line
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return None
            self.sock.settimeout(min(1.0, remaining))
            try:
                chunk = self.sock.recv(512)
            except socket.timeout:
                continue
            if not chunk:
                return None
            self.pending += chunk.decode(errors="replace")


def connected(line):
    return line.startswith("CONNECTED ")


def disconnected(line):
    return line == "DISCONNECTED"


def teardown(a, b):
    started = time.monotonic()
    # One deadline for both peers: HERMES falls back after its own fixed
    # bound, so B's wait must not extend the time A is allowed.
    deadline = started + TEARDOWN_TIMEOUT

    def left():
        return max(0.0, deadline - time.monotonic())

    a.send("DISCONNECT")
    a_done = True
    if NOTICES == 2:
        # Pre-1.9.23: the first notice only acknowledges the command.
        a_done = a.wait_for(min(10, left()), disconnected) is not None
    b_done = b.wait_for(left(), disconnected) is not None
    if a_done:
        a_done = a.wait_for(left(), disconnected) is not None
    print("== teardown (%d notice mode) in %.1fs: A %s, B %s ==" % (
        NOTICES, time.monotonic() - started,
        "done" if a_done else "NOT CONFIRMED",
        "done" if b_done else "NOT CONFIRMED"))
    return a_done and b_done


b = Control(B_CTRL)
b.send("MYCALL TESTB")
b.send("LISTEN ON")
a = Control(A_CTRL)
a.send("MYCALL TESTA")
time.sleep(0.3)
data_a = socket.create_connection(("127.0.0.1", A_DATA), timeout=5)
data_b = socket.create_connection(("127.0.0.1", B_DATA), timeout=5)
data_b.settimeout(1.0)

start = time.monotonic()
a.send("CONNECT TESTA TESTB")
line = a.wait_for(90, lambda l: connected(l) or disconnected(l))
if not line or not connected(line):
    print("no CONNECTED in 90s (%s)" % (line or "nothing"))
    teardown(a, b)
    sys.exit(1)
print("== %s in %.1fs ==" % (line, time.monotonic() - start))

payload = (b"OCEANMAIL-MERCURY-0123456789ABCD" * (PAYLOAD // 32 + 1))[:PAYLOAD]
data_a.sendall(payload)
received = b""
start = time.monotonic()
while len(received) < len(payload) and time.monotonic() - start < TIMEOUT:
    try:
        chunk = data_b.recv(4096)
    except socket.timeout:
        continue
    if chunk:
        received += chunk
        print("  B rx %d/%d" % (len(received), len(payload)))
seconds = time.monotonic() - start
match = received == payload
print("=== RESULT: %d/%d bytes in %.1fs match=%s ===" % (
    len(received), len(payload), seconds, match))
clean = teardown(a, b)
sys.exit(0 if match and clean else (2 if match else 1))
