# Station link/radio status and evidence-trail API (read side)

Status: laboratory read API, loopback only. Adds the read endpoints that the
2026-12 Station UI mockups showed as missing (oceanmail-desktop
`docs/design/mockups/2026-12-station-ui/`). Queue cancel/retry, gateway/relay
settings and any write path are **not** included.

The plain HTTP listener stays loopback only (`parse_loopback_bind`). Crew
devices on the vessel network reach the same routes through the ADR-013 TLS
listener with paired-device tokens ([DEVICE_PAIRING.md](DEVICE_PAIRING.md));
ADR-013 is accepted in `OceanMail/oceanmail-project`.

## Authentication and permissions

All routes below use the Phase 4J laboratory bearer credential
([PHASE4J_AUTH_FOUNDATION.md](PHASE4J_AUTH_FOUNDATION.md)). The handler
authenticates and checks one explicit Station permission **before** any
database lookup. Role (`owner_captain`, `admin`, ...) and device trust never
imply a permission. Responses carry `Cache-Control: no-store` and
`Vary: Authorization`; errors are generic (`401`, `403`, `404`, `400`, `503`
with no SQLite or path detail).

| Route | Permission | Scope |
| --- | --- | --- |
| `GET /api/v1/link` | `station_status_read` | Vessel-wide link and radio summary. No message content or addresses. |
| `GET /api/v1/link/airtime?days=` | `station_status_read` | Metered OCP airtime for each of the last `days` UTC days, today first. `days` 1..=400, default 7. See [Link and radio](#link-and-radio). |
| `GET /api/v1/link/attempts?remote_system=&limit=` | `station_status_read` | Transport attempt records; empty, because the OCP link records no sessions or attempts. `limit` 1..=500, default 50. |
| `GET /api/v1/link/outbound-queue` | `station_status_read` | OCP outbound queue per peer: item count, bytes, oldest item. Evidence level **queued, not sent**. See [OCP outbound queue](#ocp-outbound-queue). |
| `GET /api/v1/link/outbound-queue/summary` | `station_status_read` | The same queue as one total for Desktop: item count, bytes, age of the oldest item. No peer names. Evidence level **queued, not sent**. |
| `GET /api/v1/messages/{observation_id}/evidence` | `outbound_evidence_read` | Evidence trail for one observed outbound job. |
| `GET /api/v1/messages/evidence?message_id=` | `outbound_evidence_read` | Same trail, looked up through the recorded Message-ID map. With no observation recorded for the Message-ID, an OCP-spool-only trail (see below). |

`outbound_evidence_read` is a new, **vessel-wide** permission: the trail
contains sender and recipient addresses of any observed job. It is an
operator/diagnostic grant, not an account-scoped one. Desktop must not show
this vessel-wide data inside one user's Sent view; it uses the per-account
routes below instead.

The pre-existing loopback diagnostic routes (`/api/v1/station`,
`/api/v1/queues/outbound`, `/api/v1/queues/outbound/history`,
`/api/v1/queues/outbound/observer`, `/api/v1/security/storage`, and the
status-bar summary `/api/v1/status/summary` added in station #322; see
[STATION_WEB_UI.md](STATION_WEB_UI.md)) also require
`station_status_read` (station #116): 401 without a valid credential, 403
without the permission. With no credential configured they answer 401. They
are still loopback only and never mounted on the TLS listener.
`/api/v1/health` is the only public route. Lab and CI scripts get a per-run
laboratory token from `scripts/lab-auth.sh`.

## Per-account Sent evidence (ADR-013 §5)

| Route | Permission | Scope |
| --- | --- | --- |
| `GET /api/v1/accounts/{account_id}/sent?limit=` | account grant `sent_evidence_read` | This account's submitted messages, newest first, with `strongest_recorded_step`. `limit` 1..=500, default 50. |
| `GET /api/v1/accounts/{account_id}/messages/{observation_id}/evidence` | account grant `sent_evidence_read` | The trail above plus `submission_account`. |
| `GET /api/v1/accounts/{account_id}/messages/evidence?message_id=` | account grant `sent_evidence_read` | Same, through the Message-ID map. |
| `GET /api/v1/accounts/{account_id}/dashboard` | account grant `sent_evidence_read` | This account's dashboard (station #770): `queue` (`state: "known"` with `messages_in_postfix` and `observed_at_unix`, the queue observer's last successful poll; or `state: "unknown"` with `messages_in_postfix: null`, `observer` (`no_record`, `failing` or `stale`, as in the status summary) and a `reason`: the count is never given from an old reading), `sent.messages` (with `limit` 500 and the `list` route) and `budget` (`state: "unknown"`: no budget per account yet). Counts cover the newest 500 messages bound to the account. Nothing about any other account. |

Each row of `messages` in `/sent` has `observation_id`, `message_id`,
`submitted_at_unix` (when Postfix took the message),
`currently_present_in_postfix`, `strongest_recorded_step`, and:

- `message_id`: the recorded Message-ID, else the one that this message's own
  OCP copies carry: the custody records and the waiting items that name its
  Postfix queue id inside its arrival window. `null` while there is no such
  copy (the message is still in Postfix, or never went to the `ocp`
  transport), and when the copies disagree.
- `waiting_for_link`: `true` while a copy waits in `SPOOL/out/PEER` for the
  next hop, `false` when none does, `null` when the queue could not be read.
  `true` can stand beside a stored custody: the message has several copies, or
  the move out of the queue has not happened yet. Show it as waiting.
- `next_hop_answer`: `null` until a next hop answered, else
  `{observed_at_unix, status, peer, peer_authenticated, text}` from the newest
  stored custody (`status` 0), or without one the newest mismatch (1) or
  refusal (2). It says what the **next hop** holds, never that the recipient's
  Station, server or mailbox has the message.

`waiting_for_link: false` with no answer means only that the Station has no
further record.

On a paired device each of these also needs the pairing's `own_dashboard`
([DEVICE_PAIRING.md](DEVICE_PAIRING.md), what an approved pairing gets).

The account grant comes only from the account holder's own mail credential
([DEVICE_PAIRING.md](DEVICE_PAIRING.md), account grants). It is checked before
any lookup. No Station permission, role or device trust substitutes for it.

**Binding.** A message belongs to an account only when Postfix reported, at end
of data, that the SMTP client authenticated (SMTP AUTH) as that account. The
Station runs a Postfix policy service for this on a Unix socket
(`OCEANMAIL_SUBMISSION_POLICY_SOCKET`). It accepts a connection only when the
kernel-reported peer uid is the Postfix user (`postfix`, or
`OCEANMAIL_POSTFIX_UID`); anything else is closed unanswered, so no other
local process can forge a binding. It records
`(queue_id, sasl_username, sasl_method, time)` and answers
`action=DUNNO`: it never accepts or delays mail.

**Departed accounts (ADR-015 §5).** Once an account's departure time has
passed, a request authenticated as that account is answered
`action=554 5.7.1 This account has left this Station and can no longer send mail from it`
and nothing is recorded. This holds through grace and after it. Mail queued before
the departure is not touched and keeps draining. If the departure can't be
read, the answer is `DUNNO`, as when the Station is down. The account is matched as
`sasl_username` gives it, exactly as the binding is, so the SASL backend must
hand the login over in the same form the departure was set for (for example,
all lowercase).

**Recipients who have left (owner ruling Q75, station #725).** At `RCPT`, a
recipient that names an account on this Station whose departure time has
passed is refused, until a restore removes the departure:
`action=550 5.2.1 This person has left this Station and no longer gets mail here`.
The other recipients of the same message are not affected. A recipient names
an account here when its domain is the Station's mail domain (`mail_domain=`
in `station.conf`, read once at start from `OCEANMAIL_STATION_CONF`, default
`/etc/oceanmail/station.conf`) or `localhost`, which are Postfix's
`mydestination` as `oceanmail-station-setup` sets it; the account is the local part up to the first
`+`, lowercased, compared without case. Recipients in other domains are relay
traffic and are not checked. Without a mail domain in `station.conf` the
recipient check is off, and the start-up log says so. If the departures can't
be read, a recipient here is deferred
(`action=451 4.3.0 Cannot check this recipient on this Station now; try again later`):
the client tries again, and the mail is neither delivered nor lost. When the
Station is down, Postfix's `default_action=DUNNO` applies, as for the rest of
the policy service.

This refusal is a stopgap. The ruling is that mail for a person who has left
goes to their Server mailbox by way of the Wharf copy, which this Station can't
send yet. The work that adds the Wharf copy must remove this refusal. Mail
injected locally with `sendmail` does not pass `smtpd` and is not checked.

Socket directory (the Debian package creates it when Postfix is installed):
`install -d -o oceanmail -g postfix -m 2750 /var/spool/postfix/oceanmail`.
The setgid bit gives the socket group `postfix`; the Station sets mode 0660.
The path sits inside the Postfix queue directory so a chrooted `smtpd` reaches
it. Postfix side:

```
smtpd_sasl_auth_enable = yes
smtpd_recipient_restrictions =
    check_policy_service { unix:oceanmail/policy, default_action=DUNNO }
smtpd_end_of_data_restrictions =
    check_policy_service { unix:oceanmail/policy, default_action=DUNNO }
```

`default_action=DUNNO` keeps mail flowing while the Station is down. A record
matches an observed job with the same queue id when it was written between
300 s before and 3600 s after the queue file's arrival time. The job has no
binding if records in that window name more than one account, or if a
record also falls inside the window of another observed job with the same
queue id (queue id reuse).

No binding means the message is in no account view (`404`, the same answer as
for another account's message or an unknown one). That covers mail injected
locally with `sendmail`, unauthenticated SMTP, and mail accepted while the
policy service was not running. The binding says who submitted the message;
it is not evidence of any transfer step.

Verified 2026-12-06 (INTEGRATION, cloud container, not a boat): Postfix 3.8.6
(chrooted `smtpd`) with Dovecot 2.3.21 SASL. An authenticated submission was
bound to `alice` (`sasl_method` PLAIN); a forged request from a root process
on the socket was refused unanswered; local `sendmail` mail and mail accepted while the
Station was stopped were unbound and accepted normally. `alice/sent` listed
only the bound job; `bob/sent` was empty; `bob` got `404` and an ungranted
account `403` for alice's message.

## Evidence trail rules

The trail always lists these steps in this order:

| Step | Recorder | Proves | Does not prove |
| --- | --- | --- | --- |
| `ocp_custody_given` | OCP spool `custody-given.jsonl` | this Station took fingerprint-verified durable custody of the item from a peer (status stored) | delivery, mailbox receipt, reading |
| `handed_to_postfix` | OCP spool `handed-to-postfix.jsonl` | the OCP link handed the received item to the local Postfix | delivery, mailbox receipt, reading: a local hand-off only |
| `accepted_into_station_postfix` | daemon queue observer | job seen in local Postfix | any transfer |
| `left_postfix_queue` | daemon queue observer | job disappeared between two observations | why it left; handoff; transmission |
| `sent_over_link` | **none** | nothing | always empty |
| `ocp_custody_received_by_next_hop` | OCP spool `custody-received.jsonl` | the next hop reported fingerprint-verified durable custody (status stored) | delivery, mailbox receipt, reading; the next hop may not be the destination |
| `remote_mailbox_receipt_observed` | **none** (the UUCP-era lab recorder was removed) | nothing | always empty |
| `returned_remote_receipt_observed` | **none** (the UUCP-era lab recorder was removed) | nothing | always empty |
| `read_by_recipient` | **none** | nothing | always empty |

- A step is `recorded: true` only when its own recorder wrote a row for this
  observation. A later recorded step never fills an earlier empty one. A
  `reappeared` event alone is not a departure.
- `recorder_exists: false` marks steps with no recorder at all.
  `recorder_table_present: false` marks a recorder that has never run on this
  Station (table absent), which is different from "ran, no row".
- `strongest_recorded_step` is the last recorded step in list order. Earlier
  steps may still be empty; they are not implied.
- Rows left in tables of the removed UUCP-era recorders are never read.
- The two inbound OCP steps come first because, for a message that arrived
  over OCP and then passed through this Station's Postfix (relay), they happen
  before Postfix saw it. Order is still presentation only.

### OCP steps

The OCP link (`oceanmail-ocp station`) writes its records as JSON lines in its
spool state directory. The API reads them **read-only** on each request and
never writes to the spool.

- **Directory.** `OCEANMAIL_OCP_STATE_DIR`, default
  `/var/spool/oceanmail/ocp/state`: the state directory of the packaged
  `oceanmail-ocp station --spool /var/spool/oceanmail/ocp` unit. Both services
  run as `oceanmail`, so no packaging change is needed.
- **Bounded.** Per file and request, only the newest 2 MiB and at most the
  newest 20,000 lines are read. A line that is not a well-formed record (bad
  JSON, missing or non-hex `fp`, missing `ts`, non-numeric custody `status`, a
  hand-off line without `evidence: handed_to_postfix`) is skipped and counted
  in `malformed_lines`. A `message_id` that is not a string, empty or over
  998 bytes is ignored and the record joins by fingerprint only.
- **Join.** A record belongs to a message when its `message_id` equals the
  observation's recorded Message-ID; or (station #113) when it is a
  `custody-received.jsonl` record whose `queue_id` equals the observation's
  Postfix queue id and whose `enqueued_at_unix` lies in the observation's
  arrival window (300 s before to 3600 s after `arrival_time_unix`, the window
  submission binding uses, since Postfix reuses queue ids) and in no other
  observed job's window with the same queue id (a record two jobs could own
  joins neither, as in submission binding); or when its
  fingerprint `fp` equals the fingerprint of such a record (so
  `custody-given.jsonl`, which carries no Message-ID, joins through the
  matching `handed-to-postfix.jsonl` record). `joined_by` says which key
  matched that record: `message_id` when the record itself carries the
  Message-ID asked for, `queue_id` when it carries the observation's queue id
  inside the window, otherwise `fingerprint`. A record without `queue_id` or
  without `enqueued_at_unix` never joins by queue id: with neither key, no OCP
  record is joined (no guessing from times alone). `message_id` in spool
  records is optional (station #95 adds it); records without it join only by
  fingerprint or queue id. The spool-only lookup by Message-ID has no
  observation, so it joins on the Message-ID only.
- **Peer authentication (ADR-026 §6, station #277).** Each record in the two
  OCP custody steps carries `peer_auth`: `authenticated` with `peer_key_id`
  (the link key id the session verified), or `unauthenticated`. A record
  written before station #311 has no `peer_auth` field and reads as
  `unauthenticated`, as does one whose field does not parse or whose key id is
  over 256 bytes or holds a control character: the API never claims a check
  the record cannot show. `custody_text` gives the ADR-026 §6 wording by
  direction and status. Only a stored record (status 0) says custody was
  accepted: in `custody-received.jsonl` "custody accepted by WKRP
  (authenticated)" or "custody accepted by a peer claiming WKRP (not
  authenticated)"; in `custody-given.jsonl`, where WKRP sent and this Station
  took the item, "custody accepted from WKRP …". Status 1 says the
  fingerprint did not match and the bytes were discarded, and status 2 says
  who refused custody; neither is worded as accepted. A record without a
  peer name (lab `send`) names none. `handed_to_postfix` records carry
  neither field.
- **Message-ID conflict.** A record joined by fingerprint whose own
  `message_id` is present and differs from the Message-ID asked for names a
  different message. It is still listed, with `message_id_conflict: true`,
  but it never makes its step `recorded` and never sets
  `first_observed_at_unix`; this holds for all three OCP steps. When nothing
  else fills the step, the step stays `recorded: false` and its `records`
  hold only the conflicting records. The flag is absent on every other
  record, and the other Message-ID itself is never returned. A record with no
  `message_id` cannot conflict and keeps the plain fingerprint join.
- **Custody.** A custody step is `recorded` only with a `status: 0` (stored)
  record that has no Message-ID conflict. Mismatch (1) and refused (2)
  records are listed next to such a record but never fill the step on their
  own.
- **Records.** Each step record has `observed_at_unix`, `fp`, `peer`,
  `status` (custody only), `evidence_source` and `joined_by`, plus
  `message_id_conflict: true` on a conflicting record. Sender and
  recipients from the spool are not copied.
- **Access.** OCP steps are part of the trail, so they follow the same
  routes and checks: `outbound_evidence_read` for the vessel-wide routes, and
  for the per-account routes the account grant plus the submission binding.
  The spool is read only after the binding matched. Message-ID is a
  correlation key, never an authorization scope.
- **Spool-only lookup (vessel-wide route only).** When
  `GET /api/v1/messages/evidence?message_id=` finds no observation for the
  Message-ID, it searches the spool records for that Message-ID with the same
  join. If at least one OCP step is recorded (conflicting records alone do
  not count), the answer is `200` with
  `source: "ocp-spool-only"`, `observation_id: null`,
  `postfix_observation_recorded: false`, the `message_id` asked for,
  `strongest_recorded_step`, and only the three OCP steps. It carries no queue
  id, sender or recipients. Otherwise `404`. The per-account
  `/accounts/{account_id}/messages/evidence?message_id=` route has no such
  fallback: a spool record carries no Postfix queue id or account binding, so
  answering on the Message-ID alone would make it an authorization scope.

Limits:

- `observed_message_identities` has no recorder since the UUCP removal, so
  on a current Station an observation has no recorded Message-ID; its OCP
  steps fill through the queue-id join (station #113), on the vessel-wide and
  the per-account routes alike, and a trail takes its Message-ID from the
  copies that join that way. The two Message-ID lookups read only the recorded
  map: the vessel-wide one still answers from the spool alone, and the
  per-account one finds nothing.
- The queue-id join needs the `ocp` transport with `--queue-id ${queue_id}`
  (`oceanmail-station-setup` since #113): items queued before that have no
  queue id and join nothing. Mail that Postfix hands to the `ocp` transport
  more than an hour after its arrival (deferred, for example while the peer
  is unknown) falls outside the window and joins nothing.
- Message-ID is not unique proof of identity. On the vessel-wide routes,
  spool records of a different item that carries the same Message-ID are
  joined too. The per-account routes never join on the Message-ID alone:
  there a spool record is anchored only by the queue-id join (and records
  sharing its fingerprint), so another account's message with the same
  Message-ID shows nothing.
- A fingerprint join is only as good as the record that anchors it. The
  conflict flag catches a joined record that names another Message-ID; a
  joined record without a `message_id` cannot be checked that way.
- Only the spool of `oceanmail-ocp station` mode is read. Custody taken while
  **answering** a peer's call is read like custody taken while calling: since
  station #112, `oceanmail-ocp station` writes both to
  `state/custody-given.jsonl`. A spool written by `oceanmail-ocp station`
  before #112 may still hold answered-call records in
  `<spool>/custody-given.jsonl` at the spool root; those are not read, counted
  or joined, and the link view flags the file (see `warnings` below).

## Link and radio

`/api/v1/link` reports `transport_recorder_present: true` only when the OCP
spool state directory exists and can be listed. That says the recorder's
directory is there, not that any link worked. `ocp_spool` then gives, for each
of `custody_received`, `custody_given` and `handed_to_postfix`:
`file_present`, `records`, `custody_stored` (custody kinds), `malformed_lines`,
`truncated` (a read cap cut older lines) and `latest_record_at_unix`, plus the
read caps. For `handed_to_postfix`, `records` counts distinct items: an item
handed over again after an in-doubt hand-off has two lines but counts once.
The link view has no sender, recipient, Message-ID, fingerprint,
peer or spool path. `remote_systems` stays empty.

`airtime` (station #681) is today's metered OCP airtime, read-only from the
`ocp_airtime` ledger in the Station database (`OCEANMAIL_STATE_DB`). The ledger
is written by `oceanmail-ocp station` when its `--state-db` is that database
(station #643): `{utc_day, placed_s, answered_s}`, where `utc_day` is
`unix / 86400`, and the seconds are whole seconds, rounded down, for calls
this Station placed (dial, session and teardown) and for sessions it answered.
A ledger with no row for today gives zeros. With no `ocp_airtime` table in the
database (the link runs without `--state-db`, or with another database),
`airtime` is `null`: nothing is metered here, which is not zero. When the
ledger can't be read, `airtime` is `null` too, and `airtime_error` gives a
fixed text starting `unknown:` (no path or database detail). The route still
answers. This is local counting only: there are no balances (they stay with
the Server, #202), and no web UI shows it yet.

`/api/v1/link/airtime?days=N` (station #750) gives the same ledger over
several days: `{observed_at_unix, days, airtime}`, where `airtime` has one
`{utc_day, placed_s, answered_s}` entry for each UTC day from today back, `N`
entries in all, newest first. A day with no row gives zeros, but only while
the ledger exists: with no `ocp_airtime` table, `airtime` is `null`, and when
the ledger can't be read it is `null` with `airtime_error`, as above. `N` is
1 to 400 (the ledger keeps 400 days, station #734), default 7. Anything else,
including a sign, a space or a word, is a 400 response with the fixed message
`days must be a whole number 1..=400`. The database is opened read-only.

`session` (station #810) is the OCP session that runs now. The link daemon
writes it to `live-session.json` in the spool's state directory when a session
begins and every 10 seconds while it runs, and removes it at the session's end
and when the daemon starts. It is a display: nothing in it is custody or proof
of delivery, and it names no callsign, address, subject or fingerprint.

| `session` | Meaning |
|---|---|
| `null` | The daemon shows no session. It says nothing about whether the daemon or the radio works. |
| `null` with `session_error` | The file can't be read or is damaged (fixed text, no path): whether a session runs is unknown. |
| `{"state": "stale", "updated_unix"}` | The file is 45 seconds old or more, or that far in the future: the daemon stopped without removing it, or the clock was set. Whether a session runs is unknown, so there are no figures. |
| `{"state": "running", ...}` | The session, with the fields below. |

| Field | Meaning |
|---|---|
| `side` | `placed` (this Station called) or `answered`. |
| `started_unix`, `updated_unix` | When the session began on the connected link, and when these figures were taken. The dial before it is not shown. |
| `phase` | Where the session is: `hello`, `offer`, `want`, `items`, `custody`, `return-items`, `return-custody` or `bye`. New names may come; show an unknown one as "in progress". |
| `receiving` | `null` until this Station asked for items. `items`, `wanted_bytes` (what was still missing of an item continued from an earlier session), `received_bytes`, and `elapsed_s` since it asked. |
| `sending` | `null` until the peer asked for items. `items`, `wanted_bytes`, `elapsed_s`, and the two figures below. |
| `sending.handed_to_modem_bytes` | Bytes the modem took from the daemon. It takes them long before they are on air. **Never show this as sent.** |
| `sending.peer_reported_bytes` | Bytes the peer said it holds, in a PROGRESS or CUSTODY message; `null` until it says so. A receiver reports about every 5 minutes, so this figure moves in steps, and an OCP 0.1 peer reports only at the end. |
| `modem_backlog_bytes` | The modem's own last count of bytes it still holds for the peer, the session's messages included; `null` when it gave none. It can be older than the other figures: do not subtract it from them. |

A client works out the average rate from `received_bytes` or
`peer_reported_bytes` over `elapsed_s`, and the time left from that. All bytes
are item bytes: what crosses the air is more.

`/api/v1/link/attempts` returns an empty `attempts` list: the OCP link records
custody and hand-off, not sessions or attempts. An empty list is not proof that
no call happened. (The UUCP caller-attempt recorder this view used was removed.)

`radio` comes from an optional read-only Hamlib `rigctld` observer
(`src/radio_observer.rs`):

- Off unless `OCEANMAIL_RIGCTLD_ADDR` is set to a loopback `IP:port`; a bad or
  non-loopback value fails startup. Unset reports `observer: not_configured`
  and no state (unknown, not idle).
- `OCEANMAIL_RIGCTLD_POLL_SECONDS` (default 10).
- Sends only `+\get_freq`, `+\get_mode`, `+\get_ptt` (Hamlib extended
  response). Never a `set_*` command; never keys the transmitter. Station is
  a network client; rigctld stays the sole serial owner (ADR-012, proposed).
- A failed command leaves its field `null` and lists the `RPRT` code in
  `command_errors`; a failed `get_ptt` is not "PTT off". A failed poll keeps
  the last snapshot with its own timestamp and reports
  `consecutive_failures`/`last_error`; `last_snapshot_age_seconds` shows age.
- `stale` is true when the observer is configured and more than 3 ×
  `poll_interval_seconds` have passed since the last successful poll, or since
  the Station started if none has succeeded (station #635). It is worked out
  when the route is read, so an observer task that stopped, recording neither
  a success nor a failure, still shows. The status summary's `radio` indicator
  is then `stale`; a recorded failure still gives `failing`.
- Radio state is not message evidence.

`not_available` lists what the link view cannot show today: Mercury modem
state (the OCP link owns Mercury's control port), OCP session records,
per-message RF transmission, and Grid peer state.

`warnings` is a list of fixed texts, empty when there is nothing to flag.
Today it has one possible entry, starting `legacy_answered_call_custody:`. It
appears when a regular file `custody-given.jsonl` exists in the parent of the
state directory (the spool root), where `oceanmail-ocp station` wrote
answered-call custody before station #112. Only the file's presence is
checked: it is never opened, so its records are in no count and fill no
evidence step, and the warning does not say how many there are or whether any
is valid. A lab `recv` or `listen` run whose `--store` directory sits in the
same spool root writes the same path and raises the same warning. The text
carries no path, peer, fingerprint or Message-ID.

## OCP outbound queue

Station #133. Shows how much mail is waiting for each OCP peer, without shell
access. Both routes are read-only, need `station_status_read`, and are mounted
with the other status routes: on the loopback listener (Phase 4J bearer) and
on the ADR-013 TLS listener for paired crew devices (device token).

**Evidence level: queued, not sent.** `oceanmail-ocp enqueue` (the Postfix
`ocp` transport) writes each item into `SPOOL/out/PEER`, and `oceanmail-ocp
station` moves it to `SPOOL/sent/PEER` only after the next hop reports stored
custody. So an item counted here has not crossed the link, and a count that
goes down says only that items left `out/`: use the `custody_received` counts
and the evidence trail for what the next hop holds. If that move to `sent/`
fails after custody, the item stays in `out/` and is still counted (the next
call offers it again). Nothing here is delivery, mailbox receipt or reading.

**What is counted.** The spool root is the parent of the state directory
(`OCEANMAIL_OCP_STATE_DIR`, default `/var/spool/oceanmail/ocp/state`, so
`/var/spool/oceanmail/ocp/out`). The rules match the ones `oceanmail-ocp`
uses to pick peers and items, so the counts are what the link would offer:

- A peer is a directory under `out/` named with lowercase ASCII letters,
  digits and `-`, 1 to 32 characters, not starting with `-`. Other entries
  (bad names, files, symlinks) are skipped. A peer removed with
  `oceanmail-peer remove` is no longer under `out/` and is not listed.
- An item is a regular file in the peer directory whose name does not start
  with `.`. Enqueue's temp files (`.NAME.tmp`, also left behind by a crash),
  other dot files, subdirectories and symlinks are not counted.
- `total_bytes` is the sum of the item files' sizes: the queued OCP item
  bytes (after compression), not the size of the original messages.
- `oldest_item_queued_at_unix` is the earliest modification time of an item
  file, which enqueue sets when it writes the item; a copy or `touch` changes
  it. `oldest_item_age_seconds` is the request time minus that, never below
  0. Both are `null` when the queue is empty.

**Unknown, never zero.** When `out/` cannot be listed (missing, not a
directory, no permission), the answer is still `200` with `state: "unknown"`
and `reason: "spool_out_unreadable"`; the per-peer route has `peers: null`
and the summary has `item_count`, `total_bytes` and both oldest-item fields
`null`. A peer directory that cannot be read is listed with
`state: "unknown"`, `reason: "peer_queue_unreadable"` and null counts, and
then the summary is `unknown` too, because a partial total would read as a
smaller queue. An empty queue is `state: "known"` with `item_count: 0`. The
reasons are fixed texts with no path or OS error.

`GET /api/v1/link/outbound-queue`:

```json
{
  "source": "ocp-spool:out",
  "evidence_level": "queued",
  "state": "known",
  "observed_at_unix": 1765340000,
  "peers": [
    {"peer": "stationb", "state": "known", "item_count": 2, "total_bytes": 1830,
     "oldest_item_queued_at_unix": 1765336400, "oldest_item_age_seconds": 3600}
  ],
  "note": "Evidence level: queued, not sent. ..."
}
```

`GET /api/v1/link/outbound-queue/summary` (for Desktop):

```json
{
  "source": "ocp-spool:out",
  "evidence_level": "queued",
  "state": "known",
  "observed_at_unix": 1765340000,
  "item_count": 2,
  "total_bytes": 1830,
  "oldest_item_queued_at_unix": 1765336400,
  "oldest_item_age_seconds": 3600,
  "note": "Evidence level: queued, not sent. ..."
}
```

Desktop should show the summary as "waiting to go out", not "sent" or
"delivered", and show `state: "unknown"` as unknown rather than as an empty
queue. Neither route has sender, recipient, Message-ID, fingerprint or item
names; the summary has no peer names either. The directory is listed on each
request (no cap: only names and sizes are read, never item contents).

## Queue observer health

`GET /api/v1/queues/outbound/observer` (loopback, `station_status_read`)
reports the background Postfix queue observer, which runs `postqueue -j`
every `OCEANMAIL_QUEUE_POLL_SECONDS` (default 5):

| Field | Meaning |
| --- | --- |
| `mode` | Always `autonomous_postfix_polling`. |
| `poll_interval_seconds` | The poll interval in use. |
| `last_attempt_at_unix` | When the last poll started; null before the first. |
| `last_success_at_unix` | When the last poll succeeded; null before the first. |
| `last_observed_entry_count` | Postfix queue entries at the last successful poll. |
| `consecutive_failures` | Failed polls since the last success. A success resets it to 0. |
| `last_error` | The last failure's message; null after a success. |
| `last_success_age_seconds` | Seconds since the last successful poll; null before the first. |
| `stale` | True when the time since the last successful poll, or since the observer started if none has succeeded, is more than 3 × `poll_interval_seconds` (station #174). |

`last_success_age_seconds` and `stale` are worked out when the route is read,
so a stuck or failing observer still shows as stale. A Station that keeps
failing to read Postfix, or never has, is stale after three intervals, even
though `last_observed_entry_count` still holds the old count. A clock that
went back counts as no time passed. The start time is not in the answer.

The status summary's `queued` indicator uses the same test: an observer that is
stale with no recorded failure gives `state: "stale"`, with its last count and
age, instead of `observed`. A recorded failure still gives `failing`
(station #627).

## Validation

```bash
cargo test --locked
cargo build --locked
python3 scripts/test-status-api.py
```

STATIC / UNIT: trail never infers empty steps from later ones; reappeared is
not departure; rows in removed recorder tables are ignored; steps without a
recorder stay empty; auth before lookup (missing DB still yields 401/403); role does not
grant; OCP spool fixtures (missing directory, empty files, valid records,
malformed lines, records with and without `message_id`, byte and line caps);
custody needs status stored; link view leaks no sender, recipient,
Message-ID, fingerprint or peer; another account and an ungranted principal get
no OCP steps; the vessel-wide Message-ID lookup falls back to the spool and the
per-account one does not; outbound queue counts items and bytes per peer
without temp files, dot files, subdirectories, symlinks or badly named peer
directories, reports a missing `out/` or an unreadable peer as `unknown` with
null counts (and the summary unknown with it), and checks the permission
first; rigctld parser fail-closed cases; only `get_*` commands sent to a fake
rigctld; non-loopback rigctld address rejected; the queue observer is not
stale at start or at exactly 3 intervals, is stale past 3, and a success
clears it.

INTEGRATION: real Station process with fake postqueue and fake rigctld;
daemon-observed Postfix departure; Message-ID lookup from one test-written
identity row; link view reports no recorder without a spool directory, and
spool counts (no message detail) with one; outbound queue counts match items
written by the real `oceanmail-ocp enqueue`, a left-over `.tmp` file is not
counted, and the routes answer `unknown` before `out/` exists; the summary is
served on the TLS listener to a paired device token (`tests/lan_tls.rs`) and
answers 401 without one; observer failure keeps the stale snapshot and
reports the error; a Postfix that always fails makes the observer `stale`
within about 4 s at a 1 s poll; no secret in logs/SQLite. A manual check against Hamlib
4.5.5 `rigctld -m 1` (dummy rig) on 2026-12-05 returned frequency and mode
and `get_ptt: RPRT -11`, which the API reports as `ptt_active: null`.

LIVE / PRODUCT: none. No real radio, modem, Mercury session, Desktop GUI
or LAN service was exercised. The OCP spool reader was tested with fixture
files only, not against a spool written by a live `oceanmail-ocp station`.
The outbound queue was tested against items from the real `enqueue` binary,
not a Postfix-fed or live link spool.
