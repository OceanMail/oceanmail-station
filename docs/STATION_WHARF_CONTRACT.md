# Station–Wharf contract (v0, provisional)

Status: **provisional** (station #206, gate G-10, row INT-4 of the pre-RF
acceptance gate). Evidence class **U**: the vectors here run against a Station-side mock Wharf
(`tests/wharf_mock.rs`), not against the Wharf.

This is the contract between a Station and the Wharf, the Server part that talks to gateway
Stations (ADR-027 decision 2, PROPOSED). ADR-023 decides the shape (mutual TLS with a
Server-issued Station certificate, operator-approved registration, an item channel and a control
channel on one identity). ADR-025 decides that the Wharf never speaks OCP and that every leg is
encrypted. What the Wharf serves today is taken from `oceanmail-server` main at `1a7b0f1`
(`docs/ARCHITECTURE.md`, "Station registry and the Station listener", "Account-home grant set",
"Station telemetry", and `docs/KEY_DIRECTORY.md`). Where this file and the Wharf disagree, the
vectors say which side has to change, and the disagreement is reported on the Station issue.

| Area | State | Vectors | Station client |
|---|---|---|---|
| Transport and identity (mutual TLS) | Pinned: as served today | `transport` | yes |
| Registration | Pinned: as served today | `registration` | yes |
| Identity and certificate renewal | Pinned: as served today | `identity` | yes |
| Control: crew grants (ADR-015) | Pinned: as served today | `grants` | yes |
| Control: telemetry | Pinned (the Wharf calls the shape provisional) | `telemetry` | yes |
| Control: key directory (ADR-016) | Pinned: `KEY_DIRECTORY.md` v1 and v2 (records) | `keys` | yes |
| Item hand-off | **Open**: protocol not chosen (ADR-025 decision 4) | none yet | no |
| Wharf receipt | **Open**: waits on project PR #74 (OPEN-11, OPEN-12) | none yet | no |
| Balance sync | **Open**: nothing is specified or served | none yet | no |

Nothing in this file is on-air, bench-RF or field evidence.

## 1. Transport and identity

- One listener, **TLS 1.3 only**, HTTP/1.1 or HTTP/2, JSON bodies (`application/json`). The
  Wharf never accepts these routes in plaintext (ADR-009, ADR-025 decision 3).
- **The Server's Station CA** is an ECDSA P-256 CA. The Station pins its SHA-256 fingerprint
  (lowercase hex of the DER certificate) at registration and refuses a Wharf certificate that
  does not chain to that CA.
- **The Station's client certificate** is issued by that CA: ECDSA P-256, `ClientAuth`, subject
  CN = the Station's call sign, a random serial, valid 365 days. It identifies the Station on
  every route below except registration and `/healthz`. The Wharf checks on **every request**
  that the certificate is registered, unrevoked, unexpired and belongs to an enabled Station, so
  a revocation takes effect at the next request.
- **Errors** are `{"error": "<text>"}` with the status. The text is for people; Stations act on
  the status only. A `503` may come with no body.

| Status | Meaning on any Station route |
|---|---|
| `401` | No client certificate (`client certificate required`). |
| `403` | Certificate not registered, revoked or of a disabled Station (`certificate not registered or revoked`). |
| `413` | The body is over the route's limit; the body also has `limit_bytes`. |
| `422` | The request is well-formed JSON but not acceptable; the text says why. |
| `429` | Rate limit; try again later, after `Retry-After` (seconds) when it is sent. |
| `503` | The Wharf cannot answer now (database); retry with backoff. |

Request bodies are at most 16 KiB (16384 bytes), except telemetry, 1 MiB (1048576 bytes,
section 5.2).

## 2. Registration

No client certificate is needed. The operator approves by hand (ADR-023 decision 3).

1. The Station makes an ECDSA P-256 key and a CSR (PEM, at most 8 KiB), and sends
   `POST /v0/stations/registrations` with `{"call_sign": "<name>", "csr_pem": "<pem>"}`.
