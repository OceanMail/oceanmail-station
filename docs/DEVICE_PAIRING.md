# Crew-device pairing and device-key tokens (ADR-013, slice 1)

Authority: project ADR-013 (accepted 2026-12-05). This slice implements
pairing, device-key access tokens, admin device management and the optional
TLS LAN listener (see the end of this document). The plain-HTTP listener stays
loopback-only and `parse_loopback_bind` is unchanged. Account grants through
the account holder's mail credential (§4) and the submission-account binding
(§5) are later slices.

## Flow

1. **Create a code.** Either the Station console
   (`oceanmail-device-pairing start [--permission P]...`, run as the Station
   service user; this is how the first admin device is bootstrapped) or a
   device holding `station_admin` (`POST /api/v1/devices/pairings`
   `{"permissions": [...]}`). The code is ten Crockford base32 characters
   shown as `XXXXX-XXXXX`, valid 5 minutes, single use. Only its SHA-256 is
   stored.
2. **Pair.** The device generates an Ed25519 key pair and sends
   `POST /api/v1/devices/pair` `{"code", "public_key" (64 hex), "label"}`.
   The Station stores device id, public key, label and the permissions named
   on the code; with none named, the device has **no permissions**.
   The `device_paired` event records which key was paired and where the
   request came from (see "Confirming the right device paired").
3. **Log in.** `POST /api/v1/devices/{id}/challenge` returns a 32-byte
   challenge (60 s, one outstanding per device). The device signs
   `"oceanmail-station-device-token-v1\0" || station_id || "\0" || device_id || "\0" || challenge`
   and sends `POST /api/v1/devices/{id}/token` `{"challenge", "signature"}`.
   A challenge allows one verification attempt. The response is a 1-hour
   bearer token, held only in Station memory.
4. **Use.** `Authorization: Bearer <token>` on any authenticated route. The
   context has `authentication: "device_key_token"`, `role: "device"`,
   `user_id: "device:<id>"` and no account grants.

## Admin routes (`station_admin`)

| Route | Effect |
| --- | --- |
| `GET /api/v1/devices` | List devices (public material only). |
| `PUT /api/v1/devices/{id}/permissions` `{"permissions": [...]}` | Replace a device's Station permissions. |
| `POST /api/v1/devices/{id}/revoke` | Revoke; its tokens and challenge are dropped. |

The console tool also has `list` and `revoke --device-id ID`.

## Confirming the right device paired

`oceanmail-device-pairing list` prints each device with `key_fingerprint`:
the SHA-256 of the raw 32-byte Ed25519 public key, lowercase hex, in 16
groups of four separated by spaces, for example
`6668 7aad f862 bd77 6c8f c18b 8e9f 8e20 0897 1485 6ee2 33b3 902a 591d 0d5f 2925`.
The admin compares it with the fingerprint of the key the device holds. A
stored key that does not parse is listed with `"key_fingerprint": null`.
`GET /api/v1/devices` is unchanged and does not carry the fingerprint.

A completed pairing writes one `device_paired` row to `device_events`, in the
same transaction as the device row, with this JSON in `detail`:

| Field | Meaning |
| --- | --- |
| `key_fingerprint` | The paired key's fingerprint, in the format above. |
| `source` | `loopback` or `lan_tls`: where the pairing request arrived. |
| `peer` | The requesting peer's IP address. |
| `code_created_by` | Who created the code: `station-console` for the console tool, otherwise the admin principal that called `POST /api/v1/devices/pairings`. |

`source` is derived from the peer address, not from the listener: the
plain-HTTP listener binds loopback only, so a non-loopback peer can only have
used the TLS LAN listener. Any loopback peer is recorded as `loopback`,
including a client on the Station host that reaches the TLS listener (for
example when it is bound to `0.0.0.0` or to a loopback address). A pairing made by an in-process caller with no
network peer (unit tests) has `source: "in_process"` and `peer: null`. The
record says where the request came from; it does not prove who was holding
the device.

## Rules

- Every request re-reads the device row: revocation or a permission change
  takes effect on the next request, including changes made by the console
  tool while the daemon runs.
- Wrong, used and expired codes all return the same `403 pairing_rejected`.
  Ten failed pairing attempts within ten minutes invalidate every pending
  code.
- Weak or duplicate public keys and control characters in labels are refused.
- Tokens do not survive a Station restart; devices re-prove possession.
- Stored permissions that no longer parse make the device unusable (fail
  closed).
- Every pairing, permission change and revocation is written to
  `device_events` with the acting principal.
