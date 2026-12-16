# Runbook: two-Station OCP lab

Status: laboratory runbook. It brings up two Stations from the boat Debian
packages and has them exchange mail over OCP through a shared lab modem
(two pinned Mercury peers on a PulseAudio loop). No radio, no RF. What it
proves is INTEGRATION evidence, not on-air or product evidence.

Every command below is the one the CI two-Station test runs
([`packaging/ci-packaged-mail-e2e.sh`](../packaging/ci-packaged-mail-e2e.sh),
job `packaged-mail` in `station-debs.yml`), or the packaged file it relies
on. Citations are `file:line` at `main` `d7b6754`. If a command here and the
cited file disagree, the cited file wins; fix this runbook.

Throughout, Station A is `testa` (mail domain `stationa.test`, user `alice`)
and Station B is `testb` (`stationb.test`, `bob`), as in the CI test
(`packaging/ci-packaged-mail-e2e.sh:165-166`). Pick your own names; Grid names
are `[a-z0-9-]`, stored lowercase (`packaging/debian/mail/oceanmail-station-setup:13-17`).

## 1. What you need

- A Docker host (amd64 or arm64) for the lab modem and, if you use
  containers, the two Stations. Each Station is a Debian 13 system running
  systemd as PID 1; the CI uses privileged containers for this
  (`packaging/ci-packaged-mail-e2e.sh:92-121`). Two Debian 13 VMs or machines
  also work if they can reach the modem host's ports 8300 and 8400.
- The Station packages for the Stations' architecture:
  `oceanmail-station`, `oceanmail-station-mail`, `oceanmail-station-radio`
  and `mercury`.
  - Download the CI artifact `station-debs-ARCH-RUNID` from a green
    Station packages run (`.github/workflows/station-debs.yml:126-134`;
    the `.deb` files are under `out/`), or
  - build them yourself in Debian 13 with Rust 1.98.1, exactly as CI does
    (`.github/workflows/station-debs.yml:84-99`):
    `BUILD_MERCURY=1 bash packaging/build-debs.sh OUT_DIR`
    (`packaging/build-debs.sh:16`).
- The lab modem image, built from this repository's root
  (`.github/workflows/station-debs.yml:152-172`):

  ```sh
  docker build \
      --build-arg MERCURY_TAG=v1.9.27 \
      --build-arg MERCURY_SHA=2433fa0d2141af4671b5b0d0391566667720c1c5 \
      -f lab/phase4i-mercury/Dockerfile \
      -t oceanmail-phase4i-mercury:ci .
  ```

  The image builds Mercury at that exact commit and runs its own tests
  (`lab/phase4i-mercury/Dockerfile`). The packaged `mercury` uses the same pin
  (`packaging/build-debs.sh:26-28`).

## 2. Start the lab modem

```sh
export OCEANMAIL_MERCURY_DOCKER_IMAGE=oceanmail-phase4i-mercury:ci
export OCEANMAIL_MERCURY_TAG=v1.9.27
bash scripts/phase4i-mercury-docker-loop.sh verify-pin   # exact Mercury pin
bash scripts/phase4i-mercury-docker-loop.sh start        # PASS: ... loop is ready
bash scripts/phase4i-mercury-docker-loop.sh status       # exit 0 while both peers run
```

(`scripts/phase4i-mercury-docker-loop.sh:24-98`;
`packaging/ci-packaged-mail-e2e.sh:109-111`.)

`start` runs one container with host networking that holds two Mercury
peers wired to each other through two PulseAudio null sinks
(`scripts/phase4i-mercury-container-entrypoint.sh:44-54`):

| Lab modem | TNC control port | Used by |
| --- | --- | --- |
| Mercury A | 8300 (data on the next port) | Station A |
| Mercury B | 8400 (data on the next port) | Station B |

