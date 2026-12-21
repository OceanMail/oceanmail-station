#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Unit tests for the OCP 0.1 prototype (ocp.py), without Mercury.

Byte streams stand in for the Mercury session: either a canned input with
captured output, or two pipes joining a caller and a responder in threads.

  python3 -m unittest -v lab/s0-sim/test_ocp.py
"""
import io
import os
import shutil
import socket
import sys
import tempfile
import threading
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ocp  # noqa: E402
import arm_c4  # noqa: E402
import ocp_rx  # noqa: E402
import s0lib  # noqa: E402
from ocp import (BYE, CUSTODY, END, ERROR, HELLO, ITEM, OFFER, WANT, fingerprint,  # noqa: E402
                 hello, msg, uvarint)

ALL_BANDS = {0, 1, 2, 3}


def messages(raw):
    f = io.BytesIO(raw)
    out = []
    while True:
        t, body = ocp.read_msg(f)
        if t is None:
            return out
        out.append((t, body))


def error_code(raw):
    errs = [b for t, b in messages(raw) if t == ERROR]
    return errs[-1][0] if errs else None


def offer(items, band=1):
    return msg(OFFER, uvarint(len(items)) + b"".join(
        fingerprint(d) + uvarint(len(d)) + bytes([band, 0]) for d in items))


def item(i, off, data):
    return msg(ITEM, uvarint(i) + uvarint(off) + data)


def want(entries):
    """entries: [(index, [(start, length), ...]), ...]"""
    body = uvarint(len(entries))
    for i, ranges in entries:
        body += uvarint(i) + uvarint(len(ranges)) + b"".join(uvarint(s) + uvarint(n) for s, n in ranges)
    return msg(WANT, body)


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.store_dir = os.path.join(self.tmp, "store")
        self.store = ocp.Store(self.store_dir)
        self.clog = os.path.join(self.tmp, "custody-given.jsonl")

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def respond(self, raw, accept=ALL_BANDS, sealing=0):
        out = io.BytesIO()
        rc = ocp.responder_session(io.BytesIO(raw), out, self.store, "N1", 1, sealing, accept, self.clog)
        return rc, out.getvalue()

    def call(self, items, reply, band=1, sealing=0):
        out = io.BytesIO()
        recs = []
        its = [{"data": d, "fp": fingerprint(d)} for d in items]
        rc = ocp.caller_session(io.BytesIO(reply), out, its, "N0", band, sealing,
                                lambda i, st: recs.append((i, st)))
        return rc, out.getvalue(), recs


class Responder(Base):
    def test_whole_item_and_custody(self):
        data = os.urandom(20000)
        raw = hello("N0", 1, 0) + offer([data]) + item(0, 0, data[:8192]) + item(0, 8192, data[8192:]) + \
            msg(END) + msg(BYE)
        rc, out = self.respond(raw)
        self.assertEqual(rc, 0)
        types = [t for t, _ in messages(out)]
        self.assertEqual(types, [HELLO, WANT, CUSTODY])
        self.assertEqual(messages(out)[-1][1], uvarint(1) + uvarint(0) + bytes([0]))
        self.assertTrue(self.store.complete(fingerprint(data)))

    def test_resume_wants_from_stored_offset(self):
        data = os.urandom(5000)
        self.store.write(fingerprint(data), 0, data[:1234])
        rc, out = self.respond(hello("N0", 1, 0) + offer([data]) + item(0, 1234, data[1234:]) + msg(END))
        self.assertEqual(rc, 0)
        w = [b for t, b in messages(out) if t == WANT][0]
        self.assertEqual(w, uvarint(1) + uvarint(0) + uvarint(1) + uvarint(1234) + uvarint(0))
        self.assertTrue(self.store.complete(fingerprint(data)))

    def test_already_held_gets_custody_without_want(self):
        data = b"x" * 100
        self.store.write(fingerprint(data), 0, data)
        self.store.finish(fingerprint(data), len(data))
        rc, out = self.respond(hello("N0", 1, 0) + offer([data]) + msg(END))
        self.assertEqual(rc, 0)
        ms = messages(out)
        self.assertEqual(ms[1], (CUSTODY, uvarint(1) + uvarint(0) + bytes([0])))
        self.assertEqual(ms[2], (WANT, uvarint(0)))

    def test_duplicate_offer_entry_wanted_once(self):
        data = b"y" * 300
        rc, out = self.respond(hello("N0", 1, 0) + offer([data, data]) + item(0, 0, data) + msg(END))
        self.assertEqual(rc, 0)
        w = [b for t, b in messages(out) if t == WANT][0]
        self.assertEqual(w[0], 1)
        # both offer indices get custody once the shared bytes verify
        self.assertEqual(messages(out)[-1], (CUSTODY, uvarint(2) + uvarint(0) + bytes([0]) + uvarint(1) + bytes([0])))

    def test_zero_length_item_gets_custody(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b""]) + msg(END))
        self.assertEqual(rc, 0)
        ms = messages(out)
        self.assertEqual(ms[1], (CUSTODY, uvarint(1) + uvarint(0) + bytes([0])))
        self.assertTrue(self.store.complete(fingerprint(b"")))

    def test_fingerprint_mismatch_reports_status_1(self):
        data = b"a" * 100
        bad = b"b" * 100
        rc, out = self.respond(hello("N0", 1, 0) + offer([data]) + item(0, 0, bad) + msg(END))
        self.assertEqual(rc, 0)
        self.assertEqual(messages(out)[-1], (CUSTODY, uvarint(1) + uvarint(0) + bytes([1])))
        self.assertFalse(self.store.complete(fingerprint(data)))

    # band (a)
    def test_hello_band_refused_error_3(self):
        rc, out = self.respond(hello("N0", 2, 0) + offer([b"z"], band=2), accept={0, 1, 3})
        self.assertEqual(rc, 5)
        self.assertEqual(error_code(out), 3)
        self.assertNotIn(HELLO, [t for t, _ in messages(out)])

    def test_offer_item_band_refused_error_3(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"z"], band=2), accept={1})
        self.assertEqual(rc, 5)
        self.assertEqual(error_code(out), 3)

    def test_offer_item_band_other_than_session_error_3(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"z"], band=3))
        self.assertEqual(rc, 5)
        self.assertEqual(error_code(out), 3)

    def test_band_out_of_range_is_malformed(self):
        rc, out = self.respond(hello("N0", 7, 0) + offer([b"z"]))
        self.assertEqual(rc, 4)
        self.assertEqual(error_code(out), 4)

    def test_sealing_mismatch_error_2(self):
        rc, out = self.respond(hello("N0", 1, 1) + offer([b"z"]))
        self.assertEqual((rc, error_code(out)), (5, 2))

    def test_no_common_version_error_1(self):
        body = ocp.MAGIC + bytes([1, 9, 9]) + uvarint(0) + uvarint(2) + b"N0" + bytes([1, 0])
        rc, out = self.respond(msg(HELLO, body) + offer([b"z"]))
        self.assertEqual((rc, error_code(out)), (5, 1))

    # bounds (b)
    def test_item_index_outside_offer_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"q" * 10]) + item(5, 0, b"q" * 10))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_item_past_end_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"q" * 10]) + item(0, 0, b"q" * 11))
        self.assertEqual((rc, error_code(out)), (4, 4))
        self.assertEqual(self.store.have(fingerprint(b"q" * 10)), 0)

    def test_item_wrong_offset_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"q" * 10]) + item(0, 4, b"q" * 6))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_item_after_complete_error_4(self):
        d = b"q" * 10
        rc, out = self.respond(hello("N0", 1, 0) + offer([d]) + item(0, 0, d) + item(0, 10, b"q"))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_empty_item_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"q" * 10]) + item(0, 0, b""))
        self.assertEqual((rc, error_code(out)), (4, 4))

    # malformed framing
    def test_truncated_hello_error_4(self):
        rc, out = self.respond(msg(HELLO, b"OC"))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_bad_magic_error_4(self):
        rc, out = self.respond(msg(HELLO, b"XYZ" + bytes([1, 0, 1]) + uvarint(0) + uvarint(0) + bytes([1, 0])))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_unknown_type_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + offer([b"q"]) + msg(0x09, b""))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_offer_trailing_bytes_error_4(self):
        rc, out = self.respond(hello("N0", 1, 0) + msg(OFFER, uvarint(0) + b"\x00"))
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_length_varint_too_long_error_4(self):
        rc, out = self.respond(bytes([HELLO]) + b"\xff" * 12)
        self.assertEqual((rc, error_code(out)), (4, 4))

    def test_link_closed_mid_item_keeps_partial(self):
        d = os.urandom(3000)
        rc, out = self.respond(hello("N0", 1, 0) + offer([d]) + item(0, 0, d[:1000]))
        self.assertEqual(rc, 2)
        self.assertIsNone(error_code(out))
        self.assertEqual(self.store.have(fingerprint(d)), 1000)


class Caller(Base):
    def reply(self, *parts):
        return hello("N1", 1, 0) + b"".join(parts)

    def test_happy_path(self):
        d = os.urandom(9000)
        rc, out, recs = self.call([d], self.reply(want([(0, [(0, 0)])]),
                                                  msg(CUSTODY, uvarint(1) + uvarint(0) + bytes([0]))))
        self.assertEqual(rc, 0)
        self.assertEqual(recs, [(0, 0)])
        ms = messages(out)
        self.assertEqual([t for t, _ in ms], [HELLO, OFFER, ITEM, ITEM, END, BYE])

    def test_want_from_offset(self):
        d = bytes(range(256)) * 4
        rc, out, _ = self.call([d], self.reply(want([(0, [(1000, 0)])])))
        its = [b for t, b in messages(out) if t == ITEM]
        self.assertEqual(its, [uvarint(0) + uvarint(1000) + d[1000:]])

    def test_want_index_outside_offer_error_4(self):
        rc, out, _ = self.call([b"d" * 10], self.reply(want([(1, [(0, 0)])])))
        self.assertEqual((rc, error_code(out)), (2, 4))
        self.assertNotIn(ITEM, [t for t, _ in messages(out)])

    def test_want_start_past_end_error_4(self):
        rc, out, _ = self.call([b"d" * 10], self.reply(want([(0, [(11, 0)])])))
        self.assertEqual((rc, error_code(out)), (2, 4))

    def test_want_length_past_end_error_4(self):
        rc, out, _ = self.call([b"d" * 10], self.reply(want([(0, [(5, 6)])])))
        self.assertEqual((rc, error_code(out)), (2, 4))

    def test_custody_index_outside_offer_error_4(self):
        rc, out, recs = self.call([b"d"], self.reply(msg(CUSTODY, uvarint(1) + uvarint(3) + bytes([0]))))
        self.assertEqual((rc, error_code(out)), (2, 4))
        self.assertEqual(recs, [])

    def test_custody_unknown_status_error_4(self):
        rc, out, _ = self.call([b"d"], self.reply(want([(0, [(0, 0)])]),
                                                  msg(CUSTODY, uvarint(1) + uvarint(0) + bytes([9]))))
        self.assertEqual((rc, error_code(out)), (2, 4))

    def test_peer_band_error_is_rc_5(self):
        rc, out, _ = self.call([b"d"], ocp.error_msg(3, "band 1 refused"))
        self.assertEqual(rc, 5)
        self.assertIsNone(error_code(out))

    def test_peer_sealing_mismatch_sends_error_2(self):
        rc, out, _ = self.call([b"d"], hello("N1", 1, 1))
        self.assertEqual((rc, error_code(out)), (5, 2))

    def test_no_session(self):
        rc, _, _ = self.call([b"d"], b"")
        self.assertEqual(rc, 3)


class EndToEnd(Base):
    """Caller and responder joined by two pipes, as Mercury would join them."""

    def run_pair(self, items, accept=ALL_BANDS, band=1):
        a_r, a_w = os.pipe()  # caller -> responder
        b_r, b_w = os.pipe()  # responder -> caller
        res = {}

        def responder():
            with open(a_r, "rb", buffering=0) as inp, open(b_w, "wb", buffering=0) as out:
                res["recv"] = ocp.responder_session(inp, out, self.store, "N1", 1, 0, accept, self.clog)

        t = threading.Thread(target=responder)
        t.start()
        recs = []
        its = [{"data": d, "fp": fingerprint(d)} for d in items]
        with open(b_r, "rb", buffering=0) as inp, open(a_w, "wb", buffering=0) as out:
            res["send"] = ocp.caller_session(inp, out, its, "N0", band, 0, lambda i, st: recs.append((i, st)))
        t.join(10)
        self.assertFalse(t.is_alive())
        return res, recs

    def test_three_items(self):
        items = [os.urandom(n) for n in (1, 8192, 30001)]
        res, recs = self.run_pair(items)
        self.assertEqual(res, {"send": 0, "recv": 0})
        self.assertEqual(sorted(recs), [(0, 0), (1, 0), (2, 0)])
        for d in items:
            self.assertTrue(self.store.complete(fingerprint(d)))

    def test_resume_after_partial(self):
        d = os.urandom(20000)
        self.store.write(fingerprint(d), 0, d[:7000])
        res, recs = self.run_pair([d])
        self.assertEqual(res, {"send": 0, "recv": 0})
        self.assertEqual(recs, [(0, 0)])

    def test_identical_items_all_get_custody(self):
        d = os.urandom(5000)
        res, recs = self.run_pair([d, d, os.urandom(10)])
        self.assertEqual(res, {"send": 0, "recv": 0})
        self.assertEqual(sorted(recs), [(0, 0), (1, 0), (2, 0)])

    def test_band_refused(self):
        res, recs = self.run_pair([b"m" * 50], accept={1}, band=2)
        self.assertEqual(res, {"send": 5, "recv": 5})
        self.assertEqual(recs, [])


class ReceiverAccounting(unittest.TestCase):
    """ocp_rx: ITEM bytes a receiver got more than once, from captured streams."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.n = 0

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def cap(self, raw):
        p = os.path.join(self.tmp, "c%03d.down" % self.n)
        self.n += 1
        with open(p, "wb") as f:
            f.write(raw)
        return p

    def test_resume_from_held_offset_counts_nothing_twice(self):
        # 0.2: the receiver stores a cut ITEM's bytes as they arrive and the
        # resume starts after them, so nothing comes twice
        d = os.urandom(20000)
        head = hello("N0", 1, 0) + offer([d])
        cut = item(0, 8192, d[8192:16384])
        got = 100 - (len(cut) - 8192)  # item data in the first 100 bytes
        s1 = self.cap(head + item(0, 0, d[:8192]) + cut[:100])  # link lost mid-frame
        s2 = self.cap(head + item(0, 8192 + got, d[8192 + got:16384]) + item(0, 16384, d[16384:]) + msg(END))
        r = ocp_rx.resent_item_bytes([s1, self.cap(b""), s2])
        self.assertEqual(r["sessions"], 2)
        self.assertEqual(r["resent_item_bytes_received"], 0)
        self.assertEqual(r["resent_after_cut_bytes"], 0)
        self.assertEqual(r["cut_item_bytes_received"], got)
        self.assertEqual(r["unique_item_bytes_received"], 20000)
        self.assertEqual(r["item_bytes_received"], 20000)
        self.assertEqual(r["partial_frame_bytes"], 100)
        self.assertEqual(r["parse_errors"], 0)

    def test_cut_tail_received_again_is_resent(self):
        # station #556: a resume from the last whole ITEM re-sends the item
        # data the cut frame carried; those bytes reached the receiver twice
        d = os.urandom(20000)
        head = hello("N0", 1, 0) + offer([d])
        cut = item(0, 8192, d[8192:16384])
        got = 100 - (len(cut) - 8192)
        s1 = self.cap(head + item(0, 0, d[:8192]) + cut[:100])
        s2 = self.cap(head + cut + item(0, 16384, d[16384:]) + msg(END))
        r = ocp_rx.resent_item_bytes([s1, s2])
        self.assertEqual(r["resent_item_bytes_received"], got)
        self.assertEqual(r["resent_after_cut_bytes"], got)
        self.assertEqual(r["unique_item_bytes_received"], 20000)
        self.assertEqual(r["item_bytes_received"], 20000 + got)
        # a cut before the ITEM's offset carries no item data
        s1 = self.cap(head + item(0, 0, d[:8192]) + cut[:4])
        r = ocp_rx.resent_item_bytes([s1, self.cap(head + cut + item(0, 16384, d[16384:]))])
        self.assertEqual((r["resent_item_bytes_received"], r["cut_item_bytes_received"]), (0, 0))
        self.assertEqual(r["partial_frame_bytes"], 4)

    def test_cut_tail_and_whole_resend_are_told_apart(self):
        # bytes first held from a whole ITEM count as re-sent but not as
        # after a cut; bytes held only from a cut tail count as both
        d = os.urandom(3000)
        head = hello("N0", 1, 0) + offer([d])
        cut = item(0, 1000, d[1000:3000])
        got = 500 - (len(cut) - 2000)
        s1 = self.cap(head + item(0, 0, d[:1000]) + cut[:500])
        s2 = self.cap(head + item(0, 0, d) + msg(END))
        r = ocp_rx.resent_item_bytes([s1, s2])
        self.assertEqual(r["resent_item_bytes_received"], 1000 + got)
        self.assertEqual(r["resent_after_cut_bytes"], got)
        self.assertEqual(r["unique_item_bytes_received"], 3000)

    def test_bytes_received_again_are_counted(self):
        d, e = os.urandom(10000), os.urandom(300)
        s1 = self.cap(hello("N0", 1, 0) + offer([d]) + item(0, 0, d[:8192]))
        # next session offers in another order and restarts d from offset 4096
        s2 = self.cap(hello("N0", 1, 0) + offer([e, d]) + item(1, 4096, d[4096:]) + item(0, 0, e))
        r = ocp_rx.resent_item_bytes([s1, s2])
        self.assertEqual(r["resent_item_bytes_received"], 8192 - 4096)
        self.assertEqual(r["unique_item_bytes_received"], 10300)
        self.assertEqual(r["item_bytes_received"], 8192 + 5904 + 300)

    def test_item_outside_offer_is_a_parse_error(self):
        r = ocp_rx.resent_item_bytes([self.cap(offer([b"x" * 10]) + item(3, 0, b"x"))])
        self.assertEqual(r["parse_errors"], 1)

    def test_corrupt_capture_is_a_parse_error_not_an_abort(self):
        # station #250: an ITEM whose length varint runs past 63 bits, after
        # a good session; the good capture still counts
        d = os.urandom(500)
        good = self.cap(hello("N0", 1, 0) + offer([d]) + item(0, 0, d) + msg(END))
        bad = self.cap(hello("N0", 1, 0) + offer([d]) + bytes([ITEM]) + b"\xff" * 10 + b"\x01")
        r = ocp_rx.resent_item_bytes([good, bad])
        self.assertEqual(r["sessions"], 2)
        self.assertEqual(r["parse_errors"], 1)
        self.assertEqual(r["unique_item_bytes_received"], 500)
        self.assertEqual(ocp_rx.auth_cost([good, bad])["parse_errors"], 1)
        # and in arm_c4's readers of the same captures, so PROGRESS frames and
        # bytes on the link become unknown (null) instead of looking valid
        self.assertEqual(arm_c4.progress_frames([good, bad])["parse_errors"], 1)
        self.assertIsNone(arm_c4.progress_cost([], [], [[good, bad]])["frames_on_link"])
        self.assertEqual(arm_c4.resume_points([good, bad])["parse_errors"], 1)

    def test_corrupt_hello_does_not_abort_the_count(self):
        # a HELLO whose capabilities count varint runs past 63 bits: hello_fields
        # says "not a HELLO" instead of raising out of split (station #250),
        # and the capture counts as corrupt, one parse error (Q28)
        body = b"OCP" + bytes([1, 0, 2]) + b"\xff" * 10 + b"\x01"
        raw = bytes([0x01, len(body)]) + body
        self.assertIsNone(ocp_rx.hello_fields(body))
        fs, tail, info = ocp_rx.split(raw)
        self.assertEqual(len(fs), 1)
        self.assertFalse(info["ok"])
        self.assertEqual(ocp_rx.resent_item_bytes([self.cap(raw)])["parse_errors"], 1)

    def test_malformed_hello_is_a_parse_error_and_the_next_capture_counts(self):
        # Q28: a malformed HELLO marks only its own capture corrupt; the good
        # capture after it is still counted by every reader
        d = os.urandom(300)
        good = self.cap(hello("N0", 1, 0) + offer([d]) + item(0, 0, d) + msg(END))
        for body in (b"OCP" + bytes([1, 0, 2]) + b"\xff" * 10 + b"\x01",  # caps varint too long
                     b"OCP" + bytes([5, 0, 2]),  # version list past the body
                     b"XYZ" + bytes([1, 0, 2, 0, 0, 0, 0])):  # not "OCP"
            bad = self.cap(bytes([0x01, len(body)]) + body + offer([d]) + item(0, 0, d) + msg(END))
            r = ocp_rx.resent_item_bytes([bad, good])
            self.assertEqual(r["parse_errors"], 1, body)
            self.assertEqual(r["sessions"], 2, body)  # as in the #250 test
            self.assertEqual(r["unique_item_bytes_received"], 300, body)
            self.assertEqual(ocp_rx.auth_cost([bad, good])["parse_errors"], 1, body)
            self.assertEqual(arm_c4.progress_frames([bad, good])["parse_errors"], 1, body)
            self.assertEqual(arm_c4.resume_points([bad, good])["parse_errors"], 1, body)

    def test_proxy_captures_down_bytes_per_connection(self):
        srv = socket.socket()
        srv.bind(("127.0.0.1", 0))
        srv.listen(1)
        prx = s0lib.CountingProxy(0, srv.getsockname()[1], "N1-data", capture_dir=self.tmp)
        try:
            c = socket.create_connection(("127.0.0.1", prx.ln.getsockname()[1]))
            u, _ = srv.accept()
            u.sendall(b"down bytes")
            c.sendall(b"up")
            self.assertEqual(u.recv(2), b"up")
            self.assertEqual(c.recv(10), b"down bytes")
            u.close()
            self.assertEqual(c.recv(1), b"")
            c.close()
        finally:
            prx.close()
            srv.close()
        with open(prx.captures()[0], "rb") as f:
            self.assertEqual(f.read(), b"down bytes")