- Lab bearer credentials (`OCEANMAIL_LAB_AUTH_FILE`) keep working alongside
  device tokens on loopback, in lab mode (`OCEANMAIL_LAB_MODE=1`) only.

## Storage

Station SQLite holds device public keys, labels, permissions, code hashes and
audit events: no private key, token or plaintext code. A pairing code hash is
short enough to brute-force offline, but codes expire after 5 minutes and are
single use.

## Validation

STATIC / UNIT: `cargo test --locked` (`devices::tests`): code format,
single-use and expiry, failure lockout, weak/duplicate keys, wrong key, wrong
station, consumed and expired challenges, token expiry, immediate revocation
and permission change, corrupt permissions fail closed, key fingerprint
format, fingerprint and source stored in the `device_paired` event, console
`list` records with fingerprints.

INTEGRATION: `cargo test --locked --test device_pairing` runs the real Station
and console binaries over loopback HTTP: console-bootstrapped admin pairs a
crew device, default no permissions, grant then access, console revocation
without restart, no token in SQLite/WAL, tokens lost on restart while the
device stays paired.

LIVE / PRODUCT: none. No LAN, TLS, Desktop or mobile client yet.

## TLS LAN listener (ADR-013 §1, slice 2)

Off unless configured. Bad configuration fails startup; there is no
plain-HTTP fallback.

| Variable | Meaning |
| --- | --- |
| `OCEANMAIL_LAN_TLS_BIND` | `IP:port` for the TLS listener on the Station's vessel-network address, e.g. `192.168.4.1:8443`. Do not use `0.0.0.0`: in gateway mode (Starlink, marina Wi-Fi) it would also listen on the WAN side. |
| `OCEANMAIL_TLS_SANS` | Required with the bind: comma-separated DNS names and IP addresses devices use to reach the Station (e.g. `oceanmail-station.boat,192.168.4.1`). |
| `OCEANMAIL_TLS_DIR` | Optional; default `tls/` beside the state database. |

- First start creates a Station CA (ECDSA P-256): `ca.key` (owner-only,
  checked on every start) and `ca.pem`. The server key and certificate are
  regenerated in memory at every start for the current names, so changing
  `OCEANMAIL_TLS_SANS` needs only a restart.
- Devices pin the CA. `ca_sha256` (SHA-256 of the CA certificate DER) is
  returned with every pairing code, from both the console tool and the
  admin API, so it can be shown or put in a QR code with the code.
- TLS 1.3 only, rustls with the aws-lc-rs provider and post-quantum hybrid key
  exchange preferred.
- The TLS listener serves health plus the authenticated routes only (auth
  context, link/status/evidence, device pairing and management). The legacy
  loopback diagnostic routes (`/api/v1/station`, `/api/v1/queues/outbound*`,
  `/api/v1/security/storage`) are never mounted there. On loopback they
  require `station_status_read` since station #116.
- The TLS listener accepts paired-device tokens only. Phase 4J laboratory
  runtime bearer credentials (`OCEANMAIL_LAB_AUTH_FILE`) work on loopback
  only, and only in lab mode (`OCEANMAIL_LAB_MODE=1`), because ADR-013 rejects long-lived static tokens on the vessel network.
- Pairing failures are counted per network peer: one device that sends
  10 wrong codes in 10 minutes is refused until the window passes (logged as
  `pairing_peer_locked_out`), without cancelling other people's codes. Only
  100 failures from all peers together invalidate every pending code.
- A device may hold up to 8 outstanding challenges; a token request names the
  one it answers, so someone else requesting challenges does not lock a
  device out. Each challenge still allows one attempt.
- The issuer is rebuilt with the station id recorded in `ca.station` when the
  CA was made, and checked against `ca.pem`, so a later id change cannot
  produce certificates that fail to chain to the pinned CA.
- An existing `OCEANMAIL_TLS_DIR` that is group- or world-accessible is
  refused, never chmodded.
- The loopback plain-HTTP listener (`OCEANMAIL_BIND`) stays loopback only.

### Packaged Station (systemd)

The unit refuses public Internet peers at the socket layer and allows
loopback, link-local and private (RFC 1918 / RFC 4193) peers so the TLS
listener is reachable on the vessel network. To narrow it to the boat's own
subnet, add a drop-in, for example
`/etc/systemd/system/oceanmail-station.service.d/lan.conf`:

```ini
[Service]
IPAddressAllow=
IPAddressAllow=localhost 192.168.4.0/24
```