Mercury serves one TNC client, so each Station gets its own peer. Mercury
logs go to `/tmp/mA.log` and `/tmp/mB.log` on the Docker host
(`scripts/phase4i-mercury-container-entrypoint.sh:47-54`). Stop the modem
with `bash scripts/phase4i-mercury-docker-loop.sh stop`.

Stations in containers on the default bridge reach the modem at the bridge
gateway address
(`packaging/ci-packaged-mail-e2e.sh:105-107`):

```sh
GATEWAY="$(docker network inspect bridge -f '{{(index .IPAM.Config 0).Gateway}}')"
```

## 3. Install each Station from the .deb files

On each Station, as root, with the `.deb` files in `/debs`
(`packaging/ci-packaged-mail-e2e.sh:124-138`):

```sh
export DEBIAN_FRONTEND=noninteractive
echo "postfix postfix/main_mailer_type select Local only" | debconf-set-selections
echo "postfix postfix/mailname string localhost" | debconf-set-selections
apt-get update
apt-get install -y --no-install-recommends /debs/*.deb
systemctl is-enabled oceanmail-station.service oceanmail-ocp.service   # both: enabled
```

The packages enable both units on install. `oceanmail-ocp.service` does
nothing until `/etc/oceanmail/station.conf` and
`/etc/oceanmail/radio.configured` both exist
(`packaging/debian/units/oceanmail-ocp.service:6-7`).

The offline installer (`oceanmail-station-installer-VERSION-ARCH.run`) is the
boat route and also works here; see [`packaging/README.md`](../packaging/README.md).
The CI two-Station test uses apt, so that is the route this runbook checks.

## 4. Set up each Station

Run these on each Station, with that Station's values
(`packaging/ci-packaged-mail-e2e.sh:140-166`). Station A:

```sh
oceanmail-station-setup --grid-name testa --mail-domain stationa.test
oceanmail-peer add testb --mail-domain stationb.test
oceanmail-peer list                                   # testb<TAB>stationb.test
```

Station B is the mirror image: `--grid-name testb --mail-domain stationb.test`,
then `oceanmail-peer add testa --mail-domain stationa.test`.

What they do:

- `oceanmail-station-setup` writes `/etc/oceanmail/station.conf` (Grid name
  and mail domain), makes Postfix deliver the Station's own domain locally,
  listen on 127.0.0.1 only and route other domains through
  `/etc/postfix/oceanmail-transport`, and adds the `ocp` pipe transport to
  `master.cf` (`packaging/debian/mail/oceanmail-station-setup:23-28`,
  `:137-149`). The Grid name is fixed after setup; a second run with another
  name is refused without `--force` (`:120`). `--show` prints what is set.
- `oceanmail-peer add` creates the peer's queue
  `/var/spool/oceanmail/ocp/out/PEER` and the transport line
  `DOMAIN ocp:PEER` (`packaging/debian/mail/oceanmail-peer:82-86`). Only
  peers with a queue directory may call this Station. `--default-route`
  makes the peer the next hop for all other non-local mail (a gateway).

Then point the OCP link at this Station's lab modem, mark the radio as
configured (the lab modem replaces it), mask the radio units, which
would otherwise try to drive real hardware, and make the Station's queue
observer poll Postfix every second instead of every 5 s
(`packaging/ci-packaged-mail-e2e.sh:141-163`,
`packaging/debian/etc/oceanmail-station.default:8`). On Station A (use `8400` on
Station B):

```sh
systemctl mask oceanmail-mercury.service oceanmail-rigctld.service
cat >>/etc/default/oceanmail-ocp <<EOF
OCP_TNC_PORT=8300
OCEANMAIL_TNC_HOST=$GATEWAY
OCP_OPTS="--poll-s 5 --pull-s 0"
EOF
echo 'OCEANMAIL_QUEUE_POLL_SECONDS=1' >>/etc/default/oceanmail-station
echo 'OCEANMAIL_LAB_MODE=1' >>/etc/default/oceanmail-station
echo 'OCEANMAIL_LAB_AUTH_FILE=/etc/oceanmail/lab-auth.json' >>/etc/default/oceanmail-station
touch /etc/oceanmail/radio.configured
useradd --create-home --shell /usr/sbin/nologin alice    # bob on Station B
systemctl restart oceanmail-station.service oceanmail-ocp.service
```