class CompressedResume(unittest.TestCase):
    """arm_c4 (station #295, CMP-4): OCEANMAIL-MAIL 2 items and mid-item resumes."""

    MSG = b"From: a@x.test\r\nTo: b@y.test\r\nSubject: s\r\n\r\n" + b"hello resume " * 400 + b"\r\n"

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.n = 0

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def cap(self, raw):
        p = os.path.join(self.tmp, "c%03d.down" % self.n)
        self.n += 1
        with open(p, "wb") as f:
            f.write(raw)
        return p

    def test_mail_v2_item_is_stable_smaller_and_decodes(self):
        it = arm_c4.mail_v2_item(self.MSG)
        self.assertEqual(it, arm_c4.mail_v2_item(self.MSG))
        self.assertTrue(it.startswith(b"OCEANMAIL-MAIL 2\nfrom n0@s0.test\nrcpt n1@s0.test\n\n\xfd7zXZ"))
        self.assertLess(len(it), len(self.MSG))
        self.assertEqual(arm_c4.mail_v2_message(it), self.MSG)

    def test_mail_v2_reader_refuses_bad_items(self):
        it = arm_c4.mail_v2_item(self.MSG)
        head, body = it.split(b"\n\n", 1)
        for bad in (b"OCEANMAIL-MAIL 1" + it[16:],          # wrong version
                    head + b"\nexec x\n\n" + body,          # unknown header line
                    head.replace(b"\nrcpt n1@s0.test", b"") + b"\n\n" + body,  # no recipient
                    it[:-1],                                # xz stream cut short
                    it + b"x"):                             # bytes after the stream
            self.assertIsNone(arm_c4.mail_v2_message(bad), bad[:40])

    def test_drop_inside_an_item_then_resume_from_its_offset(self):
        d = arm_c4.mail_v2_item(os.urandom(30000))
        head = hello("N0", 1, 0) + offer([d])
        s1 = self.cap(head + item(0, 0, d[:8192]) + item(0, 8192, d[8192:16384])[:50])
        s2 = self.cap(head + item(0, 8192, d[8192:]) + msg(END))
        r = arm_c4.resume_points([s1, self.cap(b""), s2])
        self.assertEqual(r["sessions"], 2)
        self.assertEqual(r["parse_errors"], 0)
        self.assertEqual(r["mid_item_resumes"],
                         [{"fp": fingerprint(d).hex(), "session": 2, "offset": 8192, "size": len(d)}])

    def test_bytes_of_a_cut_item_frame_count_as_held(self):
        # the Rust receiver stores ITEM bytes as they arrive: after a cut
        # inside the second frame it resumes from 8192 + 3000
        d = arm_c4.mail_v2_item(os.urandom(30000))
        head = hello("N0", 1, 0) + offer([d])
        f2 = item(0, 8192, d[8192:16384])
        s1 = self.cap(head + item(0, 0, d[:8192]) + f2[:len(f2) - 8192 + 3000])
        s2 = self.cap(head + item(0, 11192, d[11192:]) + msg(END))
        r = arm_c4.resume_points([s1, s2])
        self.assertEqual(r["parse_errors"], 0)
        self.assertEqual([x["offset"] for x in r["mid_item_resumes"]], [11192])
        # a cut inside the frame header holds nothing more
        s3 = self.cap(head + item(0, 0, d[:8192]) + f2[:2])
        s4 = self.cap(head + item(0, 11192, d[11192:]))
        self.assertEqual(arm_c4.resume_points([s3, s4])["mid_item_resumes"], [])

    def test_restart_from_zero_or_a_gap_is_not_a_resume(self):
        d, e = os.urandom(20000), os.urandom(20000)
        s1 = self.cap(hello("N0", 1, 0) + offer([d, e]) + item(0, 0, d[:8192]) + item(1, 0, e[:4096]))
        # d starts over from 0; e skips ahead of what the receiver holds
        s2 = self.cap(hello("N0", 1, 0) + offer([d, e]) + item(0, 0, d) + item(1, 8192, e[8192:]))
        self.assertEqual(arm_c4.resume_points([s1, s2])["mid_item_resumes"], [])

    def test_whole_item_in_one_session_is_not_a_resume(self):
        d = os.urandom(5000)
        s1 = self.cap(hello("N0", 1, 0) + offer([d]) + item(0, 0, d) + msg(END))
        s2 = self.cap(hello("N0", 1, 0) + offer([d]) + item(0, 5000, b""))
        self.assertEqual(arm_c4.resume_points([s1, s2])["mid_item_resumes"], [])


