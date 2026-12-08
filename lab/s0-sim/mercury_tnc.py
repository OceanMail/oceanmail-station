#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Byte-stream adapter between a program and Mercury's VARA-style TCP TNC.

  mercury_tnc.py call   --port P --mycall A --peer B   (stdin/stdout = link)
  mercury_tnc.py listen --port P --mycall B -- CMD...   (spawns CMD per call,
                                                         its stdin/stdout = link)

`call` is what NNCP's "|command" address runs (nncp-call). `listen` keeps a
listener up and runs one CMD (e.g. `nncp-daemon -ucspi`) per inbound session.
Teardown: when the local program closes its output, the adapter sends
DISCONNECT and waits for DISCONNECTED (Mercury >= 1.9.23: one notice).
Lab use only (S0 simulator).
"""
import argparse
import os
import socket
import subprocess
import sys
import threading
import time


class Ctl:
    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port), timeout=10)
        self.s.settimeout(None)
        self.buf = ""
        self.lines = []
        self.cv = threading.Condition()
        self.disc = threading.Event()
        self.buffer = None
        self.saw_nonzero = False
        self.progress_file = None
        threading.Thread(target=self._rd, daemon=True).start()

    def _rd(self):
        while True:
            try:
                d = self.s.recv(4096)
            except OSError:
                d = b""
            if not d:
                with self.cv:
                    self.lines.append(None)
                    self.cv.notify_all()
                return
            self.buf += d.decode(errors="replace").replace("\n", "\r")
            while "\r" in self.buf:
                ln, self.buf = self.buf.split("\r", 1)
                ln = ln.strip()
                if ln == "DISCONNECTED":
                    self.disc.set()
                if ln.startswith("BUFFER "):
                    try:
                        prev, self.buffer = self.buffer, int(ln.split()[1])
                        if self.buffer > 0:
                            self.saw_nonzero = True
                        # BUFFER falls when the peer confirms bytes (Mercury
                        # reports it on every ARQ confirmation): link progress
                        if prev is not None and self.buffer < prev:
                            self.mark_progress()
                    except ValueError:
                        pass
                if ln:
                    with self.cv:
                        self.lines.append(ln)
                        self.cv.notify_all()

    def mark_progress(self):
        if self.progress_file:
            try:
                with open(self.progress_file, "a"):
                    pass
                os.utime(self.progress_file)
            except OSError:
                pass

    def send(self, c):
        self.s.sendall((c + "\r").encode())

    def wait(self, pred, timeout):
        end = time.time() + timeout
        with self.cv:
            while True:
                while self.lines:
                    ln = self.lines.pop(0)
                    if ln is None:
                        return None
                    if pred(ln):
                        return ln
                rem = end - time.time()
                if rem <= 0:
                    return None
                self.cv.wait(rem)


def pump(src_read, dst_write, on_eof, name="pump"):
    while True:
        try:
            d = src_read(65536)
        except OSError as e:
            log("%s read error: %s" % (name, e))
            d = b""
        if not d:
            log("%s: source closed" % name)
            on_eof()
            return
        try:
            dst_write(d)
        except OSError as e:
            log("%s write error: %s" % (name, e))
            on_eof()
            return


def log(msg):
    sys.stderr.write("[mercury_tnc %s] %s\n" % (time.strftime("%H:%M:%S"), msg))
    sys.stderr.flush()


def do_call(a):
    ctl = Ctl(a.port)
    ctl.send("MYCALL %s" % a.mycall)
    ctl.send("LISTEN OFF")
    data = socket.create_connection(("127.0.0.1", a.port + 1), timeout=10)
    data.settimeout(None)
    ln = None
    for attempt in range(1, a.connect_attempts + 1):
        ctl.send("CONNECT %s %s" % (a.mycall, a.peer))
        ln = ctl.wait(lambda l: l.startswith("CONNECTED") or l == "DISCONNECTED", a.connect_timeout)
        if ln and ln.startswith("CONNECTED"):
            break
        log("connect attempt %d failed: %s" % (attempt, ln))
        ln = None
    if not ln:
        sys.exit(3)
    log(ln)
    ctl.buffer, ctl.saw_nonzero = None, False
    ctl.progress_file = a.progress_file
    ctl.mark_progress()
    gone = threading.Event()
    out = sys.stdout.buffer

    def w(d):
        out.write(d)
        out.flush()
    threading.Thread(target=pump, args=(data.recv, w, gone.set), daemon=True).start()
    threading.Thread(target=pump, args=(lambda n: os.read(0, n), data.sendall, gone.set), daemon=True).start()
    # Link loss arrives as DISCONNECTED on the control port.
    ctl.disc.clear()
    threading.Thread(target=lambda: (ctl.disc.wait(), gone.set()), daemon=True).start()
    gone.wait()
    # Mercury accepts bytes into its TX buffer long before they are on air.
    # Wait for the buffer to drain (BUFFER 0) before tearing down, or the
    # DISCONNECT drain limit cuts the transfer short.
    t_end = time.time() + a.drain_timeout
    while not ctl.disc.is_set() and time.time() < t_end:
        if a.hold_until_file:
            # lab oracle (M0 only): the harness knows how many bytes the far
            # end must hold; BUFFER 0 can show while bytes still sit in the
            # local socket buffer
            try:
                if os.path.getsize(a.hold_until_file) >= a.hold_size:
                    break
            except OSError:
                pass
        elif ctl.saw_nonzero and ctl.buffer == 0:
            break
        time.sleep(0.5)
    log("buffer at teardown: %s" % ctl.buffer)
    if not ctl.disc.is_set():
        ctl.send("DISCONNECT")
        ctl.disc.wait(180)
    log("disconnected")


def close_data(sock):
    try:
        sock.shutdown(socket.SHUT_RDWR)
    except OSError:
        pass
    try:
        sock.close()
    except OSError:
        pass


def open_data(port, tries=60):
    """Connect to Mercury's data port. Mercury accepts and at once closes a
    connection it refuses (another client still holds the port), so a
    connect that succeeds is checked for that before it is used."""
    for _ in range(tries):
        try:
            sock = socket.create_connection(("127.0.0.1", port), timeout=10)
        except OSError:
            time.sleep(1)
            continue
        time.sleep(0.5)
        sock.setblocking(False)
        try:
            refused = sock.recv(1, socket.MSG_PEEK) == b""
        except BlockingIOError:
            refused = False  # open, nothing to read yet
        except OSError:
            refused = True
        if not refused:
            sock.settimeout(None)
            return sock
        log("data port refused the connection; retrying")
        close_data(sock)
        time.sleep(1)
    return None


def do_listen(a):
    while True:
        ctl = Ctl(a.port)
        ctl.send("MYCALL %s" % a.mycall)
        ctl.send("LISTEN ON")
        data = open_data(a.port + 1)
        if data is None:
            log("could not open the data port")
            sys.exit(1)
        log("listening")
        while True:
            ln = ctl.wait(lambda l: l.startswith("CONNECTED"), 10**7)
            if ln is None:
                break
            ctl.disc.clear()
            log(ln)
            child = subprocess.Popen(a.cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)
            gone = threading.Event()

            def cw(d):
                child.stdin.write(d)
                child.stdin.flush()
            threading.Thread(target=pump, args=(data.recv, cw, gone.set, "radio->child"), daemon=True).start()
            threading.Thread(target=pump, args=(child.stdout.read, data.sendall, gone.set, "child->radio"),
                             daemon=True).start()
            threading.Thread(target=lambda: (ctl.disc.wait(), log("DISCONNECTED from TNC"), gone.set()),
                             daemon=True).start()
            gone.wait()
            # The link is gone: give the child EOF at once, so a responder
            # blocked on input ends now (keeping its partial items) instead
            # of being killed 30 s later while the caller already redials.
            try:
                child.stdin.close()
            except OSError:
                pass
            try:
                child.wait(timeout=30)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
            if not ctl.disc.is_set():
                ctl.send("DISCONNECT")
                ctl.disc.wait(120)
            log("session ended rc=%s" % child.returncode)
            # fresh data connection for the next session. shutdown() first:
            # close() alone does not release a socket another thread is
            # blocked in recv() on, so no FIN goes out and Mercury keeps the
            # old client and refuses the new one (seen in S0 forced-drop runs).
            close_data(data)
            data = open_data(a.port + 1)
            if data is None:
                log("could not reopen the data port")
                break
            log("listening")
        time.sleep(1)


def main():
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["call", "listen"])
    p.add_argument("--port", type=int, required=True)
    p.add_argument("--mycall", required=True)
    p.add_argument("--peer")
    p.add_argument("--connect-timeout", type=float, default=120)
    p.add_argument("--connect-attempts", type=int, default=1)
    p.add_argument("--drain-timeout", type=float, default=7200)
    p.add_argument("--hold-until-file", help="M0 only: wait until this file reaches --hold-size")
    p.add_argument("--hold-size", type=int, default=0)
    p.add_argument("--progress-file", help="call only: touched on connect and whenever the peer "
                   "confirms bytes (BUFFER falls), so the caller can tell a slow link from a dead one")
    # Split off the child command by hand: argparse's handling of "--" before
    # a nargs="*" positional differs between Python 3.12 and 3.13.
    argv = sys.argv[1:]
    cmd = []
    if "--" in argv:
        i = argv.index("--")
        argv, cmd = argv[:i], argv[i + 1:]
    a = p.parse_args(argv)
    a.cmd = cmd
    if a.mode == "call":
        do_call(a)
    else:
        do_listen(a)


if __name__ == "__main__":
    main()