Set `OCEANMAIL_LAN_TLS_BIND` and `OCEANMAIL_TLS_SANS` in
`/etc/default/oceanmail-station`. Pairing codes come from
`runuser -u oceanmail -- oceanmail-device-pairing start`; the tool finds the
packaged database, never creates one, and refuses to run as a user who does
not own it.
- Storage gate: `ca.key` is a Station secret at rest, protected by file
  ownership/mode only. Host-volume encryption remains a separate deployment
  requirement (`PHASE4_STORAGE_SECURITY.md`).

INTEGRATION (`cargo test --locked --test lan_tls`): pairing, login and an
authenticated status read over TLS with the pinned CA; legacy routes return
404 on the TLS listener; another Station's CA is refused; plain HTTP to the
TLS port gets no HTTP response; bad SAN configuration fails startup; the
loopback listener still answers on plain HTTP. The test binds the TLS
listener on 127.0.0.1; no real vessel network was used.

## Account grants (ADR-013 §4, slice 3a)

A paired device gets access to a mail account only when that account's own
mail credential is presented once, by the device itself:

```
POST /api/v1/devices/self/accounts   {"account": "alice", "password": "..."}
GET  /api/v1/devices/self/accounts
DELETE /api/v1/devices/self/accounts/{account}
```

- Only a device-key token can call these; laboratory runtime credentials
  cannot create or hold device grants. No Station permission (including
  `station_admin`) is needed or sufficient: the credential is the authority.
- The Station checks the credential with an IMAP `LOGIN` (synchronizing
  literals, so any password byte except NUL works) against its own mail store
  at `OCEANMAIL_IMAP_VERIFY_ADDR` (loopback only, e.g. `127.0.0.1:143`). It
  never stores or logs the credential. Unset, the route answers 503
  `account_verification_not_configured`.
- Default grant: `context_read` and `sent_evidence_read`; the request may name
  a subset (duplicates are ignored). An IMAP `NO` carrying `[UNAVAILABLE]`,
  `[PRIVACYREQUIRED]` or `[SERVERBUG]` answers 503, not 403. Adding and
  removing a grant are logged as device events. Wrong password and unknown account both answer 403
  `account_credential_rejected`. 5 failures in 10 minutes from one device
  answer 429 until the window passes.
- Grants are stored per device (`device_account_grants`), re-read on every
  request, and deleted when the device is revoked. A device may remove its own.
- The account holder may list and remove every device granted to their
  account (owner decision 2026-12-08): from any paired device,
  `POST /api/v1/devices/self/accounts/{account}/grants` and
  `POST /api/v1/devices/self/accounts/{account}/grants/{device_id}/remove`,
  each with `{"password": ...}` checked like adding a grant (same lockout).
  Removal by the holder is logged with actor `account_holder`.
- `sent_evidence_read` is granted but no account-scoped evidence route exists
  yet: that needs the SMTP submission account recorded per message (slice 3b).
- A grant for an account whose departure time has passed authorizes nothing
  and is not listed (see "Account departure" below).

STATIC / UNIT: IMAP exchange against an in-test server (special-character
password, wrong password, unknown user, unreachable store), loopback-only
address, grant store/load/remove.
INTEGRATION (`cargo test --locked --test device_pairing`): real Station
process; no grant before the credential, 403 on a wrong password, grant
effective on the next request with the same token, device removes its own
grant, lockout, credential absent from the state database, 503 without a
mail store. Also run once by hand against Dovecot 2.3.21 on loopback with
`disable_plaintext_auth = yes` (the ignored test `real_imap_server_login`).
LIVE / PRODUCT: none.

## Account departure (ADR-015 §5, admin slice)

A `station_admin` principal sets, changes or cancels the date an account
leaves this Station. Same authority as the device admin routes: a paired
device with `station_admin`, or a loopback laboratory credential with it.

| Route | Effect |
| --- | --- |
| `GET /api/v1/accounts/{account}/departure` | `{"account_id", "departure": null}` or the record below. |
| `PUT /api/v1/accounts/{account}/departure` `{"departure_at_unix": N, "grace_days": N}` | Set or change. `grace_days` is optional. |
| `DELETE /api/v1/accounts/{account}/departure` | Cancel: `{"account_id", "cancelled": true}` (`false` if none was set). |
| `GET /api/v1/accounts/departure-policy` | `{"default_grace_days": N}` |
| `PUT /api/v1/accounts/departure-policy` `{"default_grace_days": N}` | Set this Station's default grace. |

Record: `account_id`, `departure_at_unix`, `grace_days`,
`grace_ends_at_unix`, `short_grace_confirmed`, `departed`.