2. `202`, `Cache-Control: no-store`:
   `{"registration_id": "<uuid>", "poll_token": "<token>", "status": "pending", "csr_sha256": "<hex64>", "server_ca_sha256": "<hex64>", "server_ca_pem": "<pem>"}`.
   `csr_sha256` is over the text of `csr_pem` as sent, without white space around it (not over
   its DER). The Station pins `server_ca_sha256` (it must be the SHA-256 of `server_ca_pem`'s DER) and
   shows `csr_sha256` to its operator, who reads it to the Wharf operator out of band.
3. The Station polls `GET /v0/stations/registrations/<registration_id>` with
   `Authorization: Bearer <poll_token>`: `200 {"id": "<uuid>", "call_sign": "<name>", "status": "pending" | "approved" | "rejected"}`,
   plus `"certificate_pem": "<pem>"` once approved. An unknown id and a wrong token are the same
   `404`; no token is `401`.
4. Refusals: `422` for a call sign that is not a Station name (ADR-011) or a CSR that does not
   parse or verify or is over 8 KiB; `429` with `Retry-After: 3600` after 10 requests an hour
   from one source address (IPv6 per /64); `503` with 1000 requests pending.

   A Station name is the call sign trimmed and lowercased (so `WDX1234` registers as
   `wdx1234`): 1 to 32 of `a-z 0-9 . - _`, beginning and ending with a letter or digit, no two
   separators in a row, not a reserved name (`ship`, `postmaster` and the others the Wharf reserves),
   and either a call sign (3 to 7 letters and digits with a digit after a 1 to 3 character
   prefix that has a letter, such as `wdx1234` or `9v1xx`), a four-letter ship call with no
   digit (`wkrp`), or an interim Grid name (`seabird-k7mn`: letters and digits, `-`, four
   characters with no `0 o 1 l i`). A request still pending after the Wharf's retention period
   is removed, and its poll is `404`: register again.

The Wharf uses only the CSR's public key; the certificate's subject is the call sign as
registered.

## 3. Identity and certificate renewal

- `GET /v0/station/whoami`: `200 {"station_id": "<uuid>", "call_sign": "<name>", "certificate_serial": "<hex>", "certificate_not_after": "<rfc3339>"}`.
- `POST /v0/station/certificate/renew` with `{"csr_pem": "<pem>"}` for a **new** key pair:
  `200 {"certificate_pem": "<pem>", "certificate_serial": "<hex>", "certificate_not_before": "<rfc3339>", "certificate_not_after": "<rfc3339>", "previous_certificate_serial": "<hex>", "previous_certificate_not_after": "<rfc3339>"}`.
  - Only within 90 days of the current certificate's expiry; earlier is
    `409 {"error": "...", "renewable_from": "<rfc3339>"}`.
  - A CSR for the current key, or one that does not parse, is `422`.
  - At most 5 renewals or refused key reuses per certificate in 24 hours, then `429` with
    `Retry-After: 86400`. A CSR that does not parse is not counted.
  - An expired or revoked certificate cannot renew (`403`): register again.
  - The old certificate stays valid until the Station first connects with the new one (then it
    is revoked) or until it expires, so a lost answer does not lock the Station out.

### The Station's client for sections 1 to 3

`src/wharf_client.rs` (station #808). It is a library with one operator command,
`oceanmail-station-wharf register | status | renew` (manual page in section 8). The daemon does not
use it yet, and nothing renews a certificate by itself.

- **Trust.** The operator gives the CA fingerprint, received out of band, when registering. The CA
  itself arrives only with the `202`, so this one connection is judged after the answer: the CA must
  have that fingerprint and the certificate the Wharf showed must chain to it. Otherwise the
  answer is dropped. Later connections verify against the pinned CA in the handshake.
- **State** is one file, `/var/lib/oceanmail-station/wharf.json`, mode 0600, replaced as a whole. It
  holds the keys, the certificate, the pinned CA and the poll token of a waiting registration.
- **An issued certificate** is checked against the key and the pinned CA before it is saved, and
  saved before its first use, because that use retires the old one.
- **Limits.** One command sends one request, or two when it also confirms a new certificate. After a
  `429` the wait is kept in the state file, and nothing is sent until it is over: `Retry-After` if
  the Wharf sends it (at most 24 hours), otherwise 1 hour for registration and 24 hours for renewal.
- **Answers** must be HTTP/1.1 with a `Content-Length`, and at most 256 KiB.

Run by hand on 2026-12-28 against `oceanmail-server` at `ba8d01a` with PostgreSQL 16, on one
computer: registration, approval, `whoami`, a renewal refused as too early, a renewal within 90 days
(the old certificate was then revoked), a revoked certificate, the registration rate limit, a wrong
CA fingerprint, and no Wharf. This run showed that `csr_sha256` is over the PEM text, which section
2 now says; the mock had used the DER.

## 4. Control: crew grants (ADR-015, ADR-023 decision 7)

- `POST /v0/station/grant-events` with
  `{"event_id": "<uuid>", "account": "<name>", "kind": "joined" | "departed", "occurred_at": "<rfc3339>"}`:
  `200 {"event_id": "<uuid>", "result": "<result>"}`, where `result` is one of
  `pending_confirmation`, `already_active`, `departed`, `not_on_station`, `stale`.
  - Idempotent by `event_id`: the same notice again gets the same result. The same `event_id`
    for a different notice is `409`.
  - `occurred_at` more than 10 minutes ahead of the Wharf's clock is `422`.
  - At most 50 unconfirmed joins per Station, then `429`.
  - A join waits for the account holder to confirm it with their own Server login, and expires
    after 7 days unconfirmed. A departure applies at once. The answer does not say whether the
    name is an account.
- `GET /v0/station/grants`: `200 [{"account": "<name>", "call_sign": "<name>", "status": "active" | "departed", "claimed_at": "<rfc3339>" | null, "confirmed_at": "<rfc3339>" | null, "departed_at": "<rfc3339>" | null}]`,
  confirmed grants only, for reconciliation.

## 5. Control: telemetry and keys

### 5.1 Key directory (ADR-016)

As `oceanmail-server` `docs/KEY_DIRECTORY.md` (v1): `PUT /v0/station/keys/sealing` with
`{"alg": "x25519", "public_key": "<base64url, 32 bytes>"}` is `202 {"status": "pending"}` or,
for the key already in the Station's newest record, `200 {"status": "current"}`; a bad key is
`422`. `GET /v0/station/key-directory` is `200 {"records": [{"record": "<base64url>", "signature": "<base64url, 64 bytes>", "directory_key_id": "<hex32>"}]}`
with `Cache-Control: no-cache`. Record format, signature and the Station's selection rules are
that file's.

The Station's side of those rules is `src/key_directory.rs` (station #812). It checks a record
whoever handed it over, keeps the newest one of each Station in the Station database, and gives a
sealing key or the reason why there is none. It reads v1 and v2 records (station #833): a v2
record also gives the Station's Ed25519 signing key, and a record of a version the Station doesn't
know counts by its serial but gives no key. It is tested with records that `oceanmail-server`
at `ba8d01a` signed, and with the 21 reader fixtures of `docs/fixtures/key-record` at server
`7c28be2` (`tests/vectors/key-record`). `oceanmail-station-wharf keys` fetches the directory into it.
Nothing seals to these keys, or checks a signature with a signing key, yet. Handing in this
Station's own signing key (`PUT /v0/station/keys/sealing` with `signing_key`) is not built yet.

### 5.2 Telemetry (provisional shape)

`POST /v0/station/telemetry` with `{"events": [{"seq": <n>, "occurred_at": "<rfc3339>", "kind": "<kind>", "data": {…}}]}`,
1 to 500 events, body at most the Wharf's telemetry limit. `seq` starts at 1 and increases;
`kind` is 1 to 64 of `[a-z0-9_.]`, starting with a letter; `data` is an object of at most
4096 bytes. `200 {"accepted": <n>, "duplicates": <n>, "acked_through": <n>}`: a batch is all or
nothing, a repeated `seq` is a duplicate, and `acked_through` is the highest `seq` with every
earlier one stored, so the Station may drop its copies up to it. Any invalid event makes the
whole batch `422`. Telemetry never carries message content or credentials.

### The Station's client for sections 4 and 5

`src/wharf_client/control.rs` (station #813), in the library of section 3's client. Each call sends one
request and gives a typed answer. The daemon makes none of them yet: no crew change, telemetry or
sealing key leaves the Station by itself. The operator has `oceanmail-station-wharf keys`.

- **Key directory.** The answer goes straight into the Station's key directory (5.1), which checks
  every record against the directory key that the operator gave. An answer of at most 256 KiB
  holds about 250 Stations; a longer one is refused whole.
- **Telemetry** that the Wharf would refuse for its shape is refused here, before it is sent: 1 to 500
  events with rising `seq`, a valid `kind`, at most 4096 bytes of data each, 1 MiB in all.
- **After a `429`** the same kind of request waits: `Retry-After`, or 1 hour. A join that waits does not
  hold back a departure, because a departure can free the place that the join needs.
- **An answer that does not fit the question** (another `event_id`, another Station's grant, a count
  that does not add up) is an error, and nothing is kept.

Run by hand on 2026-12-28 against `oceanmail-server` at `ba8d01a` with PostgreSQL 16, on one computer:
a refused and a pending sealing key, its signed record and its revocation read into a Station
database, joins and departures with every answer but `already_active` and `stale`, the limit of 50 open
joins, and telemetry with a repeat, a gap and a full batch of 500.

## 6. Open parts

These are part of INT-4 but cannot be pinned until their decisions land. Each gets its section
and vectors when it does.

- **Item hand-off.** A standard Internet protocol over the same mutual-TLS identity, chosen when
  Server work reaches it (ADR-025 decision 4; ADR-027 sketches LMTP/SMTP between mailcow and
  the Wharf, not the Station leg). OCP custody ends at the gateway Station, so the hand-off needs
  its own evidence step (ADR-005): the Station records what the Wharf acknowledged, never more.
- **Wharf receipt.** The `wharf_stored` receipt the originating Station receives, which is also
  the Wharf confirmation that deletes a relay copy (gate rows GRID-6, STO-4). Waits on project
  PR #74 and its OPEN-11 and OPEN-12.
- **Balance sync.** Balances are Server-authoritative (gate row SCH-8). No route, format or
  schedule is specified; an unknown allowance blocks new spend and never mints credit on the
  Station side.

## 7. Vectors and the mock Wharf

`tests/vectors/wharf/*.json` hold one scenario each (`transport`, `registration`, `identity`,
`grants`, `telemetry`, `keys`): an ordered list of steps against one fresh Wharf.

- A **request step** has `request` (`method`, `path`, optional `body` and `bearer`), the client
  identity `as` (absent: no client certificate; a key slot such as `key1`: the certificate the
  Wharf issued for that key; `foreign`: a certificate from another CA), and the `response` the
  Station must get: `status`, optional `headers` (exact values), and `body` (JSON) or `text`; or
  `{"tls": "refused"}` when the handshake must fail.
- In expected bodies, `<kind>` matches by shape and `<kind as name>` also keeps the value as
  `name`: `uuid`, `token` (32 characters or more), `hex`, `hex32`, `hex64`, `rfc3339`, `text`
  (any non-empty string), `base64url`, `base64url:64` (64 bytes), `pem:ca`, `pem:certificate`
  (a certificate kept as `name` is the one used later `as` that key slot). `{name}` must equal a
  kept value. Anything else is exact, and objects must have exactly the keys given.
- In requests, `{name}` is replaced by the kept value and `<csr:slot>` by a fresh PEM CSR for
  that slot's ECDSA P-256 key.
- An **operator step** (`{"operator": ...}`) stands for the Wharf operator: `approve` or
  `reject` a registration, `revoke`, `disable` or `enable` a Station, `confirm` a crew join as
  its holder, `sign_key` (sign the pending sealing key), `advance_days` (move the Wharf's clock).
  `{"setup": "register"}` registers and approves a Station in one step.
- After a scenario that kept `ca_sha` and `ca_pem`, the runner also checks that the pinned
  fingerprint is the SHA-256 of that PEM and that it is the CA the TLS handshake used.

`tests/wharf_mock.rs` serves this contract over real mutual TLS (rustls, TLS 1.3 only, a
throwaway CA from `rcgen`) with in-memory state, and runs every scenario against it with a
client that holds the certificates the mock issued. Every request goes through the Station's own
client (`src/wharf_client`), so its TLS, HTTP and CA pin are tested too. The mock is test code only. It is not a
Wharf, and passing it proves that the vectors agree with this file and that a Station client
written to them works against a Wharf that follows it. It does not show that the Wharf does.

The limits have their own scenarios (station #806): `registration_limits` (the Station-name
check, the 8 KiB CSR, 10 registrations an hour, 1000 pending) and `station_limits` (the 16 KiB
and 1 MiB bodies, 5 renewals in 24 hours, 50 unconfirmed joins and their expiry after 7 days).
Their values are from `oceanmail-server` main at `23e0141`, in
`crates/oceanmail-server/src/`: `stations/limit.rs`, `stations/store.rs`, `stations/renew.rs`,
`stations/api.rs`, `stations/telemetry.rs`, `home/store.rs`, `home/api.rs` and
`accounts/names.rs`. They need three more kinds of step: the operator's `advance_hours`, and
`{"setup": "pending_registrations", "count": N}` and
`{"setup": "pending_joins", "call_sign": ..., "count": N}`, which put that many waiting
requests or unconfirmed joins in place without sending them. In requests, `<pad:N>` adds `N`
spaces, also after a CSR (`<csr:key1><pad:100>`).

**Open:** at `23e0141` the Wharf's error bodies also carry a `code`, plus `reason` on `422`
(gateway API 0.1, section 2.4). The mock and these vectors still use `{"error": "<text>"}`
(and `limit_bytes` on `413`), so against that Wharf every error step would fail on its extra
keys. Its status changes too for a body of the wrong shape (a field missing or of the wrong
type): the Wharf answers `400` (`malformed`), where the mock and some vectors have `422`, and
the table in section 1 has no `400`. Both belong to the gateway API work (station #814). Running these vectors against a lab
Wharf, and a client for sections 4 and 5, are follow-up work.