Before that restart, create the lab credential the Station API needs
(section 8). Every API route except `/api/v1/health` refuses requests
without it. The CI test installs one owner-only credential file per Station
(`packaging/ci-packaged-mail-e2e.sh:141-163`; file format from
`scripts/lab-auth.sh:20-37`). Run this as root on each Station before the
restart above:

```sh
(
umask 077
TOKEN="$(od -An -tx1 -N32 /dev/urandom | tr -d ' \n')"
cat >/etc/oceanmail/lab-auth.json <<EOF
{"laboratory_only": true, "credentials": [{"token": "$TOKEN",
  "user_id": "lab-status", "role": "operator",
  "permissions": ["station_status_read", "outbound_evidence_read"],
  "device_id": "lab-script", "device_trusted": true, "account_grants": [],
  "expires_at_unix": $(( $(date +%s) + 6 * 3600 ))}]}
EOF
chown oceanmail:oceanmail /etc/oceanmail/lab-auth.json
printf 'Authorization: Bearer %s\n' "$TOKEN" >/root/oceanmail-lab-auth.header
)
```

This makes a random 64-hex-character token that expires after six hours.
The CI credential grants only `station_status_read`. This one also grants
`outbound_evidence_read` for the evidence lookup in section 9. The token
lives only in the Station's credential file and in
`/root/oceanmail-lab-auth.header`, which `curl -H @FILE` reads. That keeps
it off command lines. After it expires, make a new one and restart
`oceanmail-station.service`. The Station reads the file only at startup.

`$GATEWAY` is the modem host address from section 2, written into the file
as a literal address. `OCEANMAIL_TNC_HOST` is for the lab only; unset, the
link uses loopback (`ocp/src/tnc.rs:57-66`,
`packaging/debian/etc/oceanmail-ocp.default:4-5`).

### OCP link settings

`/etc/default/oceanmail-ocp` is read after the unit's defaults
(`packaging/debian/units/oceanmail-ocp.service:17-21`):

| Setting | Default | Meaning |
| --- | --- | --- |
| `OCP_TNC_PORT` | 8300 | Mercury TNC control port; data is the next port. |
| `OCEANMAIL_TNC_HOST` | loopback | Lab only: a shared lab modem on another host. |
| `--poll-s` | 30 | How often the link checks the outbound queues and calls a peer that has mail. |
| `--pull-s` | 3600 | Call each peer at least this often to pull its mail even with nothing to send; 0 = only when there is mail to send. |
| `--connect-attempts` | 3 | Dial attempts per call. |
| `--progress-s` | 300 | OCP 0.2 PROGRESS interval while receiving. |

(`packaging/debian/etc/oceanmail-ocp.default:1-12`;
`src/bin/oceanmail-ocp.rs:48-59`.) Every call is an OCP 0.2 two-way session:
the caller's queued mail goes out and everything the peer has queued for the
caller is pulled in the same call. The lab values `--poll-s 5 --pull-s 0`
make Stations call quickly and only when they have mail.

## 5. Start, stop and check

| Action | Command |
| --- | --- |
| Start / stop the OCP link | `systemctl start oceanmail-ocp.service` / `systemctl stop oceanmail-ocp.service` |
| Start / stop the Station service (queue observer, loopback API) | `systemctl start oceanmail-station.service` / `systemctl stop oceanmail-station.service` |
| Turn the link off across reboots and reinstalls | `systemctl disable --now oceanmail-ocp.service` |
| OCP link log | `journalctl -u oceanmail-ocp` |
| Station service log | `journalctl -u oceanmail-station` |
| Whole mail path, one screen | `oceanmail-station-doctor` (root; read-only) |