- **At the departure time the account's grants stop authorizing requests**,
  on every device. The check is part of the grant read that every request
  already does, so it needs no restart and no token change. The grant rows
  stay until purge (station #138); the device no longer sees them in
  `GET /api/v1/devices/self/accounts`, and adding a grant for a departed
  account answers 409 `account_departed` after the credential check.
- A departure can be changed or cancelled only before it passes (ADR-015 §5).
  After that both answer 409 `departure_passed`. There is no route yet to
  bring a departed account back before purge.
- `departure_at_unix` before the Station's current time answers 400
  `departure_in_past`; the current second is accepted and ends access at
  once. More than 3650 days ahead answers 400 `invalid_request`.
- Grace: 30 days unless the Station default was changed. A new departure
  without `grace_days` takes the Station default at that moment; a change
  without it keeps the account's grace. Range 0 to 365 days. The Station
  default itself is 7 to 365 days.
- Grace below 7 days answers 409 `short_grace_needs_holder_confirmation`
  unless the account holder has confirmed it. The confirmation is stored
  with the departure (`short_grace_confirmed`) and is dropped when the
  departure is cancelled. No route records it yet: that comes with holder
  self-service (station #137).
- The admin gains nothing on the account: no grant is created and nothing of
  the account's mail is read. The route does not check that the account
  exists, so it does not reveal which accounts do.
- Every set, change, cancel and default-grace change is written to
  `device_events` with the acting principal (`account_departure_set`,
  `account_departure_changed`, `account_departure_cancelled`,
  `departure_default_grace_changed`).
- Not in this slice: purge at the end of grace (#138), the pre-purge warning
  (#139), refusing new outbound mail after departure (#140), and the
  departure notice to the Server (Server frozen). Nothing uses
  `grace_ends_at_unix` yet.

Storage: `account_departures` (one row per account) and
`account_departure_policy` (one row) in the Station SQLite database.

STATIC / UNIT (`cargo test --locked --lib account_grants`), with an injected
clock: set, change, cancel and expiry at the exact second; time and grace
bounds; configurable Station default; the short-grace flag; 401/403 for
non-admins on every departure route; the token-to-grants request path one
second either side of departure.
INTEGRATION: none added; the existing `device_pairing` tests still pass
against a real Station process.
LIVE / PRODUCT: none.

## Account purge (ADR-015 §5, station #138)

At the end of grace (`grace_ends_at_unix`, the departure time plus grace) the
Station purges the account's grants and device-to-account links and keeps
one non-content purge record. The daemon checks every
`OCEANMAIL_PURGE_INTERVAL_SECONDS` (default 600) and once at startup. No
route starts or schedules a purge; it follows the departure the admin set.

- **Removed:** every `device_account_grants` row for the account, and the
  account name in the `device_events` grant events
  (`account_grant_added`, `account_grant_removed`) that link a device to
  it. Those events stay with their device, time and actor; only the account
  name is cleared. Other accounts' grants and events are untouched.
- **Kept:** the admin's departure events, and the departure itself, which
  moves from `account_departures` into the purge record. A purged account
  still reads as departed: its departure cannot be changed or cancelled
  (409 `departure_passed`), adding a grant answers 409 `account_departed`
  after the credential check, and the submission policy service keeps
  refusing its new mail (#140), because both read the departure the same
  way.
- **Devices:** after purge a device gets the same answers for the account as
  for an account this Station never had: no grant in
  `GET /api/v1/devices/self/accounts`, 403 on account routes, and
  `removed: false` from `DELETE /api/v1/devices/self/accounts/{account}`.
- **Purge record** (`account_purges`, one row per account; also written as an
  `account_purged` event): account, departure time, grace, start and finish
  time, and item counts (`account_grants`, `device_account_links`). The
  unsynced count is `unknown`: there is no sync model yet. Nothing from the
  account's mail is read or kept.
- **Steps:** start (`account_purge_started` event), grants, device links,
  finish. Each step is one SQLite transaction that also records the next
  step, so a purge cut off by a power cut or restart finishes on the next
  run, and running it again changes nothing.
- **Not in this slice:** content keys and mail copies (encryption-at-rest
  gate, #12), relay copies, the Server copy, and stripping the account
  binding from transport evidence (`observed_submission_accounts`). There is
  no route to bring a purged account back.

STATIC / UNIT (`cargo test --locked --lib account_grants`), with an injected
clock: nothing before the end of grace and purge at the exact second;
counts and other accounts untouched; a kill after each step, then a restart
that finishes with the same record; repeat runs change nothing; the record
holds no content; a purged account still reads as departed (departure
fixed, no grant authorizes); devices get the unknown-account answers.
INTEGRATION: none added.
LIVE / PRODUCT: none.
