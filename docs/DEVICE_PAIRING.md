# Crew-device pairing and device-key tokens (ADR-013, slice 1)

Authority: project ADR-013 (accepted 2026-12-05). This slice implements
pairing, device-key access tokens, admin device management and the optional
TLS LAN listener (see below). The plain-HTTP listener stays loopback-only and
`parse_loopback_bind` is unchanged. Later slices, also described here, add
account grants through the account holder's mail credential (§4, "Account
grants" below) and account departure (ADR-015). The submission-account binding
(§5) and its per-account Sent routes are in
[STATION_STATUS_API.md](STATION_STATUS_API.md#per-account-sent-evidence-adr-013-5).

## Flow

Code first, approval after (ADR-013 owner amendment 2026-12-23, station
#769). A code carries no permissions: the device pairs, says what access it
wants and waits, and an admin approves it with the permissions the admin
sets, or refuses it.

1. **Create a code.** "Pair device" on the Station's own display, which
   needs no sign-in (`POST /api/v1/devices/pairings` `{}` on the loopback
   listener with no `Authorization` header; recorded as
   `station-display`), a device holding `station_admin` (the same route,
   with its token, on either listener), or the Station console
   (`oceanmail-device-pairing start`, run as the Station service user). The
   answer is `{"pairing_id", "code", "expires_at_unix", "ca_sha256"}`. The
   code is ten Crockford base32 characters shown as `XXXXX-XXXXX`, single
   use, valid 5 minutes (`OCEANMAIL_PAIRING_CODE_SECONDS`, 60 to 3600).
   The Station keeps only its SPAKE2 scalar (see "The pairing exchange"),
   for the code's lifetime. A body that names permissions is refused
   (422). Each tap makes another code, and each code pairs one device; at
   most `MAX_PENDING_PAIRING_CODES` (8) are pending at once (429
   `too_many_pending_codes`). The Station never shows a code to the device
   that is pairing: a waiting device reaches none of these routes.
   - `GET /api/v1/devices/pairings/{pairing_id}`: `state` is
     `waiting_for_device`, `paired` (with `device_id` and `device_label`,
     which the display shows beside the code), `cancelled` or `expired`.
   - `DELETE /api/v1/devices/pairings/{pairing_id}`: cancel a pending code
     (404 once used, cancelled or expired).
   Both take the same callers as the create route: the display on loopback
   without sign-in, or an admin device. On the TLS LAN listener a request
   without sign-in is refused (401). Do not put a proxy in front of the
   plain loopback listener (`OCEANMAIL_BIND`): a request there without a
   token counts as the Station's own display. That grants nothing without an
   admin's approval, but it could fill the pending codes and waiting devices
   and so hold up pairing until an admin refuses the extra devices.
   A code also vanishes on too many wrong entries (see "Rules").
2. **Pair.** The device generates an Ed25519 key pair and proves the code
   without sending it, by the exchange below (station #782):
   `POST /api/v1/devices/pair/start`, then `POST /api/v1/devices/pair/finish`.
   The browser pairing page has its own route that takes the code (see
   "The browser page"). The Station stores device id, public key and label.
   The device is **waiting** and has **no permissions**. The 201 answer is
   `{"device_id", "station_id", "label", "permissions": [], "state":
   "waiting_for_approval"}`, with `cB` from the exchange. At most `MAX_WAITING_DEVICES` (32) wait at
   once; past that the pairing is refused with 429
   `too_many_waiting_devices` and the code stays usable.
   The `device_paired` event records which key was paired and where the
   request came from (see "Confirming the right device paired").
   **Resuming (station #146).** The same code with the same public key,
   while the code is still within its 5 minutes, in a new exchange, answers 201 with the device
   that code already made (same device id, label and permissions) and writes
   a `device_pair_resumed` event; it is not counted as a failure. This lets a
   device whose answer was lost, or that could not save the device id,
   finish with the key it already holds. Any other key with a used code, an
   expired code, or a revoked device is refused as before.
   A resume works even while the peer is locked out for failed attempts, so
   a lost answer followed by bad retries does not strand the saved key;
   everything else stays refused during the lockout.
3. **Ask and wait.** A waiting device logs in as in step 4 and, with that
   token, reaches only its own request; every other route refuses it (401),
   whatever it asked for:
   - `GET /api/v1/pairing/request`: `{"device_id", "label", "state":
     "waiting_for_approval", "requested_permissions", "removed_at_unix"}`.
   - `PUT /api/v1/pairing/request` `{"permissions": [...]}`: name or change
     the access it wants. The request grants nothing by itself.
   - `DELETE /api/v1/pairing/request`: withdraw; the pairing is removed.
   A device not approved within 7 days of pairing
   (`OCEANMAIL_PAIRING_WAIT_DAYS`, 1 to 90) can no longer log in and is
   removed (`device_waiting_expired`): when it next pairs, is listed by
   `GET /api/v1/devices/waiting` or is approved. Once approved, these routes refuse
   it (401).
4. **Approve.** An admin lists the waiting devices, sets each one's
   permissions and approves or refuses it (see "Admin routes"), all in one
   session. `station_admin` is given only when the admin names it; the
   device's request is shown, never applied. The pairing defaults are ticked
   in advance (see "What an approved pairing gets"). The first admin device
   is paired and approved from the console:
   `oceanmail-device-pairing start`, then `waiting` and
   `approve --device-id ID --permission station_admin`.
5. **Log in.** `POST /api/v1/devices/{id}/challenge` returns a 32-byte
   challenge (60 s, one outstanding per device). The device signs
   `"oceanmail-station-device-token-v1\0" || station_id || "\0" || device_id || "\0" || challenge`
   and sends `POST /api/v1/devices/{id}/token` `{"challenge", "signature"}`.
   A challenge allows one verification attempt. The response is a 1-hour
   bearer token, held only in Station memory.
6. **Use.** `Authorization: Bearer <token>` on any authenticated route. The
   context has `authentication: "device_key_token"`, `role: "device"`,
   `user_id: "device:<id>"` and no account grants.

## The pairing exchange (station #782)

The code proves the Station and the device to each other, and binds the
Station's CA, without the code crossing the network: SPAKE2 (RFC 9382) on
edwards25519 with SHA-256, HKDF-SHA256 and HMAC-SHA256, and the RFC's `M`
and `N` for that curve. A relay that has its own certificate accepted by
the device, or anyone guessing the code, gets keys that do not match; it
learns nothing it can test offline, and each try costs one failed attempt.
The code in `src/pairing_pake.rs`; the contract vectors, which the Desktop
is tested against too, in `tests/vectors/pairing/spake2.json`, made by an
independent implementation (`spake2.mjs` beside them, Node, no packages).

| Value | What it is |
| --- | --- |
| slot | The code's first two characters, normalized. Sent in the clear, so the Station knows which pending code is meant; no two live codes share one. The other eight characters (40 bits) are never sent. |
| `w` | SHA-512(`oceanmail-pairing-1`, a zero byte, the normalized ten characters), read as a big-endian number, modulo the group order. Big-endian in the transcript. |
| `A` | The device's Ed25519 public key, 32 bytes. |
| `B` | The SHA-256 of the Station CA, 32 bytes. The device uses the CA **it received** (the one its TLS connection checked), never the `ca_sha256` the Station answers with. |
| AAD | `oceanmail-pairing-1`, the pairing id and the label exactly as sent, each with its 8-byte little-endian length in front. |

1. `POST /api/v1/devices/pair/start` `{"slot", "public_key" (64 hex),
   "label", "pA" (64 hex)}`: `pA = x·G + w·M` for a fresh secret `x`. The
   Station answers 200 `{"exchange_id", "pairing_id", "ca_sha256", "pB"}`,
   `pB = y·G + w·N`. Nothing is paired yet.
2. Both sides compute `K = 8·x·(pB − w·N)` (the device) or `8·y·(pA − w·M)`
   (the Station), the transcript `TT` = `A`, `B`, `pA`, `pB`, `K`, `w`, each
   length prefixed, and `Ke || Ka = SHA-256(TT)`,
   `KcA || KcB = HKDF(salt none, Ka, "ConfirmationKeys" || AAD)`,
   `cA = HMAC(KcA, TT)`, `cB = HMAC(KcB, TT)`.
3. `POST /api/v1/devices/pair/finish` `{"exchange_id", "cA"}`. Only when
   `cA` checks out is the device paired (or its pairing resumed), and only
   then does the Station answer, 201, with `cB`. The device checks `cB`
   before it trusts the pairing. If the Station sent `cB` first, a guesser
   could test a code and leave without being counted.

What the Station refuses, all with the same `403 pairing_rejected` and each
counted toward the cap in "Rules": an unknown slot, a share that is not a
canonical encoding of a point in the prime-order group (the identity and the
small-order points included), a wrong `cA`, and an unknown, finished or
expired exchange. An exchange takes one `cA`. Exchanges that are not
finished end with their code, and at most `MAX_OPEN_EXCHANGES` (32) are open
at once; past that the oldest is dropped. A malformed public key or label is
`400 invalid_request`. A Station without the TLS LAN listener has no CA to
bind: `pair/start` answers 503 `no_station_ca`, and only the browser route
is left there.

No memory-hard function stretches the code: it is random (50 bits), single
use and lives 5 minutes, and the exchange allows no offline test of a guess.
The Station keeps `w` instead of a hash of the code, which is worth exactly
as much to someone who steals the database; it is deleted when the code is
cancelled or its lifetime is over. After the code is used, `w` stays for
the rest of that lifetime so the same key can resume (station #146).

### The browser page

The browser pairing page (`/pair`, [STATION_WEB_UI.md](STATION_WEB_UI.md))
sends the code itself, inside TLS, to its own route
`POST /api/v1/devices/pair/browser` `{"code", "public_key", "label"}`: the
same answers, rules, resume and cap as above, recorded with method
`browser_code`. The page cannot do better. It is served by the Station it
pairs with, so a relay whose certificate the browser accepted would serve its
own page too, and that page could send the code anywhere. The page's
protection is the TLS certificate alone: the crew member must have installed
and trusted the Station CA (`ca_sha256` comes with every code) before
opening it, and must not accept a certificate warning there. Native clients
(the Desktop) use the exchange; the old `POST /api/v1/devices/pair` is gone.

## Admin routes (`station_admin`)

| Route | Effect |
| --- | --- |
| `GET /api/v1/devices` | List devices: public material, `key_fingerprint`, `pairing` (see below), `approved_at_unix` (`null` while waiting) and `requested_permissions`. |
| `GET /api/v1/devices/waiting` | Devices waiting for approval, oldest first: `device_id`, `label`, `requested_permissions`, `default_permissions` (ticked in advance), `paired_at_unix`, `removed_at_unix`, `key_fingerprint`, `pairing`. |
| `POST /api/v1/devices/{id}/approve` `{"permissions": [...]}` | Approve a waiting device with exactly these permissions (404 if it is not waiting). Without `permissions` (`{}`) it gets the pairing defaults; `[]` gives none. |
| `POST /api/v1/devices/{id}/refuse` | Refuse a waiting device: its pairing is removed. |
| `PUT /api/v1/devices/{id}/permissions` `{"permissions": [...]}` | Replace an approved device's Station permissions (404 for a waiting one: approve it instead). |
| `POST /api/v1/devices/{id}/revoke` | Revoke; its tokens and challenge are dropped. |

Changing a pairing's permissions, and approving a device with
`station_admin`, also need the administrator PIN (next section).

The console tool also has `waiting`, `approve --device-id ID [--permission
P]... [--defaults no]`, `refuse --device-id ID`, `list` and `revoke --device-id ID`.
Its `approve` gives the pairing defaults and each permission named;
`--defaults no` leaves the defaults out.

## The administrator PIN (station #876, ADR-013 section D)

Owner decision, 2026-12-29 (Q73): a paired device with `station_admin` signs
in with its device key, plus a PIN. The key signs the device in as above. For
a risky action the device also sends the PIN, so a phone left unlocked is not
enough to change who is in charge.

**Setting it.** On the Station console only, as the Station service user; no
route sets, shows or resets it:

```sh
runuser -u oceanmail -- oceanmail-device-pairing set-pin      # asks twice; also resets it
runuser -u oceanmail -- oceanmail-device-pairing pin-status
runuser -u oceanmail -- oceanmail-device-pairing clear-pin
```

It is 6 to 12 digits, and not one digit repeated or a run such as `123456`.
There is one for the Station. Until it is set, a device can do none of the
risky actions; the console always can.

**Sending it.** In the header `X-OceanMail-Admin-PIN`, on the request that
makes the change. No earlier call unlocks a later one.

| Risky action | Route |
| --- | --- |
| Change a pairing's permissions | `PUT /api/v1/devices/{id}/permissions` |
| Make a new administrator | `POST /api/v1/devices/{id}/approve` when `permissions` names `station_admin` |
| Remove a person, or take it back | `PUT` and `DELETE /api/v1/accounts/{account_id}/departure`, `POST /api/v1/accounts/{account_id}/departure/restore` |
| Change how long a departed person's mail is kept | `PUT /api/v1/accounts/departure-policy` |

The drive unlock setting has no route yet; its route needs the PIN too. An
account holder's own departure routes ask for the mail password instead, as
before. **Revoking a device needs no PIN**, so a lost phone can be shut out
at once, even while wrong PINs sent from it have locked the PIN. Other
`station_admin` routes (codes, other approvals, refusals, sender grants,
lists) need none either.

**Answers.** `station_admin` is checked first, so a device without it gets
`403 forbidden` and uses up no guess.

| Answer | Meaning |
| --- | --- |
| `403 pin_required` | The request has no PIN, or the Station has none set |
| `403 pin_rejected` | Wrong PIN. `retry_after_seconds` is the wait it started, or 0 |
| `429 pin_locked` | A wait is running; the PIN was not looked at. `retry_after_seconds` is what is left |

**Guessing.** Wrong PINs are counted for the whole Station, in its database:
a second device or a restart gives no more guesses. The fifth wrong PIN in a
row starts a wait of 1 minute, and each further one doubles it, up to 1 hour.
A right PIN clears the count, and so does `set-pin`. So someone with an
administrator's device can lock the PIN for every device, but not for the
console: revoke that device and set the PIN again.

**Storage.** A salted PBKDF2-HMAC-SHA256 hash (600,000 rounds), the count and
the wait. A PIN is short: whoever copies the database can find it by trying
them all, and the hash only slows that down. Each wrong PIN is an
`admin_pin_rejected` row in `device_events` with the device that sent it, and
`admin_pin_set` and `admin_pin_cleared` record the console's changes. The PIN
itself is in none of them.

Laboratory runtime credentials (loopback, lab mode only) are not paired
devices and are not asked for the PIN.

## What an approved pairing gets (ADR-013 owner amendment D, station #770)

| | Ticked by default at approval | Only if the admin ticks it |
| --- | --- | --- |
| Mail | `personal_mail`: the details and approve-before-transit routes of the accounts signed in on the device | Sending as the vessel or a role address: a grant to the person's account, not the device (below) |
| Dashboard | `own_dashboard`: those accounts' own queue, own budget and own Sent evidence | `station_status_read`, `outbound_evidence_read` |
| Administration | none | `station_admin` |

- A device's account grant (below) counts only while its pairing has the
  permission that grant's permission needs: `context_read`, `available_read`,
  `retrieval_plan_read` and `retrieval_plan_write` need `personal_mail`;
  `sent_evidence_read` and `accounting_read` need `own_dashboard`. The admin
  can untick either at approval, or remove it later with
  `PUT /api/v1/devices/{id}/permissions`; the next request is refused. This
  applies to paired devices only, not to laboratory runtime credentials.
- Own dashboard: `GET /api/v1/accounts/{account_id}/dashboard`
  ([STATION_STATUS_API.md](STATION_STATUS_API.md)). It shows that account
  only. The budget is `unknown`: this Station keeps none per account yet.
- Sending as another address: `GET` and `PUT /api/v1/accounts/{account_id}/senders`
  `{"senders": [{"kind": "vessel" | "role", "address": "..."}]}`, `station_admin`
  only. `PUT` replaces the account's list (`[]` takes them all away, at most
  32). The submission policy service checks it in Postfix's sender
  restrictions (`policy_context=oceanmail-sender`) and answers `OK` for a
  granted sender, whichever device the mail comes from. Anything else falls
  to `reject_sender_login_mismatch`, also while the Station service is down.
  A kind this Station does not know is refused by the API and grants nothing
  if stored: a new kind of traffic needs its own grant.
  A grant never names a Station account's own address (station #804). In the
  Station's mail domain (`mail_domain` in `station.conf`), an address whose
  local part without its `+tag` is an account login belongs to that login,
  which `reject_sender_login_mismatch` already lets send as it. The API
  refuses such a grant with `400 invalid_senders`, the account's own address
  included (it needs none), and a stored one grants nothing at submission.
  An account is a system account (Dovecot's passdb through PAM, the default,
  looked up as written and in lower case) or a login the Station database
  names: a device's account grant, a departure, a sender grant or a
  recorded submission. Without a `mail_domain` no address can be told from
  an account's, so sender grants are off: `PUT` with any grant answers
  `503 no_mail_domain` (`[]` still takes grants away), a stored grant
  grants nothing, and the Station says so in its start-up log.
- Devices approved before station #770 got their mail and views from their
  account grants alone. They get `personal_mail` and `own_dashboard` once,
  when the database is opened, so nothing they had is lost.

## Confirming the right device paired

`GET /api/v1/devices` and `oceanmail-device-pairing list` return the same
fields for each device, so an admin on a paired device can check a pairing
without the Station console:

- `key_fingerprint`: the SHA-256 of the raw 32-byte Ed25519 public key,
  lowercase hex, in 16 groups of four separated by spaces, for example
  `6668 7aad f862 bd77 6c8f c18b 8e9f 8e20 0897 1485 6ee2 33b3 902a 591d 0d5f 2925`.
  The admin compares it with the fingerprint of the key the device holds. A
  stored key that does not parse is listed with `"key_fingerprint": null`.
- `pairing`: `source`, `peer` and `code_created_by` from the device's
  `device_paired` record (below), or `null` for a device paired before that
  record existed (station #141).
- `permissions`: `null` when the stored permissions do not parse. Such a
  device is listed so the admin can see and revoke it, but it stays unusable:
  it gets no challenge or token.

A completed pairing writes one `device_paired` row to `device_events`, in the
same transaction as the device row, with this JSON in `detail`:

| Field | Meaning |
| --- | --- |
| `key_fingerprint` | The paired key's fingerprint, in the format above. |
| `method` | `spake2` for the exchange, `browser_code` for the browser page's route (station #782). A `device_pair_resumed` row records it too. |
| `source` | The listener that took the request: `loopback` (plain HTTP, `OCEANMAIL_BIND`) or `lan_tls` (`OCEANMAIL_LAN_TLS_BIND`). `in_process` only for a caller inside the Station process with no listener (unit tests). |
| `peer` | The requesting peer's IP address; an IPv4-mapped IPv6 address is stored in IPv4 form. `null` for `in_process`. |
| `code_created_by` | Who created the code: `station-console` for the console tool, `station-display` for the Station's display, otherwise the admin principal that called `POST /api/v1/devices/pairings`. |

Each listener tags its own requests, so `source` comes from the listener
and not from the peer address: a client on the Station host that reaches the
TLS listener is recorded as `lan_tls` with peer `127.0.0.1`. The pair route
refuses a request that carries no listener tag or peer address (HTTP 500)
rather than record it as `in_process`. The peer address is canonicalised
once, so per-peer lockout and the record use the same form. The record says
where the request came from; it does not prove who was holding the device.

## Rules

- Every request re-reads the device row: revocation or a permission change
  takes effect on the next request, including changes made by the console
  tool while the daemon runs.
- Wrong, used and expired codes all return the same `403 pairing_rejected`,
  and so does every refusal of the exchange. Ten failed attempts from one
  peer within ten minutes lock that peer out for the rest of the window, and
  a hundred from all peers invalidate every pending code.
- Weak or duplicate public keys and control characters in labels are refused.
  A label is at most 64 bytes and is plain text: every page shows it as
  text, never as markup.
- Tokens do not survive a Station restart; devices re-prove possession.
- Stored permissions that no longer parse make the device unusable (fail
  closed).
- Every pairing, permission change and revocation is written to
  `device_events` with the acting principal, and so is each step of the
  approval: `pairing_code_cancelled`, `device_access_requested`,
  `device_approved`, `device_refused`, `device_pairing_withdrawn` and
  `device_waiting_expired`.
- Devices paired before station #769 count as approved when the database is
  first opened by this version.
- Lab bearer credentials (`OCEANMAIL_LAB_AUTH_FILE`) keep working alongside
  device tokens on loopback, in lab mode (`OCEANMAIL_LAB_MODE=1`) only.

## Storage

Station SQLite holds device public keys, labels, permissions, the SPAKE2
scalar `w` of each live code, and audit events: no private key, token or
plaintext code. A code's `w`, like a hash, is short enough to brute-force
offline, but it is kept only for the code's 5 minutes, and codes are single
use. Codes from before station #782 had only a hash; opening the database
with this version ends them and drops the hash. A waiting device's request is stored as data; it grants nothing.

## Validation

STATIC / UNIT: `cargo test --locked` (`devices::tests`): code format,
single-use and expiry, same-code same-key resume, failure lockout, weak/duplicate keys, wrong key, wrong
station, consumed and expired challenges, token expiry, immediate revocation
and permission change, corrupt permissions fail closed, key fingerprint
format, fingerprint and source stored in the `device_paired` event (IPv4 and
IPv6 peers, both listeners), admin list with fingerprint, pairing record,
pre-#141 devices and unparseable permissions, one lockout for an
IPv4-mapped and a plain IPv4 peer; station #769: a code's status shows the
paired device's name, cancel, the cap on pending codes and the tunable
lifetimes, a waiting device's request and the admin's own permissions on
approval, refuse and withdraw remove the pairing, a device past its waiting
time can neither log in nor be approved, the cap on waiting devices keeps the
code usable, devices from before #769 stay approved. Station #782
(`pairing_pake::tests`, `devices::exchange_tests`): the four contract
vectors, both sides, every intermediate value; the seven refused points;
HMAC and HKDF against RFC 4231 and RFC 5869; pairing and resuming by the
exchange; a relay through a fake Station (another CA), a wrong code and a
second `cA` fail and count, and the code still pairs the right device after;
unknown slots and refused points count; a locked-out peer can only resume;
unique slots, the cap on open exchanges, an exchange ending with its code,
`w` deleted on cancel and expiry, and codes from before #782 ended.

INTEGRATION: `cargo test --locked --test lan_tls` pairs by the exchange over
the TLS listener, binding the CA the client checked, and finds the old route
gone. `cargo test --locked --test device_pairing` runs the real Station
and console binaries over loopback HTTP: console-bootstrapped and approved
admin pairs a crew device, which waits with no permissions and reaches only
its own request, asks, is approved with status read only, then has access; the
Station display makes codes without sign-in, shows the device's name, cancels
a code; a waiting device withdraws; console revocation
without restart, no token in SQLite/WAL, tokens lost on restart while the
device stays paired.

Station #876 (`admin_pin::tests`, `tests/device_pairing.rs`,
`tests/lan_tls.rs`): each risky route with no PIN set, without the PIN, with a
wrong one, from a device without `station_admin` and from a revoked one
changes nothing; the right PIN serves one request only; the waits, their cap,
a clock set back, and simultaneous guesses; two devices share one count; the
console resets and clears it; no PIN in the database or the audit record.

LIVE / PRODUCT: none. The LAN listener is the optional TLS listener below; no
Desktop or mobile client yet (the SW-01 web pairing screen is tested in CI and
a local browser only).

## TLS LAN listener (ADR-013 §1, slice 2)

Off unless configured. Bad configuration fails startup; there is no
plain-HTTP fallback.

| Variable | Meaning |
| --- | --- |
| `OCEANMAIL_LAN_TLS_BIND` | `IP:port` for the TLS listener on the Station's vessel-network address, e.g. `192.168.4.1:8443`. Do not use `0.0.0.0`: in gateway mode (Starlink, marina Wi-Fi) it would also listen on the WAN side. |
| `OCEANMAIL_TLS_SANS` | Required with the bind: comma-separated DNS names and IP addresses devices use to reach the Station (e.g. `oceanmail-station.local,192.168.4.1`). With a name-constrained CA (below) each entry must lie inside the CA's names. |
| `OCEANMAIL_STATION_DOMAIN` | Optional; default `oceangrid.fyi`. The zone of the Station's own DNS name, `<station name>.<domain>` (ADR-017), which a new CA permits. |
| `OCEANMAIL_TLS_DIR` | Optional; default `tls/` beside the state database. |

- First start creates a Station CA (ECDSA P-256): `ca.key` (owner-only,
  checked on every start) and `ca.pem`. The server key and certificate are
  regenerated in memory at every start for the current names, so changing
  `OCEANMAIL_TLS_SANS` needs only a restart.
- A new CA is name-constrained (station #53, owner decision option C): its
  `permittedSubtrees` are 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16,
  127.0.0.0/8, fc00::/7, fe80::/10, ::1/128, DNS `local` and `home.arpa`,
  and the Station's own `<station name>.<domain>` with its subdomains (not
  the whole domain). So a device whose TLS library enforces name
  constraints (NSS, rustls) accepts the CA for no other host, even if
  `ca.key` is stolen. The Station name is the stored one, which is
  the name `oceanmail-station-setup` gave, so run setup before the first
  start with `OCEANMAIL_LAN_TLS_BIND`; it
  is used only when it is a single DNS label, otherwise the CA permits the
  LAN ranges, `.local` and `home.arpa` only. The DNS name is recorded in
  `ca.names` (empty for none) and fixed for the CA's life: a rename needs a
  new CA and every device must pair again (ADR-024; the rename unlock is
  not built). A `OCEANMAIL_TLS_SANS` entry outside the CA's names stops
  start-up and names the entry, since one such name in the certificate
  would make devices refuse it for all its names.
- A CA made before #53 has no `ca.names` and is not changed: it still has no
  name constraints, and the daemon says so at start. To constrain it, move
  the TLS directory aside, restart and pair every device again.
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
- The crew-device pairing screen (`/`, `/pair`, SW-01) is mounted on the TLS
  listener only. See `STATION_WEB_UI.md`.
- A crew device on the TLS listener gets no Station management, whatever it
  has been granted short of `station_admin`: the device list, new pairing
  codes, permission changes (its own included), revoke and the departure
  routes all answer 403 and change nothing. `tests/lan_tls.rs`
  `crew_device_on_lan_reaches_no_management_route` checks each one (SW-03).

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
`/etc/default/oceanmail-station`. Pairing codes come from the Station's
display, an admin device or
`runuser -u oceanmail -- oceanmail-device-pairing start`; the device then
waits until `oceanmail-device-pairing approve --device-id ID --permission P`
(`station_admin` for the first administrator device) or an admin device
approves it. The tool finds the packaged database, never creates one, and
refuses to run as a user who does not own it.
- Storage gate: `ca.key` is a Station secret at rest, protected by file
  ownership/mode only. Host-volume encryption remains a separate deployment
  requirement (`PHASE4_STORAGE_SECURITY.md`).

INTEGRATION (`cargo test --locked --test lan_tls`): pairing, login and an
authenticated status read over TLS with the pinned CA; a TLS pairing from
127.0.0.1 listed with `source: "lan_tls"`; legacy routes return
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
- Default grant: `context_read`, `sent_evidence_read`, `retrieval_plan_read`
  and `retrieval_plan_write` (the last two are the approve-before-transit
  API's, [DELIVERY_APPROVAL_API.md](DELIVERY_APPROVAL_API.md); #316); the
  request may name a subset (duplicates are ignored). An IMAP `NO` carrying `[UNAVAILABLE]`,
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
- `sent_evidence_read` reads the account's own Sent evidence:
  `GET /api/v1/accounts/{account_id}/sent`,
  `/accounts/{account_id}/messages/{observation_id}/evidence` and
  `/accounts/{account_id}/messages/evidence?message_id=`
  ([STATION_STATUS_API.md](STATION_STATUS_API.md#per-account-sent-evidence-adr-013-5)).
  A message is the account's only when Postfix recorded its SMTP AUTH login
  (slice 3b).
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

## Account departure (ADR-015 §5)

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
  stay until purge (station #138, below); the device no longer sees them in
  `GET /api/v1/devices/self/accounts`, and adding a grant for a departed
  account answers 409 `account_departed` after the credential check.
- **From the departure time no new mail is taken aboard for the account**
  (owner ruling Q75, station #725), until a restore. Mail already in the
  mailbox stays for the grace, and mail it queued before the departure keeps
  draining. Two ways in are checked:
  - Mail from another Station or the Server, received by `oceanmail-ocp
    station` with `--state-db` (the Station database): the account's
    recipient is left out of the hand-off to Postfix and recorded as
    `recipients_dropped` with reason `account has left this Station`; the
    item's other recipients still get it, and an item for that account
    alone is set aside. Relay mail for other Stations is not checked. If the
    departures can't be read, the item waits and is handed over on a later
    pass, never dropped or recorded as delivered. See `docs/OCP_RUST.md`.
  - Mail from someone on this Station (SMTP submission): the recipient is
    refused at `RCPT` with a text that says the person has left this
    Station, and the message's other recipients are not affected. See
    `docs/STATION_STATUS_API.md`. The ruling is that this mail goes to the
    person's Server mailbox by way of the Wharf copy, which the Station
    can't send yet. The refusal is a stopgap so the sender knows, and the
    work that adds the Wharf copy must remove it.
  The Station does not yet send the departure notice to the Wharf
  (`docs/STATION_WHARF_CONTRACT.md` section 4), so the Server keeps queueing
  mail for the account; these checks are the only guard.
- A departure can be changed or cancelled only before it passes (ADR-015 §5).
  After that both answer 409 `departure_passed`, and the account is brought
  back with a restore instead (below).
- `departure_at_unix` before the Station's current time answers 400
  `departure_in_past`; the current second is accepted and ends access at
  once. More than 3650 days ahead answers 400 `invalid_request`.
- Grace: 7 days unless the Station default was changed (owner ruling Q75,
  station #725; it was 30). For those 7 days the Station holds the mail it
  already has, so the leave can be reversed with a restore. A new departure
  without `grace_days` takes the Station default at that moment; a change
  without it keeps the account's grace. Range 0 to 365 days. The Station
  default itself is 7 to 365 days.
- Grace below 7 days answers 409 `short_grace_needs_holder_confirmation`
  unless the account holder has confirmed it. The confirmation is stored
  with the departure (`short_grace_confirmed`) and is dropped when the
  departure is cancelled. The holder confirms it with the holder routes
  below.
- The admin gains nothing on the account: no grant is created and nothing of
  the account's mail is read. The route does not check that the account
  exists, so it does not reveal which accounts do.
- Every set, change, cancel and default-grace change is written to
  `device_events` with the acting principal (`account_departure_set`,
  `account_departure_changed`, `account_departure_cancelled`,
  `departure_default_grace_changed`).
- Not in this slice: refusing new outbound mail after departure (#140),
  and the departure notice to the Server (Server frozen). Purge at
  `grace_ends_at_unix` and the pre-purge warning are below.

### Purge at the end of grace (station #138)

ADR-015 §5 "Purge". At `grace_ends_at_unix` the Station daemon removes the
account's grants, which are its device-to-account links, on every device,
and keeps one purge record. It checks when it starts and then every
`OCEANMAIL_PURGE_CHECK_SECONDS` (default 3600, a positive whole number).
No admin action starts or reads anything.

- **Stages**, each its own SQLite transaction: `started` (the purge record
  is written), `grants_removed`, and `purged` (any grant added since is
  removed too, and the record gets its purge time). A purge cut short at any
  point is found again at the next check and resumes at the stage after the
  last one committed. Once a departure's record says `purged`, nothing more
  is done for it. A record whose stage the Station does not know stops that
  purge with an error rather than guess.
- **Purge record**, table `account_purges`, one row per account and
  departure: `account_id`, `departure_at_unix`, `grace_days`,
  `started_at_unix`, `purged_at_unix`, `stage`, `grants_removed`. No
  content and no credential. `device_events` gets `account_purge_started`,
  one `account_grant_removed` per device (actor `purge`), and
  `account_purged` with the same counts.
- **After purge** the account's former devices get the same 403
  `forbidden` as for an account the Station never knew. The departure row
  stays as the account's tombstone: the admin `GET .../departure` still
  shows it (`departed: true`), new mail from the account is still refused at
  submission, and the holder's mail credential, which this slice does not
  remove, still makes no new grant (409 `account_departed`). Nothing brings a
  purged account back yet.
- **Not in this slice:** the account's working copy and content keys
  (encryption-at-rest gate, #12), and so the unsynced-item count the ADR
  asks the record to hold; relay copies, the Server copy, and stripping the
  account binding from transport evidence.

### Pre-purge warning (station #139)

ADR-015 owner answer 2: warn from 7 days before purge. An account is listed
from 7 days before its purge time (`grace_ends_at_unix`) until its purge
has finished, soonest purge first. A purge that is due but has not finished
yet stays listed; a finished one is not, although its departure row stays.

| Route | Who | Lists |
| --- | --- | --- |
| `GET /api/v1/accounts/purge-warnings` | `station_admin` (as the departure routes) | Every such account. |
| `GET /api/v1/devices/self/purge-warnings` | Any paired device, acting for itself | Only accounts this device holds a grant for. |

Answer: `{"warning_days": 7, "accounts": [...]}`. Each account has
`account_id`, `departure_at_unix`, `grace_days`, `purge_at_unix`, `departed`
and `unsynced_items`.

- `unsynced_items` is always `"unknown"`: there is no sync model yet, so the
  Station can't tell what a device hasn't synced. It is never 0 by default.
- The device route reads the device's grant rows directly. After departure
  those grants authorize nothing else, but they still show which accounts
  were this device's. That is when the warning matters. A device whose grant
  was removed no longer sees the account. A device route shows only
  departure and purge times, never mail or other devices.
- Nothing is pushed: a device or Desktop reads the list when it checks in.
- A restore (station #173, below) removes the departure, so the account
  leaves the list at once.

### Restoring a departed account before purge (station #173)

Owner answer Q21 (2026-12-09): the account holder, with their mail
credential, and the admin may restore access any time before purge, and
every restore is logged in `device_events`.

| Route | Who | Effect |
| --- | --- | --- |
| `POST /api/v1/accounts/{account}/departure/restore` | `station_admin`, as for the other departure routes | `{"account_id", "restored": true}` |
| `POST /api/v1/devices/self/accounts/{account}/departure/restore` `{"password"}` | a paired device with the account's own mail password | `{"account_id", "restored": true}` |

- A restore removes the departure. The account's grants were never removed
  before purge, so every device that held one is authorized again at once,
  with the same token, and new mail for the account is delivered again
  (station #725). Mail left out or refused while it was away is not
  brought back. Nothing else changes, and no grant is created.
- The holder route asks for the mail credential, not a grant: after the
  departure the account's grants authorize nothing, and the credential is
  the authority (ADR-013 §4). Any paired device with the password may
  restore. A device that held no grant still needs to add one for its own
  access. A wrong password answers 403 `account_credential_rejected`, with
  the same per-device lockout as the other holder routes. No mail store
  configured answers 503 `account_verification_not_configured`.
- 404 `no_departure` when none is set. 409 `departure_not_passed` before the
  departure time: cancel it instead. 409 `purge_due` from
  `grace_ends_at_unix` on, when the purge is due or done (#138), and also
  as soon as a purge has started, whatever the request's clock says.
- `device_events` records `account_departure_restored` with the actor (the
  admin's principal, or `account_holder:` and the device's principal) and
  the departure it undid.

### The account holder's own departure (station #137)

ADR-015 §5: "The user can also set their own". The account holder sets,
changes or cancels their own departure, and agrees to a grace under 7 days.
Every route needs a device that holds the account's own grant with
`context_read` (the default grant has it; a grant comes only from the
account's own credential, ADR-013 §4). `station_admin` gives no access to
these routes. A change also needs the account's mail password in the body,
checked against the Station's mail store as for the other holder routes,
with the same per-device lockout: a departure ends every grant of the
account, so a read grant on a lost or shared device is not enough.

| Route | Effect |
| --- | --- |
| `GET /api/v1/devices/self/accounts/{account}/departure` | `{"account_id", "departure": null}` or the record above. The grant alone. |
| `PUT /api/v1/devices/self/accounts/{account}/departure` `{"password", "departure_at_unix": N, "grace_days": N}` | Set or change, as the admin route. A `grace_days` under 7 is the holder's own confirmation: it is accepted and recorded (`short_grace_confirmed: true`). |
| `POST /api/v1/devices/self/accounts/{account}/departure/cancel` `{"password"}` | Cancel: `{"account_id", "cancelled": true}` (`false` if none was set). |
| `POST /api/v1/devices/self/accounts/{account}/departure/confirm-short-grace` `{"password"}` | Agree to a grace under 7 days for the departure set now (for example by an admin), who can then shorten it. Answers the record, or 404 `no_departure` when none is set. |

- Any principal without the account's grant (another account's holder, a
  device with Station permissions only, an admin) gets the same 403
  `forbidden` as for an account that does not exist or a malformed account
  name, whatever password it sends. The grant check comes before the
  password check and before anything is read.
- With the grant, a wrong password answers 403
  `account_credential_rejected` and changes nothing; after 5 failures in
  10 minutes the device gets 429 `too_many_failures`. No mail store
  configured answers 503 `account_verification_not_configured`.
- The other answers are the admin route's: 400 `departure_in_past` or
  `invalid_request`, and the same bounds.
- At the departure time the account's grants authorize nothing, the
  holder's included, so the holder can no longer read, change or cancel
  the departure (403). Only an admin sees it then.
- `device_events` records each change with the actor
  `account_holder:` followed by the device's principal, and
  `account_short_grace_confirmed` when the holder agrees to a short grace.

Storage: `account_departures` (one row per account) and
`account_departure_policy` (one row) in the Station SQLite database.

STATIC / UNIT (`cargo test --locked --lib account_grants`), with an injected
clock: set, change, cancel and expiry at the exact second; time and grace
bounds; configurable Station default; the short-grace flag; 401/403 for
non-admins on every departure route; the token-to-grants request path one
second either side of departure. Holder routes (#137): set, change, cancel,
short grace with the date and for an admin's date, fixed at the departure
time; the same 403 for no grant, another account's grant, a grant without
`context_read`, an admin, an unknown and a malformed account; a wrong
password changes nothing and counts toward the lockout.
INTEGRATION: `tests/lan_tls.rs` checks that the holder routes are served
and answer 403 to a crew device and an admin without the account's grant;
the existing `device_pairing` tests still pass against a real Station
process.
LIVE / PRODUCT: none.