def offer_entries(entries):
    """OFFER from raw entries: [(fingerprint, size, band, flags), ...]."""
    return msg(OFFER, uvarint(len(entries)) + b"".join(
        fp + uvarint(size) + bytes([band, flags]) for fp, size, band, flags in entries))


class ConflictingDuplicate(Base):
    """ocp-draft 4.1 rule 4 (#327): the same fingerprint twice in one OFFER with
    a different size, band or flags gives the later entry CUSTODY 2. It is not
    wanted, and the first entry is transferred and settled as usual."""

    data = b"q" * 300

    def check(self, later):
        fp = fingerprint(self.data)
        first = (fp, len(self.data), 1, 0)
        rc, out = self.respond(hello("N0", 1, 0) + offer_entries([first, later])
                               + item(0, 0, self.data) + msg(END))
        self.assertEqual(rc, 0)
        ms = messages(out)
        self.assertEqual([t for t, _ in ms], [HELLO, CUSTODY, WANT, CUSTODY])
        # the later entry is refused up front, with the HELLO
        self.assertEqual(ms[1], (CUSTODY, uvarint(1) + uvarint(1) + bytes([2])))
        # only the first entry is wanted, from offset 0
        self.assertEqual(ms[2], (WANT, uvarint(1) + uvarint(0) + uvarint(1) + uvarint(0) + uvarint(0)))
        # the first entry's custody is its own; the later entry gets no second record
        self.assertEqual(ms[3], (CUSTODY, uvarint(1) + uvarint(0) + bytes([0])))
        self.assertTrue(self.store.complete(fp))

    def test_later_entry_with_other_size_gets_custody_2(self):
        self.check((fingerprint(self.data), len(self.data) + 1, 1, 0))

    def test_later_entry_with_other_flags_gets_custody_2(self):
        self.check((fingerprint(self.data), len(self.data), 1, 1))

    def test_later_entry_with_other_band_is_a_band_refusal_first(self):
        # an entry outside the session band refuses the whole session (ERROR 3)
        # before rule 4 is reached, in the prototype as in Rust
        fp = fingerprint(self.data)
        rc, out = self.respond(hello("N0", 1, 0) + offer_entries([(fp, 300, 1, 0), (fp, 300, 2, 0)]))
        self.assertEqual(rc, 5)
        self.assertEqual(error_code(out), 3)

    def test_conflict_with_a_complete_first_entry(self):
        # the first entry is already held: CUSTODY 0 (repeat) for it, 2 for the later one
        fp = fingerprint(self.data)
        self.store.write(fp, 0, self.data)
        self.assertEqual(self.store.finish(fp, len(self.data)), 0)
        rc, out = self.respond(hello("N0", 1, 0) + offer_entries([(fp, 300, 1, 0), (fp, 301, 1, 0)]) + msg(END))
        self.assertEqual(rc, 0)
        ms = messages(out)
        self.assertEqual(ms[1], (CUSTODY, uvarint(2) + uvarint(0) + bytes([0]) + uvarint(1) + bytes([2])))
        self.assertEqual(ms[2], (WANT, uvarint(0)))

    def test_identical_duplicate_after_a_conflict_still_shares_the_first(self):
        fp = fingerprint(self.data)
        entries = [(fp, 300, 1, 0), (fp, 300, 1, 1), (fp, 300, 1, 0)]
        rc, out = self.respond(hello("N0", 1, 0) + offer_entries(entries) + item(0, 0, self.data) + msg(END))
        self.assertEqual(rc, 0)
        ms = messages(out)
        self.assertEqual(ms[1], (CUSTODY, uvarint(1) + uvarint(1) + bytes([2])))
        self.assertEqual(ms[-1], (CUSTODY, uvarint(2) + uvarint(0) + bytes([0]) + uvarint(2) + bytes([0])))


