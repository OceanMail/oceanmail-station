# SPDX-License-Identifier: AGPL-3.0-only
"""Gate rows CMP-1 and CMP-2 over s0-corpus-1 (station #234), plus the
item-size report behind CMP-7. Python model of the Station's mail items
(corpus.mail_item / station_item); no radio, no Mercury.

  python3 -m unittest -v lab/s0-sim/test_corpus.py

Set OCEANMAIL_OCP_BIN to an oceanmail-ocp binary to also check the items the
Station's own `enqueue` writes.
"""
import os
import sys
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus  # noqa: E402
import summarize  # noqa: E402

SEEDS = range(1, 6)


class CorpusRoundTrip(unittest.TestCase):
    """CMP-1 (rest): every item of s0-corpus-1 round-trips byte for byte."""

    def test_every_corpus_item_round_trips_v1_and_v2(self):
        n = 0
        for w, seed, i, m in corpus.all_messages(SEEDS):
            for v in (1, 2):
                with self.subTest(workload=w, seed=seed, index=i, version=v):
                    item = corpus.mail_item(m, v)
                    self.assertEqual(corpus.parse_item(item),
                                     (v, corpus.ITEM_SENDER, corpus.ITEM_RCPTS, m))
            n += 1
        self.assertEqual(n, 5 * (1 + 1 + 1 + 20))

    def test_v2_body_is_xz_crc64(self):
        m = corpus.workload("small", 1)[0]
        body = corpus.mail_item(m, 2).partition(b"\n\n")[2]
        self.assertEqual(body[:6], b"\xfd7zXZ\0")
        self.assertEqual(body[6:8], b"\0\x04", "CRC64 check, as the Station")

    def test_parse_refuses_trailing_bytes_and_unknown_magic(self):
        m = corpus.workload("small", 1)[0]
        with self.assertRaises(ValueError):
            corpus.parse_item(corpus.mail_item(m, 2) + b"x")
        with self.assertRaises(ValueError):
            corpus.parse_item(b"OCEANMAIL-MAIL 3\nfrom a@x\nrcpt b@y\n\nx")

    def test_corpus_is_deterministic(self):
        self.assertEqual(list(corpus.all_messages(SEEDS)), list(corpus.all_messages(SEEDS)))


class ItemSize(unittest.TestCase):
    """CMP-2 (rest) and the CMP-7 report. The 105%-of-uuxcomp_like bar is
    measured and reported by `summarize.py --items`, not asserted here."""

    @classmethod
    def setUpClass(cls):
        cls.rows, cls.summary, cls.md = summarize.items_report(list(SEEDS))

    def test_queued_item_never_grows(self):
        # Gate CMP-2: attach never above raw (v1) + 16 B. `enqueue` keeps v1
        # when v2 is not smaller, so no queued item is ever above v1.
        for r in self.rows:
            self.assertLessEqual(r["queued_item_bytes"], r["v1_item_bytes"], r)

    def test_report_covers_small_and_medium_and_is_simulator(self):
        self.assertTrue(self.md.startswith("**SIMULATOR RESULTS"))
        for w in ("small", "medium", "small + medium"):
            self.assertIn(w, self.summary)
            self.assertEqual(self.summary[w]["items"], 10 if "+" in w else 5)
            self.assertTrue(self.summary[w]["round_trip_ok"])

    def test_report_marks_a_miss_as_a_miss(self):
        for label, s in self.summary.items():
            line = next(l for l in self.md.splitlines() if l.startswith("| %s |" % label))
            self.assertEqual("**MISS**" in line.split("|")[-3],
                             s["max_v2_over_uuxcomp"] > summarize.CMP2_BAR, line)


@unittest.skipUnless(os.environ.get("OCEANMAIL_OCP_BIN"), "OCEANMAIL_OCP_BIN not set")
class StationBinary(unittest.TestCase):
    def test_station_items_parse_to_the_corpus_message(self):
        ocp = os.environ["OCEANMAIL_OCP_BIN"]
        for w, seed, i, m in corpus.all_messages(range(1, 3), ("small", "medium", "attach")):
            with self.subTest(workload=w, seed=seed):
                item = summarize.ocp_enqueue_item(ocp, m, corpus.ITEM_SENDER, corpus.ITEM_RCPTS)
                v, s, r, msg = corpus.parse_item(item)
                self.assertEqual((s, r, msg), (corpus.ITEM_SENDER, corpus.ITEM_RCPTS, m))


if __name__ == "__main__":
    unittest.main()
