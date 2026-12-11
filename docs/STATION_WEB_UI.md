# Station web UI (preview M0)

Status: laboratory preview. Read-only. Loopback only.

The Station serves a small built-in web UI at `/` on its loopback listener
(`OCEANMAIL_BIND`, default `http://127.0.0.1:8080/`). It is the first slice of
the owner's 2026-12-11 directive to implement the September 2026 Station UI
requirements in the Station web UI. The requirement mapping is the
traceability matrix in `OceanMail/oceanmail-project`
`docs/requirements/station-ui-traceability.md` (in progress).

## What it shows

| View | Panels | Source routes |
|---|---|---|
| Overview (`/#overview`) | Station, Radio, OCP link, Outbound mail, Queue observer, Storage security, Later screens | `/api/v1/health`, `/station`, `/link`, `/queues/outbound`, `/queues/outbound/history`, `/queues/outbound/observer`, `/security/storage` |
| Watch (`/#watch`) | Compact, large-type status: Station up, radio, queued count, oldest queued, observer, last custody given | same |

Each panel is marked **REAL** (live Station data), **EMPTY** (real source,
nothing recorded yet), **NOT YET** (no Station source yet) or **UNAVAILABLE**
(the route refused or failed). Radio and queue state are never shown as
evidence that a message was sent, delivered or read (see `AGENTS.md`,
Evidence truthfulness).

Not in this preview: gateway and relay policy, queue actions, traffic by
band and lease split, diagnostics detail, identity/users/devices screens,
and crew-device access over the ADR-013 TLS listener.

## Security

- The page and its assets (`/`, `/ui/app.js`, `/ui/style.css`) are compiled
  into the binary and served on the loopback listener only. They are not
  mounted on the TLS LAN listener.
- The page carries no Station data. It reads the JSON routes above with the
  operator's bearer token; each route keeps its own authentication and
  `station_status_read` check. Serving the page is not authorization, and
  loopback is not authorization.
- The token is kept in the tab's `sessionStorage` only, sent only to this
  Station, and dropped on **Forget token** or when the tab closes.
- Strict Content Security Policy (`default-src 'none'`; same-origin script,
  style and fetch; no inline script; `frame-ancestors 'none'`), `no-store`,
  `nosniff`, `no-referrer`. No CDN, fonts, maps or other external resources.
- All values are written as text (never as HTML), so addresses from Postfix
  cannot inject markup.
- The station #11 Host/Origin guard applies: a cross-site `Origin` or a
  non-loopback `Host` gets 403.

## Preview on a lab host (for example HAL 9000)

Requirements: Debian 13 (trixie), amd64 or arm64, systemd, no other MTA
(the package brings Postfix). Otherwise use a Debian 13 VM. Nothing here
keys a radio: radio units stay idle without `/etc/oceanmail/radio.configured`.

1. Install from the CI installer artifact (`oceanmail-station-installer-amd64`
   or `-arm64` of the Station packages workflow):

   ```sh
   sudo sh oceanmail-station-installer-VERSION-ARCH.run --yes \
       --grid-name LABSTATION --mail-domain lab.invalid
   ```

2. Create a laboratory operator token (six hours) for the service user:

   ```sh
   TOKEN=$(python3 -c 'import secrets; print(secrets.token_hex(32))')
   TMP=$(mktemp)
   python3 - "$TOKEN" > "$TMP" <<'PY'
   import json, sys, time
   print(json.dumps({"laboratory_only": True, "credentials": [{
       "token": sys.argv[1], "user_id": "lab-operator", "role": "operator",
       "permissions": ["station_status_read"], "device_id": "lab-browser",
       "device_trusted": True, "account_grants": [],
       "expires_at_unix": int(time.time()) + 6 * 3600}]}))
   PY
   sudo install -d -m 0755 /etc/oceanmail
   sudo install -o oceanmail -g oceanmail -m 0600 "$TMP" /etc/oceanmail/lab-auth.json
   rm -f "$TMP"
   printf 'OCEANMAIL_LAB_MODE=1\nOCEANMAIL_LAB_AUTH_FILE=/etc/oceanmail/lab-auth.json\n' \
       | sudo tee -a /etc/default/oceanmail-station
   sudo systemctl restart oceanmail-station
   echo "$TOKEN"
   ```

   The file must be owned by the `oceanmail` service user with mode 0600, or
   the Station refuses it at start.
   The token is a laboratory credential (station #116, #188), not a
   production one. Repeat the step for a new token when it expires.

3. On the same host, open `http://127.0.0.1:8080/` and paste the token. From
   another machine use an SSH tunnel: `ssh -L 8080:127.0.0.1:8080 HOST`.

4. To end the preview: remove the two lines from
   `/etc/default/oceanmail-station`, delete `/etc/oceanmail/lab-auth.json`
   and restart the service, or `sudo apt purge oceanmail-station-mail
   oceanmail-station-radio oceanmail-station`.

## Evidence

STATIC / UNIT: `src/web_ui.rs` tests (headers, CSP, no external resources,
no HTML writes, read-only routes). INTEGRATION: `tests/station_lifecycle.rs`
(served on loopback without data, guard refuses cross-site and rebound
Host), `tests/lan_tls.rs` (not served on the LAN listener). No LIVE/PRODUCT or
RF evidence.