class ProgressCost(unittest.TestCase):
    """arm_c4 (station #329): PROGRESS counts from the Rust session lines and
    PROGRESS bytes from the receivers' captures."""

    SEND = ("[ocp-rs send 01:02:03] completed: version Some((0, 2)) custody 3/3 item_bytes=9000 "
            "progress_rx=4 | peer_offer=0 want=0 declined=0 pulled_custody=0 progress_tx=1 rc=0 "
            "timeline: hello@0.0s end@99.0s\n")
    RECV = ("[ocp-rs recv 01:02:03] peer Some(\"N0\") (unauthenticated) version Some((0, 2)) offer=3 want=3 "
            "declined=0 custody=3 progress_tx=4 | back_offer=0 back_custody=0 back_bytes=0 progress_rx=1 "
            "end: completed timeline: hello@0.0s offer@0.0s want@1.0s items@2.0s custody@98.0s end@99.0s\n")

    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, data):
        p = os.path.join(self.tmp, name)
        with open(p, "wb" if isinstance(data, bytes) else "w") as f:
            f.write(data)
        return p

    def test_counts_per_role_summed_over_sessions(self):
        s1 = self.put("sender-0-0.log", "[ocp-rs send 01:00:00] connecting\n" + self.SEND)
        s2 = self.put("sender-0-1.log", self.SEND)
        r = self.put("listener.log", "[ocp-rs recv 01:00:00] listening\n" + self.RECV)
        self.assertEqual(arm_c4.progress_counts([s1, s2], "send"), (2, 8, 2))
        self.assertEqual(arm_c4.progress_counts([r], "recv"), (4, 1, 1))

    def test_no_rust_lines_is_unknown_not_zero(self):
        py = self.put("listener.log", "[ocp.py recv] stored 3 items\n")
        self.assertEqual(arm_c4.progress_counts([py, os.path.join(self.tmp, "missing.log")], "recv"),
                         (None, None, 0))

    def test_frames_and_bytes_from_captures(self):
        prog = arm_c4.PROGRESS
        body = uvarint(1) + uvarint(0) + uvarint(300)        # one record: index 0, have 300
        whole = bytes([prog]) + uvarint(len(body)) + body
        other = bytes([CUSTODY]) + uvarint(2) + b"\x00\x00"
        c1 = self.put("a.down", whole + other + whole)
        c2 = self.put("b.down", whole + whole[:3])          # the second one cut off: not delivered
        r = arm_c4.progress_frames([c1, c2])
        self.assertEqual(r, {"frames": 3, "bytes": 3 * len(whole), "parse_errors": 0})

    def test_tagged_03_frames_count_their_tag(self):
        # station #126: a 0.3 PROGRESS is header + body + its 16-byte tag
        prog = arm_c4.PROGRESS
        body = uvarint(1) + uvarint(0) + uvarint(300)
        whole = bytes([prog]) + uvarint(len(body)) + body
        tag = b"\xa5" * 16
        responder = self.put("n1.down", hello03("N1") + whole + tag + whole + tag)
        r = arm_c4.progress_frames([responder])
        self.assertEqual(r, {"frames": 2, "bytes": 2 * (len(whole) + 16), "parse_errors": 0})
        plain = self.put("n2.down", whole)
        self.assertEqual(arm_c4.progress_frames([plain])["bytes"], len(whole))

    def test_cost_upper_bound_is_progress_sent(self):
        s = self.put("sender-0-0.log", self.SEND)
        r = self.put("listener.log", self.RECV)
        c = self.put("n0.down", b"")
        cost = arm_c4.progress_cost([s], [r], [[c]])
        self.assertEqual((cost["caller_sent"], cost["responder_sent"]), (1, 4))
        self.assertEqual(cost["extra_reverse_turns_max"], 5)
        self.assertEqual(cost["bytes_on_link"], 0)
        none = arm_c4.progress_cost([], [], [])
        self.assertIsNone(none["extra_reverse_turns_max"])

    def test_missing_responder_summary_is_unknown_not_zero(self):
        # station #135: the caller got two PROGRESS frames and the responder's
        # summary line is missing; the bound must not read that side as 0
        send = self.SEND.replace("progress_rx=4", "progress_rx=2").replace("progress_tx=1", "progress_tx=0")
        s = self.put("sender-0-0.log", send)
        r = self.put("listener.log", "[ocp-rs recv 01:02:03] listening\n")
        cost = arm_c4.progress_cost([s], [r], [])
        self.assertEqual((cost["caller_sent"], cost["caller_received"], cost["responder_sent"]), (0, 2, None))
        self.assertIsNone(cost["extra_reverse_turns_max"])
        self.assertEqual(cost["missing_summaries"], ["responder: no session summary"])
        # a side that is not Rust (rust-caller run) owes no summary
        self.assertEqual(arm_c4.progress_cost([s], [r], [], required=("caller",))["missing_summaries"], [])

    def test_one_of_two_summaries_missing_is_unknown(self):
        # two sessions, the responder logged only the one without PROGRESS:
        # the caller received more than the responder's summaries sent
        s1 = self.put("sender-0-0.log", self.SEND)
        s2 = self.put("sender-0-1.log", self.SEND)
        r = self.put("listener.log", self.RECV.replace("progress_tx=4", "progress_tx=0"))
        cost = arm_c4.progress_cost([s1, s2], [r], [])
        self.assertIsNone(cost["extra_reverse_turns_max"])
        self.assertEqual(cost["missing_summaries"], ["caller received 8 PROGRESS, responder summaries sent 0",
                                                     "caller logged 2 sessions with the HELLO reply, responder 1 with "
                                                     "the caller's HELLO"])

    def test_session_count_mismatch_is_unknown(self):
        # station #543 (#514 review N1): the second session's PROGRESS was all
        # lost in a drop and the responder's summary for it is missing; the
        # PROGRESS counts agree, the session counts do not
        quiet = self.SEND.replace("progress_rx=4", "progress_rx=0")
        s1 = self.put("sender-0-0.log", quiet)
        s2 = self.put("sender-0-1.log", quiet.replace("completed:", "io error:"))
        r = self.put("listener.log", self.RECV.replace("progress_rx=1", "progress_rx=2"))
        cost = arm_c4.progress_cost([s1, s2], [r], [])
        self.assertEqual((cost["caller_hello_sessions"], cost["responder_hello_sessions"]), (2, 1))
        self.assertIsNone(cost["extra_reverse_turns_max"])
        self.assertEqual(cost["missing_summaries"],
                         ["caller logged 2 sessions with the HELLO reply, responder 1 with the caller's HELLO"])
        # a Python responder (rust-caller run) is not compared
        one = arm_c4.progress_cost([s1, s2], [r], [], required=("caller",))
        self.assertEqual(one["missing_summaries"], [])
        self.assertIsNone(one["caller_hello_sessions"])

    def test_sessions_before_hello_are_not_compared(self):
        # a connect only the responder saw: its summary has version None and
        # nothing else; a clean two-session run stays known
        s1 = self.put("sender-0-0.log", self.SEND)
        s2 = self.put("sender-0-1.log", self.SEND)
        early = ("[ocp-rs recv 01:02:04] peer None (unauthenticated) version None offer=0 want=0 declined=0 "
                 "custody=0 progress_tx=0 | back_offer=0 back_custody=0 back_bytes=0 progress_rx=0 "
                 "end: io error timeline: end@1.0s\n")
        r = self.put("listener.log", self.RECV + early + self.RECV)
        cost = arm_c4.progress_cost([s1, s2], [r], [])
        self.assertEqual((cost["caller_hello_sessions"], cost["responder_hello_sessions"]), (2, 2))
        self.assertEqual(cost["missing_summaries"], [])
        self.assertEqual(cost["extra_reverse_turns_max"], 10)

    def test_hello_reply_lost_is_not_a_missing_summary(self):
        # #554 Codex P2: the drop came after the responder got the caller's
        # HELLO and before the caller got the reply. Both summaries are
        # there: the responder's says Some, the caller's None, and the
        # responder never got an OFFER. The bound stays known.
        lost = ("[ocp-rs send 01:05:00] io error: version None custody 0/3 item_bytes=0 progress_rx=0 | "
                "peer_offer=0 want=0 declined=0 pulled_custody=0 progress_tx=0 rc=4 timeline: hello@0.0s end@30.0s\n")
        s1 = self.put("sender-0-0.log", self.SEND)
        s2 = self.put("sender-0-1.log", lost)
        half = self.RECV.replace("progress_tx=4", "progress_tx=0").replace("progress_rx=1", "progress_rx=0").replace(
            "timeline: hello@0.0s offer@0.0s want@1.0s items@2.0s custody@98.0s end@99.0s",
            "timeline: hello@0.0s offer@0.0s want@0.1s end@30.0s")
        r = self.put("listener.log", self.RECV + half)
        cost = arm_c4.progress_cost([s1, s2], [r], [])
        self.assertEqual((cost["caller_hello_sessions"], cost["responder_hello_sessions"],
                          cost["responder_want_sessions"]), (1, 2, 1))
        self.assertEqual(cost["missing_summaries"], [])
        self.assertEqual(cost["extra_reverse_turns_max"], 5)

    def test_missing_caller_summary_after_offer_is_unknown(self):
        # the responder got the caller's WANT in two sessions, the caller
        # logged one
        s = self.put("sender-0-0.log", self.SEND)
        quiet = self.RECV.replace("progress_tx=4", "progress_tx=0").replace("progress_rx=1", "progress_rx=0")
        r = self.put("listener.log", self.RECV + quiet)
        cost = arm_c4.progress_cost([s], [r], [])
        self.assertIsNone(cost["extra_reverse_turns_max"])
        self.assertEqual(cost["missing_summaries"],
                         ["responder logged 2 sessions with the caller's WANT, caller 1 with the HELLO reply"])

    def test_01_sessions_are_not_counted_past_want(self):
        # 0.1 marks items@ right after the responder's own send, so it says
        # nothing about the caller; a lost HELLO reply at 0.1 stays known
        v01 = self.RECV.replace("Some((0, 2))", "Some((0, 1))").replace("progress_tx=4", "progress_tx=0") \
            .replace("progress_rx=1", "progress_rx=0").replace("want@1.0s ", "")
        s = self.put("sender-0-0.log", self.SEND.replace("progress_rx=4", "progress_rx=0").replace(
            "progress_tx=1", "progress_tx=0").replace("Some((0, 2))", "Some((0, 1))"))
        lost = ("[ocp-rs send 01:05:00] io error: version None custody 0/3 item_bytes=0 progress_rx=0 | "
                "peer_offer=0 want=0 declined=0 pulled_custody=0 progress_tx=0 rc=4 timeline: hello@0.0s end@30.0s\n")
        s2 = self.put("sender-0-1.log", lost)
        r = self.put("listener.log", v01 + v01)
        cost = arm_c4.progress_cost([s, s2], [r], [])
        self.assertEqual(cost["responder_want_sessions"], 0)
        self.assertEqual(cost["missing_summaries"], [])


