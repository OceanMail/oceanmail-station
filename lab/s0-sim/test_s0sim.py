# SPDX-License-Identifier: AGPL-3.0-only
"""Tests for s0sim.py's added one-way delay (gate SIM-2). No Mercury needed:
the channel model is replaced by a pass-through, and the stations are test
clients that speak the sim's framed socket protocol."""
import argparse
import os
import socket
import stat
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest

import numpy as np

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import s0sim  # noqa: E402

HERE = os.path.dirname(os.path.abspath(__file__))
PASSTHROUGH = """#!%s
import os, sys
while True:
    b = os.read(0, 65536)
    if not b:
        break
    os.write(1, b)
""" % sys.executable


class DelayLineTest(unittest.TestCase):
    def test_zero_is_identity(self):
        line = s0sim.DelayLine(0, None)
        self.assertEqual([line.push(i) for i in range(5)], [0, 1, 2, 3, 4])

    def test_delays_by_n(self):
        line = s0sim.DelayLine(3, -1)
        self.assertEqual([line.push(i) for i in range(7)], [-1, -1, -1, 0, 1, 2, 3])

    def test_delay_blocks(self):
        self.assertEqual(s0sim.delay_blocks(0), 0)
        self.assertEqual(s0sim.delay_blocks(2), 100)
        self.assertEqual(s0sim.delay_blocks(10), 500)
        self.assertEqual(s0sim.delay_blocks(0.031), 2)  # rounded to whole blocks
        self.assertEqual(s0sim.delay_blocks(s0sim.MAX_ONE_WAY_DELAY_S), 3000)
        with self.assertRaises(ValueError):
            s0sim.delay_blocks(1e300)  # station #794: no overflow, no huge DelayLine
        with self.assertRaises(ValueError):
            s0sim.delay_blocks(-0.02)


