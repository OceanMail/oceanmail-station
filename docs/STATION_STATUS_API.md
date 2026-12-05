# Station link/radio status and evidence-trail API (read side)

Status: laboratory read API, loopback only. Adds the read endpoints that the
2026-12 Station UI mockups showed as missing (oceanmail-desktop
`docs/design/mockups/2026-12-station-ui/`). Queue cancel/retry, gateway/relay
settings and any write path are **not** included.

LAN exposure remains blocked: `parse_loopback_bind` is unchanged. The proposed
crew-device authentication model for the boat network is ADR-013 in
`OceanMail/oceanmail-project` (draft, not accepted).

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
| `GET /api/v1/link/attempts?remote_system=&limit=` | `station_status_read` | Transport attempt records with their events, newest first. `limit` 1..=500, default 50. |
| `GET /api/v1/messages/{observation_id}/evidence` | `outbound_evidence_read` | Evidence trail for one observed outbound job. |
| `GET /api/v1/messages/evidence?message_id=` | `outbound_evidence_read` | Same trail, looked up through the recorded Message-ID map. |

`outbound_evidence_read` is a new, **vessel-wide** permission: the trail
contains sender and recipient addresses of any observed job. It is an
operator/diagnostic grant, not an account-scoped one. An account-scoped trail
for a user's own Sent mail needs a recorded message-to-account binding that
does not exist yet; ADR-013 proposes it. Until then Desktop must not show
this vessel-wide data inside one user's Sent view.

The pre-existing evidence routes (`/api/v1/queues/outbound*`) stay
unauthenticated loopback lab diagnostics, unchanged by this slice.

## Evidence trail rules

The trail always lists these steps in this order:

| Step | Recorder | Proves | Does not prove |
| --- | --- | --- | --- |
| `accepted_into_station_postfix` | daemon queue observer | job seen in local Postfix | any transfer |
| `left_postfix_queue` | daemon queue observer | job disappeared between two observations | why it left; handoff; transmission |
| `uucp_job_created` | `oceanmail-uucp-evidence record` | exact Taylor UUCP job queued | transfer |
| `queued_at_transport_attempt_start` | `oceanmail-uucp-evidence attempt-snapshot` | mapped job was queued when a uucico attempt began | that it was sent in that attempt |
| `sent_over_link` | **none** | nothing | always empty |
| `remote_mailbox_receipt_observed` | `oceanmail-remote-receipt-evidence` | exact message in far-side mailbox (lab) | human reading |
| `returned_remote_receipt_observed` | `oceanmail-returned-receipt-evidence` | returned receipt validated and correlated; `trust_state` is `lab_peer_transport_unverified` | production peer authentication; reading |
| `read_by_recipient` | **none** | nothing | always empty |

- A step is `recorded: true` only when its own recorder wrote a row for this
  observation. A later recorded step never fills an earlier empty one. A
  `reappeared` event alone is not a departure.
- `recorder_exists: false` marks steps with no recorder at all.
  `recorder_table_present: false` marks a recorder that has never run on this
  Station (table absent), which is different from "ran, no row".
- `strongest_recorded_step` is the last recorded step in list order. Earlier
  steps may still be empty; they are not implied.
- The attempt record shows `attempt_process_outcome` as recorded. Process
  success is not receipt.

## Link and radio

`/api/v1/link` groups transport attempts by remote UUCP system:
`attempts_recorded`, `attempts_without_finish`, last start/finish, last process
success and failure, last `transport_progress_observed` event. An attempt with
no recorded finish is reported as `no_finish_recorded`, not "connected"; a
crashed caller leaves the same state. An unknown recorded outcome is reported
as a failure, never a success.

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
state (HERMES owns Mercury's control port), per-message RF transmission, and
Grid peer state.

## Validation

```bash
cargo test --locked
cargo build --locked
python3 scripts/test-status-api.py
```

STATIC / UNIT: trail never infers empty steps from later ones; reappeared is
not departure; absent recorder tables; attempt states including unknown
outcome; auth before lookup (missing DB still yields 401/403); role does not
grant; rigctld parser fail-closed cases; only `get_*` commands sent to a fake
rigctld; non-loopback rigctld address rejected.

INTEGRATION: real Station process with fake postqueue and fake rigctld;
evidence written by the real recorder binaries; daemon-observed Postfix
departure; Message-ID lookup; observer failure keeps the stale snapshot and
reports the error; no secret in logs/SQLite. A manual check against Hamlib
4.5.5 `rigctld -m 1` (dummy rig) on 2026-12-05 returned frequency and mode
and `get_ptt: RPRT -11`, which the API reports as `ptt_active: null`.

LIVE / PRODUCT: none. No real radio, modem, HERMES/Mercury session, Desktop GUI
or LAN service was exercised.