class Turnarounds(unittest.TestCase):
    """arm_c4 (station #331, gate OCP-5): radio turnarounds per session from
    the TNC control transcripts. The base case is the BUFFER pattern of a
    real good/small two-way S0 run (one call, five turns)."""

    T0 = 1797352824.0   # 16:40:24 UTC

    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def ctl(self, name, lines):
        p = os.path.join(self.tmp, name)
        with open(p, "w") as f:
            for t, d, ln in lines:
                f.write("%.3f %s %s\n" % (self.T0 + t, d, ln))
        return p

    def hms(self, at):
        tod = self.T0 + at
        return "%02d:%02d:%06.3f" % ((tod // 3600) % 24, (tod // 60) % 60, tod % 60)

    def sender(self, name, at, end="complete", progress_rx=0, progress_tx=0, version="Some((0, 2))",
               timeline="hello@0.0s"):
        p = os.path.join(self.tmp, name)
        with open(p, "w") as f:
            f.write("[ocp tnc %s] CONNECTED N0 N1 2300 (attempt 1)\n" % self.hms(at))
            f.write("[ocp-rs send 16:41:27] %s: version %s custody 1/1 item_bytes=592 progress_rx=%d | "
                    "peer_offer=1 want=1 declined=0 pulled_custody=1 progress_tx=%d rc=0 timeline: %s\n"
                    % (end, version, progress_rx, progress_tx, timeline))
        return p

    def listener(self, name, at, progress_tx=0, timeline="hello@0.0s"):
        p = os.path.join(self.tmp, name)
        with open(p, "w") as f:
            f.write("[ocp tnc %s] listening on TNC port 20010 as N1\n" % self.hms(at - 60))
            f.write("[ocp tnc %s] CONNECTED N0 N1 2300\n" % self.hms(at))
            f.write('[ocp-rs recv 16:41:27] peer Some("N0") (unauthenticated) version Some((0, 2)) offer=1 want=1 '
                    "declined=0 custody=1 progress_tx=%d | back_offer=1 back_custody=1 back_bytes=592 "
                    "progress_rx=0 end: complete timeline: %s\n" % (progress_tx, timeline))
        return p

    # caller N0 and responder N1 of one call; times in seconds from T0
    CALLER = [(-8, "up", "CONNECT N0 N1"), (-7, "down", "BUFFER 0"), (0.45, "down", "CONNECTED N0 N1 2300"),
              (0.75, "down", "BUFFER 39"), (14.1, "down", "BUFFER 0"), (21.8, "down", "BUFFER 606"),
              (37.8, "down", "BUFFER 0"), (47.0, "up", "DISCONNECT"), (47.8, "down", "BUFFER 7"),
              (56.9, "down", "BUFFER 0"), (63.1, "down", "DISCONNECTED")]
    RESPONDER = [(-9, "down", "BUFFER 0"), (3.2, "down", "CONNECTED N0 N1 2300"), (11.8, "down", "BUFFER 46"),
                 (25.8, "down", "BUFFER 0"), (35.0, "down", "BUFFER 128"), (35.0, "down", "BUFFER 512"),
                 (35.8, "down", "BUFFER 612"), (53.6, "down", "BUFFER 0"), (63.2, "down", "DISCONNECTED")]

    def test_whole_two_way_session_is_five_turns_and_passes(self):
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", self.RESPONDER),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual(len(r["sessions"]), 1)
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["end"], s["version"], s["progress"], s["check"]),
                         (5, "complete", "0.2", 0, "PASS"))
        self.assertTrue(s["caller_disconnected"])
        self.assertEqual((r["checked"], r["failed"], r["insufficient"], r["max_checked"]), (1, 0, 0, 5))
        self.assertIsNone(s["reason"])

    def test_over_five_with_progress_is_insufficient_not_pass(self):
        # station #139: six or more turns and a PROGRESS frame whose turn the
        # transcripts do not show. It may explain the extra turns or not, so
        # the session is neither PASS nor FAIL.
        caller = sorted(self.CALLER + [(40.0, "down", "BUFFER 5"), (44.0, "down", "BUFFER 0")])
        responder = sorted(self.RESPONDER + [(39.0, "down", "BUFFER 0"), (45.0, "down", "BUFFER 300")])
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45, progress_tx=1)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["progress"], s["check"]), (7, 1, "INSUFFICIENT"))
        self.assertIn("PROGRESS", s["reason"])
        self.assertEqual((r["checked"], r["failed"], r["insufficient"], r["max_checked"]), (1, 0, 1, None))

    def test_six_turns_and_one_progress_is_insufficient(self):
        # the second case reproduced on #492: one extra run (the responder
        # writes again after the caller's last turn), one PROGRESS received
        responder = sorted(self.RESPONDER + [(39.0, "down", "BUFFER 0"), (50.0, "down", "BUFFER 20")])
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45, progress_rx=1)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["check"]), (6, "INSUFFICIENT"))

    def test_missing_responder_transcript_is_insufficient(self):
        # the first case reproduced on #492: caller turns alone are one run
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), os.path.join(self.tmp, "none.log"),
                               [self.sender("sender-0-0.log", 0.45)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["check"], s["reason"]), (1, "INSUFFICIENT", "no responder transcript"))
        self.assertEqual((r["checked"], r["failed"], r["insufficient"]), (1, 0, 1))

    def test_responder_transcript_without_the_session_is_insufficient(self):
        # a responder transcript from another run, or one cut short
        other = [(t + 600, d, ln) for t, d, ln in self.RESPONDER]
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", other),
                               [self.sender("sender-0-0.log", 0.45)])
        s = r["sessions"][0]
        self.assertEqual((s["check"], s["reason"]), ("INSUFFICIENT", "no session in the responder transcript"))

    def test_responder_turns_not_seen_is_insufficient(self):
        # connected, but no BUFFER reports from the responder's TNC
        responder = [x for x in self.RESPONDER if not x[2].startswith("BUFFER")]
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual((r["sessions"][0]["check"], r["sessions"][0]["reason"]),
                         ("INSUFFICIENT", "no responder turn seen"))

    def test_rust_session_without_a_call_in_the_caller_transcript_is_insufficient(self):
        r = arm_c4.turnarounds(os.path.join(self.tmp, "none.log"), self.ctl("r.log", self.RESPONDER),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual([(s["turnarounds"], s["check"], s["reason"]) for s in r["sessions"]],
                         [(None, "INSUFFICIENT", "no call in the caller transcript")])

    def test_rust_session_without_a_call_keeps_its_place(self):
        # station #513 review (Codex): two Rust calls, and the caller's
        # transcript shows only the second. The first call's placeholder
        # comes first, so resume_wait() gives session 2 the second call's
        # times and session 1 none.
        senders = [self.sender("sender-0-0.log", -99.55), self.sender("sender-0-1.log", 0.45)]
        caller = [(-100, "down", "BUFFER 0")] + self.CALLER
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", self.RESPONDER), senders)
        self.assertEqual([(s["turnarounds"], s["check"]) for s in r["sessions"]], [(None, "INSUFFICIENT"), (5, "PASS")])
        w = arm_c4.resume_wait({"sessions": 2, "mid_item_resumes": [
            {"fp": "ab" * 16, "session": 1, "offset": 1, "size": 9},
            {"fp": "cd" * 16, "session": 2, "offset": 1, "size": 9}]}, r)
        self.assertTrue(w["matched"])
        self.assertEqual([(x["session"], x["connect_to_item_s"]) for x in w["sessions"]], [(1, None), (2, 21.35)])

    def test_progress_while_the_other_buffer_is_full_adds_no_turn(self):
        # Mercury turns the link round inside the responder's write: no
        # BUFFER edge for the responder, and the caller's PROGRESS and its
        # final CUSTODY, BYE are one run. The count can only be low.
        caller = sorted(self.CALLER + [(40.0, "down", "BUFFER 5"), (44.0, "down", "BUFFER 0")])
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", self.RESPONDER),
                               [self.sender("sender-0-0.log", 0.45, progress_tx=1)])
        self.assertEqual((r["sessions"][0]["turnarounds"], r["sessions"][0]["check"]), (5, "PASS"))

    def test_an_extra_turn_without_progress_fails(self):
        caller = sorted(self.CALLER + [(40.0, "down", "BUFFER 5"), (44.0, "down", "BUFFER 0")])
        responder = sorted(self.RESPONDER + [(39.0, "down", "BUFFER 0"), (45.0, "down", "BUFFER 300")])
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual((r["sessions"][0]["turnarounds"], r["sessions"][0]["check"]), (7, "FAIL"))
        self.assertEqual(r["failed"], 1)

    # Station #646: seven runs, the caller's at 40 s and the responder's at
    # 45 s being the two extra ones (caller CONNECTED at 0.45 s)
    EXTRA_C = [(40.0, "down", "BUFFER 5"), (44.0, "down", "BUFFER 0")]
    EXTRA_R = [(39.0, "down", "BUFFER 0"), (45.0, "down", "BUFFER 300")]

    def seven(self, timeline, progress_tx=1, progress_rx=0, listener=None):
        return arm_c4.turnarounds(
            self.ctl("c.log", sorted(self.CALLER + self.EXTRA_C)), self.ctl("r.log", sorted(self.RESPONDER + self.EXTRA_R)),
            [self.sender("sender-0-0.log", 0.45, progress_tx=progress_tx, progress_rx=progress_rx, timeline=timeline)],
            [listener] if listener else [])

    def test_progress_in_its_own_turn_is_not_a_turnaround(self):
        # the caller's PROGRESS (39.5 s after its CONNECTED) opens the run at
        # 40 s and it writes nothing else before the responder's next run:
        # ocp-draft 7.3's PROGRESS turn, not one of 7.2's five
        r = self.seven("hello@0.0s want@14.0s return-items@35.0s progress@39.5s end@62.0s")
        s = r["sessions"][0]
        self.assertEqual(s["progress_turns"], [{"at": 39.5, "side": "caller", "turn": 5, "own_turn": True,
                                                "progress_only": True}])
        self.assertEqual((s["turnarounds"], s["turnarounds_without_progress"], s["check"], s["reason"]),
                         (7, 5, "PASS", None))
        self.assertEqual(r["max_checked"], 5)

    def test_progress_inside_a_data_turn_leaves_the_extra_turns(self):
        # sent while the caller's buffer still held its ITEMs (21.8-37.8 s):
        # it rides in that turn, so the runs at 40 and 45 s stay and fail
        r = self.seven("hello@0.0s want@14.0s progress@29.5s end@62.0s")
        s = r["sessions"][0]
        self.assertEqual(s["progress_turns"], [{"at": 29.5, "side": "caller", "turn": 3, "own_turn": False,
                                                "progress_only": False}])
        self.assertEqual((s["turnarounds_without_progress"], s["check"]), (7, "FAIL"))

    def test_a_turn_opened_by_progress_that_carries_more_is_a_turnaround(self):
        # the caller enters another phase (and writes) inside the turn
        r = self.seven("hello@0.0s want@14.0s progress@39.5s custody@41.0s end@62.0s")
        s = r["sessions"][0]
        self.assertEqual([(x["own_turn"], x["progress_only"]) for x in s["progress_turns"]], [(True, False)])
        self.assertEqual((s["turnarounds_without_progress"], s["check"]), (7, "FAIL"))

    def test_a_phase_at_the_next_turns_start_is_not_decided(self):
        # #655 review (Codex): custody 44.3 s after CONNECTED (44.75 s) is
        # within 0.5 s of the responder's run at 45 s, so it may have gone
        # in the PROGRESS turn: neither PASS nor FAIL
        r = self.seven("hello@0.0s want@14.0s progress@39.5s custody@44.3s end@62.0s")
        s = r["sessions"][0]
        self.assertEqual([(x["own_turn"], x["progress_only"]) for x in s["progress_turns"]], [(True, None)])
        self.assertEqual((s["check"], s["reason"]),
                         ("INSUFFICIENT", "over 5 with 1 PROGRESS frame(s) not matched to a turn or not decided"))
        # one earlier, clearly inside the turn: FAIL; clearly after it: PASS
        s = self.seven("hello@0.0s progress@39.5s custody@43.5s end@62.0s")["sessions"][0]
        self.assertEqual(s["check"], "FAIL")
        s = self.seven("hello@0.0s progress@39.5s custody@45.5s end@62.0s")["sessions"][0]
        self.assertEqual(s["check"], "PASS")

    def test_unmatched_progress_keeps_the_session_insufficient(self):
        # no BUFFER rise within 2 s of the send and the caller's buffer empty
        r = self.seven("hello@0.0s want@14.0s progress@16.0s end@62.0s")
        s = r["sessions"][0]
        self.assertEqual(s["progress_turns"][0]["turn"], None)
        self.assertEqual((s["check"], s["reason"]),
                         ("INSUFFICIENT", "over 5 with 1 PROGRESS frame(s) not matched to a turn or not decided"))
        self.assertEqual((r["insufficient"], r["max_checked"]), (1, None))

    def test_progress_without_a_send_time_is_unmatched(self):
        # a binary from before #646 logs no progress@ mark
        s = self.seven("hello@0.0s want@14.0s end@62.0s")["sessions"][0]
        self.assertEqual((s["progress_turns"], s["check"]), ([], "INSUFFICIENT"))

    def test_responder_progress_is_placed_from_its_listener_log(self):
        # the responder's PROGRESS (41.6 s after its CONNECTED line at 3.25 s)
        # opens the run at 45 s; without it the caller's runs at 40 and
        # 47.8 s join, so five are left
        lst = self.listener("listener.log", 3.25, progress_tx=1,
                            timeline="hello@0.0s want@8.0s items@8.6s progress@41.6s custody@50.0s end@60.0s")
        s = self.seven("hello@0.0s end@62.0s", progress_tx=0, progress_rx=1, listener=lst)["sessions"][0]
        self.assertEqual(s["progress_turns"], [{"at": 44.4, "side": "responder", "turn": 6, "own_turn": True,
                                                "progress_only": True}])
        self.assertEqual((s["turnarounds_without_progress"], s["check"]), (5, "PASS"))
        # and with no listener log the responder's PROGRESS has no send time
        s = self.seven("hello@0.0s end@62.0s", progress_tx=0, progress_rx=1)["sessions"][0]
        self.assertEqual((s["check"], s["reason"]),
                         ("INSUFFICIENT", "over 5 with 1 PROGRESS frame(s) not matched to a turn or not decided"))

    # Station #676: Mercury's "BUFFER 1" / "BUFFER 0" in one millisecond,
    # as in the 10 s delay runs, is no OCP write
    def test_a_buffer_blip_is_not_a_turn(self):
        # a responder blip at 58 s, after the caller's last turn (as in seed
        # 1 small at 10 s): counted, it would be a sixth run
        responder = sorted(self.RESPONDER + [(58.0, "down", "BUFFER 1"), (58.0004, "down", "BUFFER 0")])
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["turnarounds_raw"], s["blips"], s["check"]), (5, 6, 1, "PASS"))

    def test_a_two_byte_write_is_a_turn(self):
        # the smallest OCP frame, even if Mercury confirms it at once
        responder = sorted(self.RESPONDER + [(58.0, "down", "BUFFER 2"), (58.0004, "down", "BUFFER 0")])
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["turnarounds_raw"], s["blips"], s["check"]), (6, 6, 0, "FAIL"))

    def test_a_one_byte_rise_that_stays_is_a_turn(self):
        # only the same-millisecond fall marks a blip
        responder = sorted(self.RESPONDER + [(58.0, "down", "BUFFER 1"), (59.0, "down", "BUFFER 0")])
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual(r["sessions"][0]["turnarounds"], 6)

    def test_a_blip_is_one_logged_millisecond_whatever_the_epoch(self):
        # #685 review (Codex): reports 1 ms apart are two milliseconds, at
        # any epoch (float error made .699 -> .700 differ from .698 -> .699)
        for at in (58.698, 58.699):
            responder = sorted(self.RESPONDER + [(at, "down", "BUFFER 1"), (at + 0.001, "down", "BUFFER 0")])
            r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                                   [self.sender("sender-0-0.log", 0.45)])
            self.assertEqual(r["sessions"][0]["turnarounds"], 6, at)
        # one time for both, in log order (a stable sort on the time alone)
        responder = sorted(self.RESPONDER + [(58.699, "down", "BUFFER 1"), (58.699, "down", "BUFFER 0")],
                           key=lambda x: x[0])
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        self.assertEqual((r["sessions"][0]["turnarounds"], r["sessions"][0]["blips"]), (5, 1))

    def test_a_blip_inside_a_run_does_not_split_it(self):
        # the responder answers in two writes (8 s, 12 s) with a caller blip
        # between them, and a caller blip at 16 s comes before its ITEM write
        # at 20 s: one run each, starting at the real writes
        caller = [(-8, "up", "CONNECT N0 N1"), (0.45, "down", "CONNECTED N0 N1 2300"),
                  (0.75, "down", "BUFFER 39"), (5.0, "down", "BUFFER 0"),
                  (11.0, "down", "BUFFER 1"), (11.0004, "down", "BUFFER 0"),
                  (16.0, "down", "BUFFER 1"), (16.0004, "down", "BUFFER 0"),
                  (20.0, "down", "BUFFER 600"), (25.0, "down", "BUFFER 0"),
                  (44.0, "up", "DISCONNECT"), (45.0, "down", "BUFFER 7"), (50.0, "down", "BUFFER 0"),
                  (60.0, "down", "DISCONNECTED")]
        responder = [(3.2, "down", "CONNECTED N0 N1 2300"), (8.0, "down", "BUFFER 46"), (10.0, "down", "BUFFER 0"),
                     (12.0, "down", "BUFFER 50"), (14.0, "down", "BUFFER 0"),
                     (30.0, "down", "BUFFER 612"), (40.0, "down", "BUFFER 0"), (60.1, "down", "DISCONNECTED")]
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 0.45)])
        s = r["sessions"][0]
        self.assertEqual((s["turnarounds"], s["turnarounds_raw"], s["blips"], s["check"]), (5, 7, 2, "PASS"))
        self.assertEqual(s["turn_starts"], [[0.3, "caller"], [7.55, "responder"], [19.55, "caller"],
                                            [29.55, "responder"], [44.55, "caller"]])

    def test_dropped_python_and_listening_sessions(self):
        # a dropped call (link loss, no DISCONNECT from us), then a call
        # with no Rust caller line (Python prototype), then a call to this
        # node that it answered (not one it placed)
        caller = [(0, "up", "CONNECT N0 N1"), (1, "down", "CONNECTED N0 N1 2300"), (2, "down", "BUFFER 39"),
                  (9, "down", "DISCONNECTED"),
                  (20, "up", "CONNECT N0 N1"), (21, "down", "CONNECTED N0 N1 2300"), (22, "down", "BUFFER 39"),
                  (25, "down", "BUFFER 0"), (30, "up", "DISCONNECT"), (31, "down", "DISCONNECTED"),
                  (40, "down", "CONNECTED N2 N0 2300"), (41, "down", "BUFFER 9"), (45, "down", "DISCONNECTED")]
        responder = [(1.5, "down", "CONNECTED N0 N1 2300"), (5, "down", "BUFFER 46"), (9.5, "down", "DISCONNECTED"),
                     (21.5, "down", "CONNECTED N0 N1 2300"), (26, "down", "BUFFER 46"), (27, "down", "BUFFER 0")]
        r = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", responder),
                               [self.sender("sender-0-0.log", 1, end="link closed in phase items")])
        self.assertEqual([(s["turnarounds"], s["end"], s["caller_disconnected"], s["check"]) for s in r["sessions"]],
                         [(2, "link closed in phase items", False, None), (2, None, True, None)])
        self.assertEqual((r["checked"], r["max_checked"]), (0, None))

    def test_0_1_sessions_are_not_checked(self):
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", self.RESPONDER),
                               [self.sender("sender-0-0.log", 0.45, version="Some((0, 1))")])
        self.assertEqual((r["sessions"][0]["version"], r["sessions"][0]["check"]), ("0.1", None))

    def test_missing_transcripts_give_no_sessions(self):
        r = arm_c4.turnarounds(os.path.join(self.tmp, "x"), os.path.join(self.tmp, "y"))
        self.assertEqual((r["sessions"], r["checked"]), ([], 0))

    def test_turn_starts_are_seconds_after_connected(self):
        r = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", self.RESPONDER))
        self.assertEqual(r["sessions"][0]["turn_starts"],
                         [[0.3, "caller"], [11.35, "responder"], [21.35, "caller"], [34.55, "responder"],
                          [47.35, "caller"]])

    def test_resume_wait_is_the_callers_turn_after_want(self):
        # station #330: a dropped call, then a call that resumes item 1 mid-way;
        # the ITEM goes out in the caller's second turn, after the WANT
        caller = [(0, "up", "CONNECT N0 N1"), (1, "down", "CONNECTED N0 N1 2300"), (2, "down", "BUFFER 900"),
                  (9, "down", "DISCONNECTED")] + [(100 + t, d, ln) for t, d, ln in self.CALLER]
        responder = [(1.5, "down", "CONNECTED N0 N1 2300"), (9.5, "down", "DISCONNECTED")] + \
            [(100 + t, d, ln) for t, d, ln in self.RESPONDER]
        ta = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", responder))
        rp = {"sessions": 2, "mid_item_resumes": [{"fp": "ab" * 16, "session": 2, "offset": 4096, "size": 9000}]}
        w = arm_c4.resume_wait(rp, ta)
        self.assertTrue(w["matched"])
        self.assertEqual(w["sessions"], [{"session": 2, "fp": "abababab", "offset": 4096, "size": 9000,
                                          "connect_to_item_s": 21.35, "turnarounds_before_item": 2,
                                          "saving_max_s": 21.05}])

    def test_resume_wait_needs_calls_and_captures_to_match(self):
        ta = arm_c4.turnarounds(self.ctl("c.log", self.CALLER), self.ctl("r.log", self.RESPONDER))
        rp = {"sessions": 2, "mid_item_resumes": [{"fp": "ab" * 16, "session": 2, "offset": 1, "size": 9}]}
        self.assertEqual(arm_c4.resume_wait(rp, ta), {"matched": False, "sessions": []})
        # no ITEM turn seen (the call dropped before the caller's second turn)
        short = [x for x in self.CALLER if x[0] < 20 or x[2] == "DISCONNECTED"]
        ta = arm_c4.turnarounds(self.ctl("c2.log", short), self.ctl("r2.log", self.RESPONDER))
        w = arm_c4.resume_wait({"sessions": 1, "mid_item_resumes": [dict(rp["mid_item_resumes"][0], session=1)]}, ta)
        self.assertEqual((w["sessions"][0]["connect_to_item_s"], w["sessions"][0]["turnarounds_before_item"],
                          w["sessions"][0]["saving_max_s"]), (None, None, None))

    def test_resume_wait_unknown_when_the_item_report_is_missed(self):
        # station #330 review: without the ITEM's BUFFER report WANT and
        # CUSTODY merge into one responder turn and the BYE would pass for
        # the ITEM; three turns are too few to tell, so no wait
        caller = [x for x in self.CALLER if x[0] != 21.8]
        ta = arm_c4.turnarounds(self.ctl("c.log", caller), self.ctl("r.log", self.RESPONDER))
        self.assertEqual([side for _, side in ta["sessions"][0]["turn_starts"]], ["caller", "responder", "caller"])
        w = arm_c4.resume_wait({"sessions": 1, "mid_item_resumes": [
            {"fp": "ab" * 16, "session": 1, "offset": 1, "size": 9}]}, ta)
        self.assertTrue(w["matched"])
        self.assertEqual((w["sessions"][0]["connect_to_item_s"], w["sessions"][0]["turnarounds_before_item"],
                          w["sessions"][0]["saving_max_s"]), (None, None, None))

    def test_resume_wait_unknown_when_the_callers_opening_turn_is_unseen(self):
        # station #330 review: the HELLO/OFFER write fell between BUFFER
        # reports, so the first turn seen is the responder's WANT; the
        # caller's next turn is the ITEM, but nothing shows that, so no wait
        ta = {"sessions": [{"turn_starts": [[11.35, "responder"], [21.35, "caller"], [34.55, "responder"],
                                            [47.35, "caller"]]}]}
        w = arm_c4.resume_wait({"sessions": 1, "mid_item_resumes": [
            {"fp": "ab" * 16, "session": 1, "offset": 1, "size": 9}]}, ta)
        self.assertTrue(w["matched"])
        self.assertEqual((w["sessions"][0]["connect_to_item_s"], w["sessions"][0]["turnarounds_before_item"],
                          w["sessions"][0]["saving_max_s"]), (None, None, None))