class SimDelayTest(unittest.TestCase):
    """Run the real Sim loop on A,B,C (all linked) with a pass-through channel.
    A single-sample pulse keyed by B must reach A and C exactly D blocks
    later than with no delay. C's fixed noise link is A->C, so C hears B only
    if the keying of B is also delayed (the hangover is 10 blocks, D is more)."""

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.wbin = os.path.join(self.tmp.name, "watterson")
        with open(self.wbin, "w") as f:
            f.write(PASSTHROUGH)
        os.chmod(self.wbin, stat.S_IRWXU)

    def tearDown(self):
        self.tmp.cleanup()

    def run_sim(self, delay_s, blocks, pulse_block=5, key_blocks=3):
        run_dir = os.path.join(self.tmp.name, "run-%s" % delay_s)
        a = argparse.Namespace(
            nodes="A,B,C", links="A-B,A-C,B-C", profile="awgn-clean", no=None, seed=1,
            speed=0.0, watterson=self.wbin, run_dir=run_dir,
            control=os.path.join(self.tmp.name, "ctl-%s.sock" % delay_s),
            accept_timeout=10, one_way_delay_s=delay_s)
        sim = s0sim.Sim(a)
        err = []

        def target():
            try:
                sim.run()
            except ConnectionError:
                if not sim.stop:  # the test closing its stations is expected
                    raise
            except Exception as e:  # surfaced in the test thread
                err.append(e)

        th = threading.Thread(target=target, daemon=True)
        th.start()
        ready = os.path.join(run_dir, "sim-ready")
        for _ in range(200):
            if os.path.exists(ready):
                break
            time.sleep(0.01)
        conns, socks = {}, []
        for n in "ABC":
            c = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            c.connect(os.path.join(run_dir, "%s.sock" % n))
            socks.append(c)
            conns[n] = c.makefile("rwb")
        heard = {n: [] for n in "ABC"}  # per block: (block, max |sample|)
        for k in range(blocks):
            for n in "ABC":
                (ln,) = struct.unpack("<I", conns[n].read(4))
                body = conns[n].read(ln)
                blk, _vnow, cnt = struct.unpack("<QQH", body[:18])
                self.assertEqual(blk, k)
                smp = np.frombuffer(body[18:18 + 2 * cnt], dtype="<i2")
                heard[n].append(int(np.abs(smp.astype(np.int32)).max()))
            for n in "ABC":
                keyed = n == "B" and pulse_block <= k < pulse_block + key_blocks
                tx = np.zeros(s0sim.BLOCK, dtype="<i2")
                if keyed and k == pulse_block:
                    tx[0] = 10000
                body = struct.pack("<QBH", k, 1 if keyed else 0, s0sim.BLOCK) + tx.tobytes()
                conns[n].write(struct.pack("<I", len(body)) + body)
                conns[n].flush()
        stats = sim.stats()
        sim.stop = True
        for c in conns.values():
            c.close()
        for c in socks:
            c.close()
        th.join(timeout=10)
        self.assertFalse(th.is_alive())
        for ch in sim.chans.values():
            ch.close()
        for st in sim.stations.values():
            st.conn.close()
            st.ln.close()
        self.assertFalse(err, err)
        return heard, stats

    def arrival(self, levels):
        return [k for k, v in enumerate(levels) if v > 0]

    def test_no_delay_baseline(self):
        heard, stats = self.run_sim(0, 30)
        self.assertEqual(stats["added_one_way_delay_s"], 0.0)
        # keyed in block 5, through the channel in block 5, heard in block 6
        self.assertEqual(self.arrival(heard["A"]), [6])
        self.assertEqual(self.arrival(heard["C"]), [6])
        self.assertEqual(self.arrival(heard["B"]), [])

    def test_delay_shifts_signal_and_keying(self):
        heard, stats = self.run_sim(0.4, 50)  # 20 blocks, more than the hangover
        self.assertEqual(stats["added_one_way_delay_s"], 0.4)
        self.assertEqual(self.arrival(heard["A"]), [26])
        self.assertEqual(self.arrival(heard["C"]), [26])
        self.assertEqual(self.arrival(heard["B"]), [])
        # airtime is counted when B keys, not when it is heard
        self.assertEqual(stats["airtime_s"]["B"], 0.06)


class CliTest(unittest.TestCase):
    def run_cli(self, args, env_delay=None):
        env = dict(os.environ)
        env.pop(s0sim.DELAY_ENV, None)
        if env_delay is not None:
            env[s0sim.DELAY_ENV] = env_delay
        return subprocess.run(
            [sys.executable, os.path.join(HERE, "s0sim.py"), "--nodes", "A", "--links", "",
             "--watterson", "/nonexistent", "--run-dir", "/nonexistent", "--control", "/x"] + args,
            env=env, capture_output=True, text=True, timeout=30)

    def test_rejects_negative_delay(self):
        r = self.run_cli(["--one-way-delay-s", "-1"])
        self.assertEqual(r.returncode, 2)
        self.assertIn("--one-way-delay-s must be a finite number >= 0", r.stderr)

    def test_rejects_infinite_delay(self):
        r = self.run_cli([], env_delay="inf")
        self.assertEqual(r.returncode, 2)

    def test_rejects_delay_above_max_from_flag(self):
        r = self.run_cli(["--one-way-delay-s", "1e300"])
        self.assertEqual(r.returncode, 2)
        self.assertIn("must be at most 60 s", r.stderr)

    def test_rejects_delay_above_max_from_env(self):
        r = self.run_cli([], env_delay="60.02")
        self.assertEqual(r.returncode, 2)
        self.assertIn("must be at most 60 s", r.stderr)
        self.assertIn(s0sim.DELAY_ENV, r.stderr)

    def test_rejects_bad_env(self):
        r = self.run_cli([], env_delay="ten")
        self.assertEqual(r.returncode, 2)
        self.assertIn(s0sim.DELAY_ENV, r.stderr)


if __name__ == "__main__":
    unittest.main()
