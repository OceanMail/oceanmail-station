#!/usr/bin/env python3
"""Real-process loopback acceptance for the link/radio status and evidence-trail API.

Synthetic identities, ephemeral secrets, fake postqueue, fake rigctld. Evidence is
written by the real Station recorder binaries, not by this script's SQL.
No radio, modem, HERMES or Mercury is involved; this is INTEGRATION evidence only.
"""

import http.client
import json
import os
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.parse

ROOT = Path(__file__).resolve().parents[1]
TARGET = ROOT / "target/debug"
STATION = TARGET / "oceanmail-station"
UUCP = TARGET / "oceanmail-uucp-evidence"
REMOTE = TARGET / "oceanmail-remote-receipt-evidence"
RETURNED = TARGET / "oceanmail-returned-receipt-evidence"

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
            OCEANMAIL_LAB_AUTH_FILE=str(self.auth_file),
            OCEANMAIL_RIGCTLD_ADDR=f"127.0.0.1:{self.rig.port}",
            OCEANMAIL_RIGCTLD_POLL_SECONDS="1",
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

    def record(self, binary, *args):
        subprocess.run(
            [str(binary), *args, "--state-db", str(self.db)],
            check=True,
            capture_output=True,
        )

    def observation_id(self):
        _, station, _ = self.request("/api/v1/station")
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
        for path in ["/api/v1/link", "/api/v1/link/attempts", f"/api/v1/messages/{oid}/evidence"]:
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

        # Real recorders, in an order that skips Postfix departure: the UUCP job
        # and remote receipt must not make "left_postfix_queue" appear.
        self.record(UUCP, "record", "--postfix-queue-id", "ABC123", "--remote-system", "stationb",
                    "--uucp-job-id", "J0001", "--command", "rmail", "--queued-bytes", "600")
        self.record(RETURNED, "message-record", "--postfix-queue-id", "ABC123", "--message-id", MESSAGE_ID)
        self.record(REMOTE, "record", "--remote-system", "stationb", "--uucp-job-id", "J0001",
                    "--message-id", MESSAGE_ID, "--receipt-kind", "mailbox_message_present",
                    "--source", "lab-far-mailbox")
        trail = self.trail(oid)
        self.assertEqual(
            self.recorded(trail),
            ["accepted_into_station_postfix", "uucp_job_created", "remote_mailbox_receipt_observed"],
        )
        steps = {s["step"]: s for s in trail["steps"]}
        self.assertFalse(steps["left_postfix_queue"]["recorded"])
        self.assertFalse(steps["queued_at_transport_attempt_start"]["recorded"])
        self.assertFalse(steps["sent_over_link"]["recorded"])
        self.assertFalse(steps["sent_over_link"]["recorder_exists"])
        self.assertFalse(steps["read_by_recipient"]["recorded"])
        self.assertEqual(trail["strongest_recorded_step"], "remote_mailbox_receipt_observed")
        self.assertEqual(trail["message_id"], MESSAGE_ID)

        # Lookup by Message-ID reaches the same trail.
        status, by_mid, _ = self.request(
            "/api/v1/messages/evidence?message_id=" + urllib.parse.quote(MESSAGE_ID), "evidence")
        self.assertEqual((status, by_mid["observation_id"]), (200, oid))

        # Postfix departure, observed by the daemon's own poller.
        self.queue_file.write_text("")
        self.wait_for(lambda: steps_recorded(self.trail(oid), "left_postfix_queue"), "departure")
        self.assertFalse(self.trail(oid)["currently_present_in_postfix"])

    def test_link_attempts_report_process_outcomes_without_link_claims(self):
        uustat = self.root / "uustat.txt"
        uustat.write_text("J0001 stationb 12-05 00:00 Executing rmail\n")
        self.wait_for(lambda: self.request("/api/v1/station")[0] == 200, "ready")
        self.wait_for(lambda: self.request("/api/v1/queues/outbound/history")[1]["jobs"], "job seen")
        self.record(UUCP, "record", "--postfix-queue-id", "ABC123", "--remote-system", "stationb",
                    "--uucp-job-id", "J0001", "--command", "rmail", "--queued-bytes", "600")
        self.record(UUCP, "attempt-start", "--attempt-id", "A1", "--remote-system", "stationb",
                    "--adapter", "hermes-mercury")
        self.record(UUCP, "attempt-snapshot", "--attempt-id", "A1", "--remote-system", "stationb",
                    "--uustat-file", str(uustat))
        self.record(UUCP, "attempt-progress", "--attempt-id", "A1", "--source", "mercury-log",
                    "--metric-name", "bytes_transferred", "--metric-value", "300")
        self.record(UUCP, "attempt-start", "--attempt-id", "A2", "--remote-system", "stationb",
                    "--adapter", "hermes-mercury")
        self.record(UUCP, "attempt-finish", "--attempt-id", "A1", "--exit-code", "0")

        status, link, _ = self.request("/api/v1/link", "status")
        self.assertEqual(status, 200)
        (system,) = link["remote_systems"]
        self.assertEqual(system["remote_system"], "stationb")
        self.assertEqual(system["attempts_recorded"], 2)
        self.assertEqual(system["attempts_without_finish"], 1)
        self.assertIsNotNone(system["last_process_success_at_unix"])
        self.assertIsNotNone(system["last_progress_at_unix"])
        self.assertTrue(any("mercury_modem_state" in gap for gap in link["not_available"]))

        status, body, _ = self.request("/api/v1/link/attempts?remote_system=stationb", "status")
        states = {a["attempt_id"]: a["recorded_state"] for a in body["attempts"]}
        self.assertEqual(states, {"A1": "process_exit_success", "A2": "no_finish_recorded"})
        self.assertEqual(self.request("/api/v1/link/attempts?limit=0", "status")[0], 400)

        trail = self.trail(self.observation_id())
        steps = {s["step"]: s for s in trail["steps"]}
        attempt = steps["queued_at_transport_attempt_start"]
        self.assertTrue(attempt["recorded"])
        self.assertEqual(attempt["records"][0]["attempt_process_outcome"], "process_exit_success")
        # Process success with a mapped job is still not "sent" or "delivered".
        self.assertFalse(steps["sent_over_link"]["recorded"])
        self.assertFalse(steps["remote_mailbox_receipt_observed"]["recorded"])


def steps_recorded(trail, name):
    return any(s["step"] == name and s["recorded"] for s in trail["steps"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
