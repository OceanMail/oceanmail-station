#!/usr/bin/env python3
"""Real-process loopback acceptance for the link/radio status and evidence-trail API.

Synthetic identities, ephemeral secrets, fake postqueue, fake rigctld. Postfix
evidence is written by the real Station daemon. The only SQL this script writes
is one Message-ID identity row, because no recorder writes that table now (the
UUCP-era laboratory recorder that did was removed).
No radio, modem or Mercury is involved; this is INTEGRATION evidence only.
"""

import http.client
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.parse

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target/debug"
STATION = TARGET / "oceanmail-station"
OCP = TARGET / "oceanmail-ocp"

QUEUE_LINE = json.dumps(
    {
        "queue_name": "deferred",
        "queue_id": "ABC123",
        "arrival_time": 1700000000,
        "message_size": 600,
        "sender": "alice@stationa.test",
        "recipients": [{"address": "bob@stationb.test"}],
    }
)
MESSAGE_ID = "<status-api-test@stationa.test>"


class FakeRigctld:
    """Answers Hamlib extended get_* commands; records every command received."""

    def __init__(self):
        self.sock = socket.socket()
        self.sock.bind(("127.0.0.1", 0))
        self.sock.listen()
        self.port = self.sock.getsockname()[1]
        self.commands = []
        self.ptt = "0"
        self.running = True
        self.thread = threading.Thread(target=self.serve, daemon=True)
        self.thread.start()

    def serve(self):
        self.sock.settimeout(0.2)
        while self.running:
            try:
                conn, _ = self.sock.accept()
            except (socket.timeout, OSError):
                continue
            with conn:
                conn.settimeout(2)
                data = b""
                try:
                    while data.count(b"\n") < 3:
                        chunk = conn.recv(256)
                        if not chunk:
                            break
                        data += chunk
                except socket.timeout:
                    pass
                answers = []
                for line in data.decode().splitlines():
                    self.commands.append(line)
                    if line == "+\\get_freq":
                        answers.append("get_freq:\nFrequency: 8414500\nRPRT 0\n")
                    elif line == "+\\get_mode":
                        answers.append("get_mode:\nMode: USB\nPassband: 2400\nRPRT 0\n")
                    elif line == "+\\get_ptt":
                        answers.append(f"get_ptt:\nPTT: {self.ptt}\nRPRT 0\n")
                    else:
                        answers.append("RPRT -4\n")
                conn.sendall("".join(answers).encode())

    def close(self):
        self.running = False
        self.sock.close()
        self.thread.join(timeout=2)


