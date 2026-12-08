#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for mercury_tnc.py data-port handling, without Mercury.

  python3 -m unittest -v lab/s0-sim/test_mercury_tnc.py
"""
import os
import socket
import sys
import threading
import time
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import mercury_tnc  # noqa: E402


class DataPort(unittest.TestCase):
    def setUp(self):
        self.srv = socket.socket()
        self.srv.bind(("127.0.0.1", 0))
        self.srv.listen(5)
        self.port = self.srv.getsockname()[1]
        self.held = []

    def tearDown(self):
        for c in self.held:
            c.close()
        self.srv.close()

    def serve(self, refuse):
        def run():
            n = 0
            while True:
                try:
                    c, _ = self.srv.accept()
                except OSError:
                    return
                n += 1
                if n <= refuse:
                    c.close()  # what Mercury does while the old client holds the port
                else:
                    self.held.append(c)
        threading.Thread(target=run, daemon=True).start()

    def test_open_data_retries_a_refused_connection(self):
        self.serve(refuse=2)
        s = mercury_tnc.open_data(self.port, tries=5)
        self.assertIsNotNone(s)
        self.assertEqual(len(self.held), 1)
        mercury_tnc.close_data(s)

    def test_open_data_gives_up(self):
        self.serve(refuse=99)
        self.assertIsNone(mercury_tnc.open_data(self.port, tries=2))

    def test_close_data_wakes_a_blocked_reader_and_sends_fin(self):
        self.serve(refuse=0)
        s = mercury_tnc.open_data(self.port, tries=2)
        got = {}
        t = threading.Thread(target=lambda: got.setdefault("d", s.recv(10)))
        t.start()
        time.sleep(0.3)
        mercury_tnc.close_data(s)
        t.join(3)
        self.assertFalse(t.is_alive())
        self.assertEqual(got["d"], b"")
        self.held[0].settimeout(3)
        self.assertEqual(self.held[0].recv(1), b"")


if __name__ == "__main__":
    unittest.main()