Both units restart on failure after 5 s
(`packaging/debian/units/oceanmail-ocp.service:22-23`,
`packaging/debian/units/oceanmail-station.service:22-23`). Removing a package
keeps its configuration and the administrator's enable/disable choice
(`packaging/ci-packaged-mail-e2e.sh:375-399`).

Check that both Stations are ready
(`packaging/ci-packaged-mail-e2e.sh:176-191`):

```sh
systemctl is-active oceanmail-ocp.service                   # active
curl -fsS http://127.0.0.1:8080/api/v1/health               # Station API up
curl -fsS -H @/root/oceanmail-lab-auth.header \
    http://127.0.0.1:8080/api/v1/station >/dev/null         # lab credential accepted
journalctl -u oceanmail-ocp -o cat | grep ': listening'     # link holds its lab modem
ss -tnp | grep oceanmail-ocp                                # TNC connection open
oceanmail-station-doctor                                    # exit 0, ends "Mail path ready."
```

The listening line reads `[ocp tnc ...] listening on TNC port 8300 as testa`
(`ocp/src/tnc.rs:367`). `oceanmail-station-doctor` prints one `OK`, `WARN` or
`FAIL` line per check and exits 1 on any `FAIL`
(`packaging/debian/mail/oceanmail-station-doctor:2-12`). In the lab it reports
the masked radio units as `masked (provided outside this package)`
(`:118-123`).

## 6. Send mail and follow it

First hold the `ocp` transport in Postfix on Station A, so the Station's
queue observer sees the message before Postfix hands it to the OCP pipe.
Without the hold, Postfix can hand a small message on between two observer
polls, and the history check in section 8 then shows no entry even though
the exchange worked (`packaging/ci-packaged-mail-e2e.sh:245-253`):

```sh
postconf -e "defer_transports = ocp"; postfix reload
```

Send from Station A (`packaging/ci-packaged-mail-e2e.sh:205-218`):

```sh
/usr/sbin/sendmail -i -f alice@stationa.test bob@stationb.test <<EOF
From: <alice@stationa.test>
To: <bob@stationb.test>
Date: $(date -Ru)
Message-ID: <lab-1@stationa.test>
Subject: two-Station lab

Lab channel only. Not on air.
EOF
```

Wait until the observer has seen it, then release the hold and flush the
queue (`packaging/ci-packaged-mail-e2e.sh:250-253`):

```sh
until curl -fsS -H @/root/oceanmail-lab-auth.header \
        http://127.0.0.1:8080/api/v1/queues/outbound/history \
    | grep -q bob@stationb.test; do sleep 1; done
postconf -e "defer_transports ="; postfix reload; postqueue -f
```

What happens, and where to look:

1. Postfix A routes `stationb.test` to `ocp:testb`; its `ocp` pipe runs
   `oceanmail-ocp enqueue`, which writes one OCP mail item into
   `/var/spool/oceanmail/ocp/out/testb/`
   (`packaging/debian/mail/oceanmail-station-setup:149`,
   `src/bin/oceanmail-ocp.rs:44-46`). Check:
   `ls /var/spool/oceanmail/ocp/out/testb`.
2. Within `--poll-s` the link on A calls `testb`. Its journal shows
   `CONNECTED`, then `call testb: complete version Some(...) custody 1/1 pulled 0`
   and `call testb: rc=0`, then a `teardown:` line
   (`src/bin/oceanmail-ocp.rs:1181`, `:1315-1329`; `ocp/src/session.rs:215-226`; `ocp/src/tnc.rs:159`).
3. B stores the item and gives custody. A appends the custody record to
   `state/custody-received.jsonl` and moves the item from `out/testb/` to
   `sent/testb/` (`src/bin/oceanmail-ocp.rs:1239-1280`).