class StatusApiAcceptance(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="oceanmail-status-")
        self.root = Path(self.temp.name)
        self.db = self.root / "station.db"
        self.tokens = {n: secrets.token_hex(32) for n in ["status", "evidence", "captain"]}
        perms = {
            "status": ["station_status_read"],
            "evidence": ["outbound_evidence_read"],
            "captain": ["auth_context_read", "station_admin"],
        }
        config = {
            "laboratory_only": True,
            "credentials": [
                {
                    "token": token,
                    "user_id": "user-" + name,
                    "role": "owner_captain" if name == "captain" else "operator",
                    "permissions": perms[name],
                    "device_id": "device-" + name,
                    "device_trusted": True,
                    "account_grants": [],
                    "expires_at_unix": int(time.time()) + 300,
                }
                for name, token in self.tokens.items()
            ],
        }
        self.auth_file = self.root / "auth.json"
        self.auth_file.touch(mode=0o600)
        self.auth_file.write_text(json.dumps(config))
        self.queue_file = self.root / "queue.jsonl"
        self.queue_file.write_text(QUEUE_LINE + "\n")
        self.postqueue = self.root / "postqueue"
        self.postqueue.write_text(f"#!/bin/sh\ncat '{self.queue_file}'\n")
        self.postqueue.chmod(0o700)
        self.rig = FakeRigctld()
        self.log = self.root / "station.log"
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        env = os.environ.copy()
        env.update(
            OCEANMAIL_BIND=f"127.0.0.1:{self.port}",
            OCEANMAIL_STATE_DB=str(self.db),
            OCEANMAIL_POSTQUEUE=str(self.postqueue),
            OCEANMAIL_QUEUE_POLL_SECONDS="1",
            OCEANMAIL_LAB_MODE="1",
            OCEANMAIL_LAB_AUTH_FILE=str(self.auth_file),
            OCEANMAIL_RIGCTLD_ADDR=f"127.0.0.1:{self.rig.port}",
            OCEANMAIL_RIGCTLD_POLL_SECONDS="1",
            # Not created until a test writes spool fixtures.
            OCEANMAIL_OCP_STATE_DIR=str(self.root / "ocp-state"),
        )
        with self.log.open("ab") as output:
            self.process = subprocess.Popen([str(STATION)], env=env, stdout=output, stderr=output)
        self.wait_for(lambda: self.request("/api/v1/health")[0] == 200, "Station ready")

    def tearDown(self):
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGINT)
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.rig.close()
        try:
            for path in self.root.iterdir():
                if path.is_file() and path != self.auth_file:
                    data = path.read_bytes()
                    for token in self.tokens.values():
                        self.assertNotIn(token.encode(), data, "secret leaked")
        finally:
            self.temp.cleanup()

    def wait_for(self, predicate, what, seconds=10):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                self.fail("Station exited: " + self.log.read_text())
            try:
                if predicate():
                    return
            except OSError:
                pass
            time.sleep(0.05)
        self.fail(f"timed out waiting for {what}")

    def request(self, path, name=None):
        headers = {"Authorization": "Bearer " + self.tokens[name]} if name else {}
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=3)
        try:
            conn.request("GET", path, headers=headers)
            response = conn.getresponse()
            raw = response.read()
            return response.status, json.loads(raw), dict(response.getheaders())
        finally:
            conn.close()

    def record_message_identity(self, observation_id):
        with sqlite3.connect(self.db) as db:
            db.execute(
                "CREATE TABLE IF NOT EXISTS observed_message_identities (message_id TEXT PRIMARY KEY,"
                " observation_id TEXT UNIQUE, postfix_queue_id TEXT, observed_at_unix INTEGER)"
            )
            db.execute(
                "INSERT INTO observed_message_identities VALUES (?, ?, 'ABC123', ?)",
                (MESSAGE_ID, observation_id, int(time.time())),
            )

    def observation_id(self):
        _, station, _ = self.request("/api/v1/station", "status")
        return f"{station['station_id']}:postfix:ABC123:1700000000"

    def trail(self, observation_id):
        status, body, headers = self.request(
            "/api/v1/messages/" + urllib.parse.quote(observation_id, safe="") + "/evidence",
            "evidence",
        )
        self.assertEqual(status, 200, body)
        self.assertEqual(headers["cache-control"], "no-store")
        return body

    @staticmethod
    def recorded(trail):
        return [s["step"] for s in trail["steps"] if s["recorded"]]

    def test_permissions_are_explicit_and_checked_first(self):
        oid = urllib.parse.quote(self.observation_id(), safe="")
        for path in ["/api/v1/link", "/api/v1/link/attempts", "/api/v1/link/airtime",
                     f"/api/v1/messages/{oid}/evidence",
                     "/api/v1/link/outbound-queue", "/api/v1/link/outbound-queue/summary"]:
            self.assertEqual(self.request(path)[:2], (401, {"error": "unauthorized"}))
            # owner_captain + station_admin is not an implicit grant.
            self.assertEqual(self.request(path, "captain")[:2], (403, {"error": "forbidden"}))
        self.assertEqual(self.request(f"/api/v1/messages/{oid}/evidence", "status")[0], 403)
        self.assertEqual(self.request("/api/v1/link", "evidence")[0], 403)
        # Authorized but unknown is 404 only after authorization.
        self.assertEqual(self.request("/api/v1/messages/nope/evidence", "evidence")[0], 404)

    def test_radio_observer_reads_fake_rigctld_with_get_commands_only(self):
        def snapshot():
            _, body, _ = self.request("/api/v1/link", "status")
            return body["radio"]["last_snapshot"]

        self.wait_for(lambda: snapshot() is not None, "rig snapshot")
        _, body, _ = self.request("/api/v1/link", "status")
        radio = body["radio"]
        self.assertEqual(radio["observer"], "rigctld_read_only")
        self.assertEqual(radio["last_snapshot"]["frequency_hz"], 8414500)
        self.assertEqual(radio["last_snapshot"]["mode"], "USB")
        self.assertIs(radio["last_snapshot"]["ptt_active"], False)
        self.assertIsInstance(radio["last_snapshot_age_seconds"], int)
        self.assertTrue(self.rig.commands)
        for command in self.rig.commands:
            self.assertTrue(command.startswith("+\\get_"), command)

        # Observer failure keeps the old snapshot and reports the failure.
        self.rig.close()
        self.wait_for(
            lambda: self.request("/api/v1/link", "status")[1]["radio"]["consecutive_failures"] > 0,
            "observer failure",
        )
        _, body, _ = self.request("/api/v1/link", "status")
        self.assertIsNotNone(body["radio"]["last_error"])
        self.assertEqual(body["radio"]["last_snapshot"]["frequency_hz"], 8414500)

    def test_evidence_trail_fills_only_recorded_steps(self):
        oid = self.observation_id()
        self.wait_for(lambda: self.request("/api/v1/messages/" + urllib.parse.quote(oid, safe="") + "/evidence", "evidence")[0] == 200, "observer saw job")
        trail = self.trail(oid)
        self.assertEqual(self.recorded(trail), ["accepted_into_station_postfix"])
        self.assertTrue(trail["currently_present_in_postfix"])

        self.record_message_identity(oid)
        trail = self.trail(oid)
        self.assertEqual(self.recorded(trail), ["accepted_into_station_postfix"])
        steps = {s["step"]: s for s in trail["steps"]}
        self.assertNotIn("uucp_job_created", steps)
        self.assertFalse(steps["left_postfix_queue"]["recorded"])
        for name in ["sent_over_link", "remote_mailbox_receipt_observed",
                     "returned_remote_receipt_observed", "read_by_recipient"]:
            self.assertFalse(steps[name]["recorded"], name)
            self.assertFalse(steps[name]["recorder_exists"], name)
        self.assertEqual(trail["strongest_recorded_step"], "accepted_into_station_postfix")
        self.assertEqual(trail["message_id"], MESSAGE_ID)

        # Lookup by Message-ID reaches the same trail.
        status, by_mid, _ = self.request(
            "/api/v1/messages/evidence?message_id=" + urllib.parse.quote(MESSAGE_ID), "evidence")
        self.assertEqual((status, by_mid["observation_id"]), (200, oid))

        # Postfix departure, observed by the daemon's own poller.
        self.queue_file.write_text("")
        self.wait_for(lambda: steps_recorded(self.trail(oid), "left_postfix_queue"), "departure")
        self.assertFalse(self.trail(oid)["currently_present_in_postfix"])

    def test_link_reports_no_recorder_and_makes_no_link_claims(self):
        status, link, _ = self.request("/api/v1/link", "status")
        self.assertEqual(status, 200)
        self.assertIs(link["transport_recorder_present"], False)
        self.assertEqual(link["remote_systems"], [])
        self.assertTrue(any("ocp_session_records" in gap for gap in link["not_available"]))
        self.assertTrue(any("mercury_modem_state" in gap for gap in link["not_available"]))
        self.assertIn("OCP", link["note"])

        status, body, _ = self.request("/api/v1/link/attempts?remote_system=stationb", "status")
        self.assertEqual((status, body["attempts"]), (200, []))
        self.assertEqual(self.request("/api/v1/link/attempts?limit=0", "status")[0], 400)

        # Station #750: N days of airtime; no ledger in this database is null.
        status, body, _ = self.request("/api/v1/link/airtime", "status")
        self.assertEqual((status, body["days"], body["airtime"]), (200, 7, None))
        for bad in ["0", "401", "seven"]:
            status, body, _ = self.request(f"/api/v1/link/airtime?days={bad}", "status")
            self.assertEqual((status, body["message"]), (400, "days must be a whole number 1..=400"))

    def test_link_reads_ocp_spool_counts_only(self):
        state = self.root / "ocp-state"
        state.mkdir()
        record = {"peer": "stationb", "name": "q1", "fp": "ab12", "status": 0,
                  "message_id": MESSAGE_ID, "ts": 1700000100.5}
        (state / "custody-received.jsonl").write_text(json.dumps(record) + "\nnot json\n")
        status, link, _ = self.request("/api/v1/link", "status")
        self.assertEqual(status, 200)
        self.assertIs(link["transport_recorder_present"], True)
        received = link["ocp_spool"]["custody_received"]
        self.assertEqual((received["records"], received["custody_stored"],
                          received["malformed_lines"]), (1, 1, 1))
        self.assertEqual(received["latest_record_at_unix"], 1700000100)
        self.assertFalse(link["ocp_spool"]["custody_given"]["file_present"])
        self.assertEqual(link["remote_systems"], [])
        self.assertEqual(link["warnings"], [])
        text = json.dumps(link)
        for leak in (MESSAGE_ID, "ab12", "stationb", str(state)):
            self.assertNotIn(leak, text)

        # A pre-#112 answered-call custody file at the spool root (the parent
        # of the state directory) is flagged, not read.
        (self.root / "custody-given.jsonl").write_text(json.dumps(
            {"peer": "stationc", "fp": "ef56", "status": 0, "ts": 1700000050.0}) + "\n")
        link = self.request("/api/v1/link", "status")[1]
        self.assertEqual(len(link["warnings"]), 1)
        self.assertTrue(link["warnings"][0].startswith("legacy_answered_call_custody:"))
        self.assertFalse(link["ocp_spool"]["custody_given"]["file_present"])
        text = json.dumps(link)
        for leak in ("ef56", "stationc", str(self.root)):
            self.assertNotIn(leak, text)

    def test_message_id_lookup_falls_back_to_ocp_spool_vessel_wide_only(self):
        other = "<spool-only@boat.oceanmail.invalid>"
        state = self.root / "ocp-state"
        state.mkdir()
        (state / "handed-to-postfix.jsonl").write_text(json.dumps(
            {"fp": "cd34", "sender": "a@a.invalid", "rcpts": ["b@b.invalid"],
             "evidence": "handed_to_postfix", "message_id": other, "ts": 1700000200.0}) + "\n")
        (state / "custody-given.jsonl").write_text(json.dumps(
            {"peer": "stationc", "fp": "cd34", "status": 0, "ts": 1700000190.0}) + "\n")
        path = "/api/v1/messages/evidence?message_id=" + urllib.parse.quote(other)
        status, trail, _ = self.request(path, "evidence")
        self.assertEqual(status, 200)
        self.assertEqual((trail["source"], trail["observation_id"]), ("ocp-spool-only", None))
        self.assertEqual(trail["strongest_recorded_step"], "handed_to_postfix")
        self.assertTrue(steps_recorded(trail, "ocp_custody_given"))
        self.assertFalse(steps_recorded(trail, "ocp_custody_received_by_next_hop"))
        text = json.dumps(trail)
        for leak in ("a@a.invalid", "b@b.invalid", str(state)):
            self.assertNotIn(leak, text)
        # A record from before station #311 has no peer_auth: unauthenticated.
        given = next(s for s in trail["steps"] if s["step"] == "ocp_custody_given")
        self.assertEqual((given["records"][0]["peer_auth"], given["records"][0]["custody_text"]),
                         ("unauthenticated",
                          "custody accepted from a peer claiming stationc (not authenticated)"))
        # ADR-026 §6 (station #277): an authenticated record names its key id.
        (state / "custody-given.jsonl").write_text(json.dumps(
            {"peer": "stationc", "fp": "cd34", "status": 0, "ts": 1700000190.0,
             "peer_auth": "authenticated(stationc-1)"}) + "\n")
        status, trail, _ = self.request(path, "evidence")
        given = next(s for s in trail["steps"] if s["step"] == "ocp_custody_given")
        rec = given["records"][0]
        self.assertEqual((rec["peer_auth"], rec["peer_key_id"], rec["custody_text"]),
                         ("authenticated", "stationc-1",
                          "custody accepted from stationc (authenticated)"))

        # Same fingerprint, but the custody record names another Message-ID:
        # listed with message_id_conflict, and the step is no longer recorded.
        elsewhere = "<elsewhere@boat.oceanmail.invalid>"
        (state / "custody-given.jsonl").write_text(json.dumps(
            {"peer": "stationc", "fp": "cd34", "status": 0, "message_id": elsewhere,
             "ts": 1700000190.0}) + "\n")
        status, trail, _ = self.request(path, "evidence")
        self.assertEqual((status, trail["strongest_recorded_step"]), (200, "handed_to_postfix"))
        self.assertFalse(steps_recorded(trail, "ocp_custody_given"))
        given = next(s for s in trail["steps"] if s["step"] == "ocp_custody_given")
        self.assertEqual([(r["joined_by"], r.get("message_id_conflict")) for r in given["records"]],
                         [("fingerprint", True)])
        self.assertNotIn(elsewhere, json.dumps(trail))
        # Wrong permission, and a Message-ID in neither the map nor the spool.
        self.assertEqual(self.request(path, "status")[0], 403)
        self.assertEqual(self.request(
            "/api/v1/messages/evidence?message_id=" + urllib.parse.quote("<none@x.invalid>"),
            "evidence")[0], 404)

    def test_outbound_queue_counts_items_written_by_real_enqueue(self):
        # Station #133. The spool root is the parent of OCEANMAIL_OCP_STATE_DIR.
        for path in ("/api/v1/link/outbound-queue", "/api/v1/link/outbound-queue/summary"):
            self.assertEqual(self.request(path, "evidence")[0], 403)

        # No out/ yet: unknown with null counts, never zero.
        status, queue, headers = self.request("/api/v1/link/outbound-queue", "status")
        self.assertEqual((status, queue["state"], queue["peers"]), (200, "unknown", None))
        self.assertEqual(headers["cache-control"], "no-store")
        status, summary, _ = self.request("/api/v1/link/outbound-queue/summary", "status")
        self.assertEqual((status, summary["state"], summary["item_count"]), (200, "unknown", None))
        self.assertIsNone(summary["oldest_item_age_seconds"])

        out = self.root / "out"
        for peer in ("stationb", "stationc"):
            (out / peer).mkdir(parents=True)
        status, summary, _ = self.request("/api/v1/link/outbound-queue/summary", "status")
        self.assertEqual((summary["state"], summary["item_count"], summary["total_bytes"]),
                         ("known", 0, 0))

        sizes = []
        for peer, body in (("stationb", b"x" * 100), ("stationb", b"y" * 300), ("stationc", b"z")):
            message = b"From: alice@stationa.test\r\nSubject: q\r\n\r\n" + body + b"\r\n"
            run = subprocess.run(
                [str(OCP), "enqueue", str(self.root), peer, "alice@stationa.test",
                 "bob@" + peer + ".test"],
                input=message, capture_output=True)
            self.assertEqual(run.returncode, 0, run.stderr)
        for peer in ("stationb", "stationc"):
            items = [p for p in (out / peer).iterdir() if not p.name.startswith(".")]
            sizes.append((peer, len(items), sum(p.stat().st_size for p in items)))
        # A temp file as enqueue writes it (left by a crash) is not counted.
        (out / "stationc" / ".1700000000000-0123456789abcdef.tmp").write_bytes(b"t" * 5000)

        status, queue, _ = self.request("/api/v1/link/outbound-queue", "status")
        self.assertEqual((status, queue["state"], queue["evidence_level"]), (200, "known", "queued"))
        self.assertEqual([(p["peer"], p["item_count"], p["total_bytes"]) for p in queue["peers"]],
                         sizes)
        self.assertEqual(sizes[0][1:2] + sizes[1][1:2], (2, 1))
        status, summary, _ = self.request("/api/v1/link/outbound-queue/summary", "status")
        self.assertEqual((summary["state"], summary["item_count"], summary["total_bytes"]),
                         ("known", 3, sizes[0][2] + sizes[1][2]))
        self.assertLess(summary["oldest_item_age_seconds"], 60)
        text = json.dumps(summary)
        for leak in ("stationb", "stationc", "alice", "bob", str(self.root)):
            self.assertNotIn(leak, text)
        text = json.dumps(queue)
        for leak in ("alice", "bob", str(self.root)):
            self.assertNotIn(leak, text)


def steps_recorded(trail, name):
    return any(s["step"] == name and s["recorded"] for s in trail["steps"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
