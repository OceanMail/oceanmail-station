# Crew-device pairing and device-key tokens (ADR-013, slice 1)

Authority: project ADR-013 (accepted 2026-12-05). This slice implements
pairing, device-key access tokens and admin device management. The TLS LAN
listener (ADR-013 §1) is the next slice; until it lands the API stays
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
  device tokens on loopback.

## Storage

Station SQLite holds device public keys, labels, permissions, code hashes and
audit events: no private key, token or plaintext code. A pairing code hash is
short enough to brute-force offline, but codes expire after 5 minutes and are
single use.

## Validation

STATIC / UNIT: `cargo test --locked` (`devices::tests`): code format,
single-use and expiry, failure lockout, weak/duplicate keys, wrong key, wrong
station, consumed and expired challenges, token expiry, immediate revocation
and permission change, corrupt permissions fail closed.

INTEGRATION: `cargo test --locked --test device_pairing` runs the real Station
and console binaries over loopback HTTP: console-bootstrapped admin pairs a
crew device, default no permissions, grant then access, console revocation
without restart, no token in SQLite/WAL, tokens lost on restart while the
device stays paired.

LIVE / PRODUCT: none. No LAN, TLS, Desktop or mobile client yet.
