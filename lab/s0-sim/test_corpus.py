# SPDX-License-Identifier: AGPL-3.0-only
"""Gate rows CMP-1 and CMP-2 over s0-corpus-1 (station #234), plus the
item-size report behind CMP-7. Python model of the Station's mail items
(corpus.mail_item / station_item); no radio, no Mercury.

  python3 -m unittest -v lab/s0-sim/test_corpus.py

Set OCEANMAIL_OCP_BIN to an oceanmail-ocp binary to also check the items the
Station's own `enqueue` writes.
"""
import lzma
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

    def test_xz_container_is_everything_but_the_lzma2_data(self):
        for w, seed, i, m in corpus.all_messages(range(1, 3), ("small", "medium", "attach")):
            with self.subTest(workload=w, seed=seed):
                xz = corpus.xz_station(m)
                raw = lzma.compress(m, format=lzma.FORMAT_RAW, filters=[
                    {"id": lzma.FILTER_LZMA2, "preset": 9 | lzma.PRESET_EXTREME}])
                self.assertEqual(corpus.xz_container_bytes(xz), len(xz) - len(raw))
        with self.assertRaises(ValueError):
            corpus.xz_container_bytes(b"not xz at all")

    def test_like_for_like_keeps_every_header(self):
        m = corpus.workload("small", 1)[0]
        full = lzma.decompress(corpus.uuxcomp_like(m, strip_headers=False))
        self.assertIn(b"DKIM-Signature:", full)
        self.assertNotIn(b"DKIM-Signature:", lzma.decompress(corpus.uuxcomp_like(m)))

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

    def cell(self, label, column):
        """The cell under `column` (found by its header) in `label`'s row of
        the first table, so a new column cannot move the check."""
        lines = self.md.splitlines()
        header = next(l for l in lines if l.startswith("| Workload |"))
        line = next(l for l in lines if l.startswith("| %s |" % label))
        return line.split("|")[header.split("|").index(" %s " % column)], line

    def test_report_marks_a_miss_as_a_miss(self):
        # CMP-2 is judged without the envelope (station #550).
        for label, s in self.summary.items():
            cell, line = self.cell(label, "CMP-2 (<= 105%)")
            self.assertEqual("**MISS**" in cell,
                             s["max_v2_less_envelope_over_uuxcomp"] > summarize.CMP2_BAR, line)

    def test_report_marks_a_like_for_like_miss_as_a_miss(self):
        for label, s in self.summary.items():
            cell, line = self.cell(label, "like-for-like (<= 105%)")
            self.assertEqual("**MISS**" in cell,
                             s["max_v2_less_envelope_over_like_for_like"] > summarize.CMP2_BAR, line)

    def test_with_envelope_ratios_are_reported(self):
        for label, s in self.summary.items():
            cell, line = self.cell(label, "with envelope: v2 / uuxcomp_like max")
            self.assertEqual(cell.strip(), "%.3f" % s["max_v2_over_uuxcomp"], line)
            cell, line = self.cell(label, "with envelope: v2 / like-for-like max")
            self.assertEqual(cell.strip(), "%.3f" % s["max_v2_over_like_for_like"], line)

    def test_overhead_split_adds_up(self):
        # station #264: v2 item = uuxcomp_like + item header + kept headers
        # + other, and = item header + xz container + LZMA2 data.
        for r in self.rows:
            self.assertEqual(r["v2_item_bytes"],
                             r["uuxcomp_like_bytes"] + r["item_header_bytes"]
                             + r["kept_headers_bytes"] + r["other_bytes"], r)
            self.assertEqual(r["v2_over_like_for_like"],
                             r["v2_item_bytes"] / r["like_for_like_bytes"])
            self.assertEqual(r["item_header_bytes"], len(
                corpus.mail_item(b"", 1)))
            # Python model: no encoder difference, so `other` is only what
            # uuxcomp_like's trailing-whitespace trim does to the xz size.
            m = corpus.workload(r["workload"], r["seed"])[r["index"]]
            self.assertEqual(r["other_bytes"],
                             len(corpus.xz_station(m)) - r["like_for_like_bytes"], r)
        self.assertIn("| small | 5 |", self.md.split("Where the v2 bytes go")[1])
        self.assertIn("| medium | 5 |", self.md.split("Where the v2 bytes go")[1])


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