4. B hands the item to its Postfix with `sendmail`, logs
   `<fingerprint>: handed_to_postfix from ... to ...` and appends a record to
   `state/handed-to-postfix.jsonl` (`src/bin/oceanmail-ocp.rs:1008-1037`).
5. Postfix B delivers to the local mailbox: `grep lab-1 /var/mail/bob`.

### A reply pulled inside A's call

With `--pull-s 0`, A calls only when it has outbound mail, and B calls A
itself when B has mail. So queuing a reply on B alone does not make A pull
it: under the section 4 settings B dials A within `--poll-s`. To see the
reply come back inside one call from A, follow the CI flow
(`packaging/ci-packaged-mail-e2e.sh:266-293`):

1. On B, stop B from calling, so it only answers:
   `sed -i 's/^OCP_OPTS=.*/OCP_OPTS="--poll-s 100000 --pull-s 0"/' /etc/default/oceanmail-ocp`,
   then `systemctl restart oceanmail-ocp.service` and wait for a new
   `: listening` line in its journal.
2. On A, `systemctl stop oceanmail-ocp.service`.
3. On B, send the reply from `bob@stationb.test` to `alice@stationa.test`
   with `sendmail` as above, and check that it waits in
   `/var/spool/oceanmail/ocp/out/testa/`.
4. On A, send a second message to `bob@stationb.test` and check that it
   waits in `/var/spool/oceanmail/ocp/out/testb/`. A only calls when it has
   mail to send.
5. On A, `systemctl start oceanmail-ocp.service`. A's one call delivers the
   second message and pulls the reply: A's journal shows
   `call testb: complete ... custody 1/1 pulled 1`, B's journal shows no
   `call testa: rc=` line, and `grep <reply Message-ID> /var/mail/alice`
   finds the reply.
6. Put B's `OCP_OPTS` back to `"--poll-s 5 --pull-s 0"` and restart its link.

## 7. Where the spool and the evidence live

OCP spool, `/var/spool/oceanmail/ocp/`, owned by `oceanmail`
(`src/bin/oceanmail-ocp.rs:901-927`, `packaging/debian/mail/oceanmail-peer:82`):

| Path | Holds |
| --- | --- |
| `out/PEER/` | Items queued for PEER, waiting for a call. One directory per known peer. |
| `sent/PEER/` | Items PEER gave custody for. |
| `in/` | Items received from peers (the item store). |
| `delivered/FP` | Marker: item FP was handed to Postfix. |
| `delivered/FP.pending` | Hand-off started (synced before `sendmail` runs). If it survives, the item is recorded `handoff_in_doubt` before anything else is done with it, then checked and handed over again (`src/bin/oceanmail-ocp.rs:1730-1759`). |
| `delivered/FP.handed` | Handed to Postfix, `handed_to_postfix` record not written yet; never handed over again. |
| `delivered/FP.rejected` | Item set aside: it failed verification or is not a mail item. |
| `delivered/FP.failed` | The distinct hand-off errors already recorded for FP, one per line, so a Postfix outage adds one record, not one per pass (`src/bin/oceanmail-ocp.rs:1537-1545`). |
| `state/custody-received.jsonl` | Custody the peer gave for items this Station sent (with `message_id` when known). |
| `state/custody-given.jsonl` | Custody this Station gave, for calls it answered and items it pulled. |
| `state/handed-to-postfix.jsonl` | Each received item handed to local Postfix. |
| `state/handoff-exceptions.jsonl` | Each received item not (or maybe not) handed to Postfix, by `evidence`: `set_aside` (with `reason`), `handoff_failed` (Postfix refused; at most 8 distinct errors per item), `handoff_in_doubt` (Postfix may hold it: a surviving `.pending` marker, a timeout, a signal, or exit 0 before reading the whole message; always recorded) (`src/bin/oceanmail-ocp.rs:1420-1423`, `:1537-1545`). |

