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
| `GET /api/v1/link/attempts?remote_system=&limit=` | `station_status_read` | Transport attempt records; empty until an OCP session recorder feeds the Station database. `limit` 1..=500, default 50. |
| `GET /api/v1/messages/{observation_id}/evidence` | `outbound_evidence_read` | Evidence trail for one observed outbound job. |
| `GET /api/v1/messages/evidence?message_id=` | `outbound_evidence_read` | Same trail, looked up through the recorded Message-ID map. |

`outbound_evidence_read` is a new, **vessel-wide** permission: the trail
contains sender and recipient addresses of any observed job. It is an
operator/diagnostic grant, not an account-scoped one. Desktop must not show
this vessel-wide data inside one user's Sent view; it uses the per-account
routes below instead.

The pre-existing loopback diagnostic routes (`/api/v1/station`,
`/api/v1/queues/outbound`, `/api/v1/queues/outbound/history`,
`/api/v1/queues/outbound/observer`, `/api/v1/security/storage`) also require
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
`(queue_id, sasl_username, sasl_method, time)` and always answers
`action=DUNNO`: it never accepts, rejects or delays mail.

Socket directory (the Debian package creates it when Postfix is installed):
`install -d -o oceanmail -g postfix -m 2750 /var/spool/postfix/oceanmail`.
The setgid bit gives the socket group `postfix`; the Station sets mode 0660.
The path sits inside the Postfix queue directory so a chrooted `smtpd` reaches
it. Postfix side:

```
smtpd_sasl_auth_enable = yes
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
| `accepted_into_station_postfix` | daemon queue observer | job seen in local Postfix | any transfer |
| `left_postfix_queue` | daemon queue observer | job disappeared between two observations | why it left; handoff; transmission |
| `sent_over_link` | **none** | nothing | always empty |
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
- The OCP link keeps its custody records in its spool
  (`custody-given.jsonl`, `custody-received.jsonl`, `handed-to-postfix.jsonl`).
  The trail does not read them yet, and the Message-ID index
  (`observed_message_identities`) has no recorder now, so Message-ID lookup
  finds only rows an earlier recorder wrote.

## Link and radio

`/api/v1/link` reports `transport_recorder_present: false` and an empty
`remote_systems` list, and `/api/v1/link/attempts` an empty `attempts` list:
the OCP link records its sessions in its spool, not in the Station database,
and this API does not read them yet. An empty list is not proof that no call
happened. (The UUCP caller-attempt recorder this view used was removed.)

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
- Radio state is not message evidence.

`not_available` lists what the link view cannot show today: Mercury modem
state (the OCP link owns Mercury's control port), OCP session records,
per-message RF transmission, and Grid peer state.

## Validation

```bash
cargo test --locked
cargo build --locked
python3 scripts/test-status-api.py
```

STATIC / UNIT: trail never infers empty steps from later ones; reappeared is
not departure; rows in removed recorder tables are ignored; steps without a
recorder stay empty; auth before lookup (missing DB still yields 401/403); role does not
grant; rigctld parser fail-closed cases; only `get_*` commands sent to a fake
rigctld; non-loopback rigctld address rejected.

INTEGRATION: real Station process with fake postqueue and fake rigctld;
daemon-observed Postfix departure; Message-ID lookup from one test-written
identity row; link view reports no recorder; observer failure keeps the stale snapshot and
reports the error; no secret in logs/SQLite. A manual check against Hamlib
4.5.5 `rigctld -m 1` (dummy rig) on 2026-12-05 returned frequency and mode
and `get_ptt: RPRT -11`, which the API reports as `ptt_active: null`.

LIVE / PRODUCT: none. No real radio, modem, Mercury session, Desktop GUI
or LAN service was exercised.