def hello03(station, key_id=b"lab-0123456789abcdef"):
    """A HELLO listing 0.1 to 0.3 with the 0.3 handshake fields (key_id,
    32-byte ephemeral, 16-byte tag) after `sealing`."""
    s = station.encode()
    ext = uvarint(len(key_id)) + key_id + bytes(32) + bytes(16)
    return msg(HELLO, b"OCP" + bytes([3, 0, 1, 0, 2, 0, 3]) + uvarint(0) + uvarint(len(s)) + s + bytes([1, 0]) + ext)


TAG = b"\xa5" * 16


class PeerAuthCost(unittest.TestCase):
    """Station #312: ocp_rx splits OCP 0.3 streams (a 16-byte tag after each
    authenticated frame) and arm_c4 reports the cost of peer authentication."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def put(self, name, data):
        p = os.path.join(self.tmp, name)
        with open(p, "wb" if isinstance(data, bytes) else "w") as f:
            f.write(data)
        return p

    def caller_stream(self, d):
        # HELLO and its OFFER untagged; everything after tagged, BYE too
        return (hello03("N0") + offer([d]) + item(0, 0, d) + TAG + msg(END) + TAG + msg(BYE) + TAG)

    def responder_stream(self):
        # everything after the responder's HELLO is tagged; ERROR never is
        return hello03("N1") + want([(0, [(0, 100)])]) + TAG + msg(CUSTODY, b"\x00\x00") + TAG + msg(ERROR, b"\x00")

    def test_split_caller_and_responder(self):
        d = os.urandom(3000)
        fs, tail, info = ocp_rx.split(self.caller_stream(d))
        self.assertEqual([t for t, _ in fs], [HELLO, OFFER, ITEM, END, BYE])
        self.assertEqual((tail, info["role"], info["tags"], info["version_03"]), (0, "caller", 3, True))
        self.assertEqual(info["hello_ext_bytes"], 1 + 20 + 32 + 16)
        fs, tail, info = ocp_rx.split(self.responder_stream())
        self.assertEqual([t for t, _ in fs], [HELLO, WANT, CUSTODY, ERROR])
        self.assertEqual((info["role"], info["tags"]), ("responder", 2))

    def test_cut_tag_leaves_frame_in_tail(self):
        d = os.urandom(500)
        raw = self.caller_stream(d)
        cut = raw.index(item(0, 0, d)) + len(item(0, 0, d)) + 5
        fs, tail, info = ocp_rx.split(raw[:cut])
        self.assertEqual([t for t, _ in fs], [HELLO, OFFER])
        self.assertEqual(tail, len(item(0, 0, d)) + 5)
        self.assertTrue(info["ok"])

    def test_03_resume_resends_the_cut_item(self):
        # station #556: under 0.3 the receiver checks an ITEM's tag before
        # storing it, so a resume starts at the last whole ITEM and the cut
        # frame's data comes again; a frame cut in its tag counts its data,
        # never the tag bytes
        d = os.urandom(20000)
        whole = item(0, 0, d[:8192]) + TAG
        second = item(0, 8192, d[8192:16384])
        for cut_at, got in ((600, 600 - (len(second) - 8192)), (len(second) + 5, 8192)):
            s1 = self.put("s1.down", hello03("N0") + offer([d]) + whole + (second + TAG)[:cut_at])
            s2 = self.put("s2.down", hello03("N0") + offer([d]) + second + TAG
                          + item(0, 16384, d[16384:]) + TAG + msg(END) + TAG)
            with open(s1, "rb") as f:
                fs, tail, info = ocp_rx.split(f.read())
            self.assertEqual((tail, info["version_03"]), (cut_at, True))
            r = ocp_rx.resent_item_bytes([s1, s2])
            self.assertEqual(r["parse_errors"], 0)
            self.assertEqual(r["cut_item_bytes_received"], got, cut_at)
            self.assertEqual(r["resent_item_bytes_received"], got, cut_at)
            self.assertEqual(r["resent_after_cut_bytes"], got, cut_at)
            self.assertEqual(r["unique_item_bytes_received"], 20000)
            # resume_points sees the same data as held, never the tag
            self.assertEqual(arm_c4._cut_item((second + TAG)[:cut_at])[1][-got:], d[8192:8192 + got])

    def test_lone_hello_has_no_role(self):
        # a caller capture cut before its OFFER is whole (#446 review N1)
        d = os.urandom(500)
        raw = self.caller_stream(d)
        cut = self.put("cut.down", raw[:len(hello03("N0")) + 3])
        fs, tail, info = ocp_rx.split(raw[:len(hello03("N0")) + 3])
        self.assertEqual(([t for t, _ in fs], tail, info["role"]), ([HELLO], 3, None))
        c = ocp_rx.auth_cost([cut])
        self.assertEqual((c["caller"]["sessions"], c["responder"]["sessions"]), (0, 0))
        self.assertEqual((c["unknown"]["sessions"], c["unknown"]["sessions_03"]), (1, 1))

    def test_03_hello_that_fits_no_layout_is_a_parse_error(self):
        # #446 review N2: frames after the 0.3 HELLO parse untagged only
        raw = hello03("N0") + want([(0, [(0, 100)])]) + msg(ITEM, b"\xee" * 40)
        self.assertFalse(ocp_rx.split(raw)[2]["ok"])
        self.assertEqual(ocp_rx.auth_cost([self.put("bad.down", raw)])["parse_errors"], 1)

    def test_plain_stream_has_no_auth_cost(self):
        d = os.urandom(1000)
        plain = self.put("a.down", hello("N0", 1, 0) + offer([d]) + item(0, 0, d) + msg(END))
        c = ocp_rx.auth_cost([plain])
        self.assertEqual(c["caller"]["sessions"], 1)
        self.assertEqual(c["caller"]["sessions_03"], 0)
        self.assertEqual(c["caller"]["tag_bytes"], 0)
        self.assertEqual(c["parse_errors"], 0)
        # frames() still drops nothing from a 0.1/0.2 stream
        with open(plain, "rb") as f:
            self.assertEqual([t for t, _ in ocp_rx.frames(f.read())[0]], [HELLO, OFFER, ITEM, END])

    def test_peer_auth_cost_per_side(self):
        d = os.urandom(8192)
        c2r = self.put("N1-c000.down", self.caller_stream(d))
        r2c = self.put("N0-c000.down", self.responder_stream())
        send = self.put("sender-0-0.log", "[ocp-rs send 01:00:00] complete: version Some((0, 3)) custody 1/1 rc=0\n")
        recv = self.put("listener.log", "[ocp-rs listen 01:00:00] listening\n"
                        "[ocp-rs recv 01:00:01] peer Some(\"N0\") (authenticated(lab-0123)) version Some((0, 3)) "
                        "offer=1 want=1\n")
        r = arm_c4.peer_auth_cost("require", [send], [recv], [[r2c], [c2r]])
        caller, resp = r["sides"]["caller"], r["sides"]["responder"]
        self.assertEqual(caller["handshake_bytes_per_session"], 69 + 2)
        self.assertEqual((caller["tags"], caller["tag_bytes"]), (3, 48))
        self.assertEqual(caller["item_frames"], 1)
        self.assertEqual(caller["item_tag_bytes"], 16)
        self.assertAlmostEqual(caller["item_tag_overhead_pct"],
                               round(100.0 * 16 / len(item(0, 0, d)), 3))
        self.assertEqual(caller["auth_bytes"], 71 + 48)
        self.assertEqual(caller["link_bytes"], os.path.getsize(c2r))
        self.assertEqual((resp["tags"], resp["tag_bytes"], resp["auth_bytes"]), (2, 32, 71 + 32))
        self.assertEqual(r["sessions"]["caller"]["versions"], {"0.3": 1})
        self.assertEqual(r["sessions"]["responder"], {"versions": {"0.3": 1}, "authenticated": 1,
                                                      "unauthenticated": 0})
        self.assertEqual(r["adr026_estimate"], {"handshake_bytes_per_side": 50, "tag_bytes_per_message": 16})
        self.assertEqual(r["parse_errors"], 0)

    def test_session_versions_off(self):
        recv = self.put("listener.log", "[ocp-rs recv 01:00:01] peer Some(\"N0\") (unauthenticated) "
                        "version Some((0, 2)) offer=1\n[ocp-rs recv 01:00:09] peer None (unauthenticated) "
                        "version None offer=0\n")
        v = arm_c4.session_versions([recv, os.path.join(self.tmp, "missing.log")])
        self.assertEqual(v["responder"], {"versions": {"0.2": 1, "none": 1}, "authenticated": 0,
                                          "unauthenticated": 2})
        self.assertEqual(v["caller"]["versions"], {})


if __name__ == "__main__":
    unittest.main()