Station service: SQLite state in `/var/lib/oceanmail-station/station.db`
(`packaging/debian/units/oceanmail-station.service:15-17`). Postfix's own log
is in the journal (`journalctl -u postfix@-`) or `/var/log/mail.log`.

To collect everything for a report, copy what the CI collects
(`packaging/ci-packaged-mail-e2e.sh:46-63`). Never include the lab
credential file (section 8).

## 8. Read the Station status API

The plain API listens on `127.0.0.1:8080` only
(`packaging/debian/units/oceanmail-station.service:15`); query it on the
Station itself.

| Route | Credential | Shows |
| --- | --- | --- |
| `GET /api/v1/health` | none | Service up. Stays public. |
| `GET /api/v1/station`, `/api/v1/queues/outbound`, `/api/v1/queues/outbound/history`, `/api/v1/queues/outbound/observer`, `/api/v1/security/storage` | lab token, `station_status_read` (#116) | Station identity, Postfix queue observations and their `evidence_state`, observer state, storage posture. |
| `GET /api/v1/link`, `/api/v1/link/attempts` | lab token, `station_status_read` | Link and radio summary, plus `ocp_spool`: aggregate custody and hand-off counts read from the OCP spool. There is no OCP session or attempt log, so `link/attempts` stays empty. |
| `GET /api/v1/messages/{observation_id}/evidence`, `/api/v1/messages/evidence?message_id=` | lab token, `outbound_evidence_read` | The evidence trail for one job, with OCP steps filled from the spool (section 9). With `message_id=` and no Postfix observation, the answer comes from the spool alone (`source: "ocp-spool-only"`). |

(`src/lib.rs:385-401`, `src/main.rs:235-237`;
[`STATION_STATUS_API.md`](STATION_STATUS_API.md).)

Example, as the CI checks it (`packaging/ci-packaged-mail-e2e.sh:229-239`):

```sh
curl -fsS -H @/root/oceanmail-lab-auth.header \
    http://127.0.0.1:8080/api/v1/queues/outbound/history
```

The job for `bob@stationb.test` should reach `"evidence_state": "left_postfix_queue"`.

**Lab token.** Every route except `/api/v1/health` needs a credential from
`OCEANMAIL_LAB_AUTH_FILE`, honoured only with `OCEANMAIL_LAB_MODE=1`
(station #188). That is an owner-only (0600) JSON file owned by the
`oceanmail` user, listing synthetic lab credentials with random
64-hex-character tokens (`src/main.rs:79-86`, `:315-343`; format in
[`PHASE4J_AUTH_FOUNDATION.md`](PHASE4J_AUTH_FOUNDATION.md)). Section 4
creates it. Without the file, every protected request gets `401`. Send the
token as `Authorization: Bearer TOKEN`, here from the header file with
`curl -H @/root/oceanmail-lab-auth.header`. Never commit the credential
file or the header file, upload either as evidence, put a token on a
command line, or send it over a shared link.

## 9. Evidence levels: say only what was recorded

Each word below is a different claim. A stronger one is never implied by a
weaker one.

| Level | Recorded by | Where | It means | It does not mean |
| --- | --- | --- | --- | --- |
| `accepted_into_station_postfix` | Station queue observer | status API | The job was seen in the sender's Postfix. | Any transfer. |
| `left_postfix_queue` | Station queue observer | status API | The job left the sender's Postfix queue (here: into the OCP queue). | Sent, handed off or delivered. `oceanmail-station-doctor` calls this "queued for OCP". |
| queued for OCP | `oceanmail-ocp enqueue` | `out/PEER/` | The item waits for a call. | Sent. |
| custody (the peer stored it), API step `ocp_custody_received_by_next_hop` | OCP link, caller | `custody-received.jsonl`, `sent/PEER/` | The peer Station acknowledged it stored the whole item. This is what "sent" means for OCP. | Delivered. |
| `handed_to_postfix` (receiver; API step of the same name, after `ocp_custody_given`) | OCP link, receiver | `handed-to-postfix.jsonl`, `custody-given.jsonl` | The receiving Station gave the message to its own Postfix. | Delivered to a mailbox. |
| delivered | none on the Station | the recipient's mailbox, checked by hand | The message is in the far mailbox (`/var/mail/bob`). | Read. |
| read (`read_by_recipient`) | none | — | Nothing is recorded. | — |

(`docs/STATION_STATUS_API.md`, evidence trail rules;
`src/bin/oceanmail-ocp.rs:60-63`, `:1008-1037`, `:1239-1280`;
`packaging/debian/mail/oceanmail-station-doctor:11-12`.)

The status API trail's `sent_over_link`, `remote_mailbox_receipt_observed`,
`returned_remote_receipt_observed` and `read_by_recipient` steps have no
recorder today and are always empty.

The evidence API reads the OCP spool records read-only on each request
(`OCEANMAIL_OCP_STATE_DIR`, default `/var/spool/oceanmail/ocp/state`) and
fills three OCP steps: `ocp_custody_given` and `handed_to_postfix` on the
receiving Station, `ocp_custody_received_by_next_hop` on the sender
(`src/status_api.rs:466-602`; rules in
[`STATION_STATUS_API.md`](STATION_STATUS_API.md), "OCP steps"). A custody
step counts only with a stored record. Records join a message by its
Message-ID, or by fingerprint through a record that carries it.

In this lab, a Postfix observation has no recorded Message-ID (that index
has no recorder), so the trail at `/api/v1/messages/{observation_id}/evidence`
shows no OCP steps and stops at `left_postfix_queue`. To see custody and
hand-off through the API, look the message up by Message-ID with a token that
has `outbound_evidence_read`:

```sh
curl -fsS -G -H @/root/oceanmail-lab-auth.header \
    --data-urlencode 'message_id=<lab-1@stationa.test>' \
    http://127.0.0.1:8080/api/v1/messages/evidence
```

On Station A, expect `source: "ocp-spool-only"` with
`strongest_recorded_step: "ocp_custody_received_by_next_hop"`. On Station B,
expect `ocp_custody_given` and `handed_to_postfix`. Neither is delivery: check
the mailbox for that. Message-ID is a correlation key, not proof of identity.

## 10. Common failures

| What you see | What it means | What to do |
| --- | --- | --- |
| `oceanmail-ocp.service` inactive, no log lines | The unit's conditions are not met: `/etc/oceanmail/station.conf` or `/etc/oceanmail/radio.configured` is missing (`oceanmail-ocp.service:6-7`). | Run `oceanmail-station-setup`; `touch /etc/oceanmail/radio.configured`; start the unit. |
| `station: TNC: ...; retry in Ns` in the OCP journal | The link cannot reach its Mercury TNC (`src/bin/oceanmail-ocp.rs:1126-1135`). It retries with backoff up to 60 s. | `phase4i-mercury-docker-loop.sh status`; check `OCP_TNC_PORT` and `OCEANMAIL_TNC_HOST`; the host firewall. |
| Doctor: `FAIL OCP link is not connected to the Mercury TNC on port N` | Same as above, seen from the doctor. Note the doctor checks the port only, not the lab host. | As above. |
| `call PEER: no session` | The dial got no link: the peer's modem or link is down, or the peer's Grid name is wrong. | Check the peer's `oceanmail-ocp` and modem; compare `oceanmail-peer list` with the peer's `oceanmail-station-setup --show`. |
| `call PEER: rc=N` with N not 0 | `1` some items got no custody; `2` the link broke, the guard timed out or a protocol error; `3` no session; `5` the peer answered with an ERROR (version, sealing, band) (`src/bin/oceanmail-ocp.rs:289-303`, `:8-15`). Items without custody stay in `out/PEER/` and go again on the next call. | Read the lines before it in the OCP journal of both Stations; Mercury logs in `/tmp/mA.log`, `/tmp/mB.log`. |
| On the answering Station: `refusing call from unknown peer "NAME"` | The caller is not a known peer here (no `out/NAME/` directory) (`src/bin/oceanmail-ocp.rs:1215`). | `oceanmail-peer add NAME --mail-domain DOMAIN` on the answering Station. |
| Mail stays in `out/PEER/`, no call in the journal | The link is stopped, or Mercury is still tearing down the last link (about 10 s in the lab) (`packaging/ci-packaged-mail-e2e.sh:196-203`). | `systemctl start oceanmail-ocp.service`; wait for the poll. |
| Mail stays in Postfix (`postqueue -p`) | The domain has no `ocp:` transport, or `oceanmail-ocp enqueue` failed. `enqueue` exits 75 (temporary failure) on I/O errors and when the peer has no `out/PEER/` directory, so the mail waits in Postfix and is retried (`src/bin/oceanmail-ocp.rs:44-46`, `:858-866`). | `oceanmail-peer list`; `postconf -M ocp/unix`; the Postfix log. |
| Doctor: `WARN N received item(s) were not mail and were set aside` | A received item failed verification or is not a mail item; it is kept as `delivered/FP.rejected` and not handed to Postfix (`src/bin/oceanmail-ocp.rs:970-996`). | `ls /var/spool/oceanmail/ocp/delivered/*.rejected`; `journalctl -u oceanmail-ocp`. |
| `FP: sendmail: exit ...; will retry` | The receiving Station's Postfix refused the hand-off: `sendmail` exited non-zero, also when it closed stdin without reading the message. Postfix did not take it; recorded `handoff_failed`. The item stays in the store and is retried when the link is idle (`src/bin/oceanmail-ocp.rs:1855-1866`, `:1933-1935`). | Fix Postfix (`systemctl status postfix`); no resend from the peer is needed. |
| `FP: sendmail: ...; outcome unknown; will retry` | The hand-off timed out, `sendmail` was killed by a signal, or it exited 0 without reading the whole message. Postfix may hold the message; recorded `handoff_in_doubt`. The item is handed over again, so the recipient may get it twice (`src/bin/oceanmail-ocp.rs:1868-1883`, `:1922-1931`). | Check `postqueue -p` and the Postfix log for the Message-ID before reporting a loss; fix what slowed or killed `sendmail`. |
| `hand-offs paused` | The link could not record hand-off progress (disk full or permissions), so it hands nothing to Postfix rather than risk duplicates (`src/bin/oceanmail-ocp.rs:998-1019`). | Free space or fix ownership of the spool, then restart the link. |
| Doctor: `FAIL Station API does not answer on 127.0.0.1:8080` | `oceanmail-station.service` is down. | `journalctl -u oceanmail-station -n 50`. |
| Station service fails to start after setting `OCEANMAIL_LAB_AUTH_FILE` | The credential file is unreadable, too open, owned by another user, or invalid; the error is redacted. | Owner `oceanmail`, mode 0600; check the fields against `PHASE4J_AUTH_FOUNDATION.md`. |
| `401` with the lab token, and the journal shows `OCEANMAIL_LAB_AUTH_FILE is set but OCEANMAIL_LAB_MODE is not 1; ignoring it` | Lab mode is off, so the Station ignores the lab credential file (station #188). | Add `OCEANMAIL_LAB_MODE=1` to `/etc/default/oceanmail-station` and restart the service. |
| `401` or `403` from the API | No or wrong token (`401`), or the token lacks the route's permission (`403`). | Use a token with the permission in the table in section 8. |

## 11. Tear down

On each Station: `systemctl stop oceanmail-ocp.service oceanmail-station.service`,
or remove the containers. Then
`bash scripts/phase4i-mercury-docker-loop.sh stop` on the modem host.
