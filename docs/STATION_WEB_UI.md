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
| Dashboard (`/#dashboard`, the landing view) | Four tiles (Station, Radio, Outbound queue, Grid), each a link to the detail view behind it, and a "Needs attention" list | same as Overview, plus `/api/v1/status/summary` |
| Details (`/#overview`) | Station, Radio, OCP link (with today's airtime and, when opened, the last 7 days), Outbound mail, Queue observer, Storage security, Later screens | `/api/v1/health`, `/station`, `/link`, `/queues/outbound`, `/queues/outbound/history`, `/queues/outbound/observer`, `/security/storage`; `/link/airtime?days=7` only when the table is opened |
| Watch (`/#watch`) | Compact, large-type status: Station up, radio, queued count, oldest queued, observer, last custody given | same |
| Radio (`/#radio`) | The radio observer in full (State, rigctld address, frequency, mode, passband, PTT, reading age, last successful poll, last attempt, poll interval, failures in a row, last error, Hamlib command errors), Mercury modem (TNC) as NOT YET, and Radio controls (none) | `/api/v1/link` |
| Status (`/#status`) | One panel per status-bar indicator: what it means, its source, state and age | `/api/v1/status/summary` |

### Landing dashboard

The page opens on the dashboard: only the key items, with drill-down into
the detail views (owner feedback 2026-12-11 17:43Z). Each tile is one link:
Station and Outbound queue open Details, Radio opens the Radio view, and
Grid opens Status. Tiles
carry the same REAL / EMPTY / NOT YET / UNAVAILABLE marks and the same
wording as the detail views, so the Grid tile reads `last custody record
HH:MMZ` with "Not proof of contact". **Needs attention** lists what the same
reads flag: a route that did not answer, a failing or stale queue observer,
a radio poll error or a stopped radio observer, OCP link warnings, storage that is not production-ready
and any status indicator in the `failing` or `stale` state, each linking to
where to look.
An empty list means only that these checks found nothing.

### Radio view (station #323)

`/#radio` shows the read-only rigctld observer from `/api/v1/link`, the
same read as the other views, so it needs `station_status_read` and adds no
route. Its values are one `<dl>` named "Radio readings". "Radio not
configured" (no `OCEANMAIL_RIGCTLD_ADDR`), "Waiting for first radio poll"
and "Radio not answering" are said in words, with "—" for every reading
the Station does not have; after a failed poll the kept reading is STALE
with its age, as on the other views. The Mercury modem (TNC) panel is NOT
YET and lists the link route's own `mercury_modem_state` gap: Station has
no read path to the modem. The Radio controls panel says there are none.
The page never keys, tunes or sets the radio (the Station sends Hamlib
`get_*` commands only), and Phase 5 control needs owner authorization.

A polite live region (`#radio-live`, visible to screen readers only, and
only while the Radio view is shown) says the radio state and, while it is
current, frequency, mode and PTT. It holds no ages, so a refresh alone
announces nothing; a change of state, frequency, mode or PTT does
(A11Y-06). Matrix rows: UI-61, UI-03, UI-70, A11Y-06; ADR-017. If Q13
places the Radio section elsewhere, the view moves.

### Airtime today (station #740)

The OCP link panel on Details has an "Airtime today (UTC)" row, from the
`airtime` field of `/api/v1/link` (#681). It reads, for example,
`placed 2m 5s, answered 0m 59s`: the time this Station's placed calls and
answered sessions used today, in whole seconds. When the link keeps no
state database (`airtime` is `null`) it reads "not metered (the link has no
state database here)", never 0. When the ledger can't be read
(`airtime_error` is set) it reads "unknown", and the panel shows the
route's error text below the list. Every value is set as text, never as
HTML. Test: `the_link_panel_shows_todays_airtime` in `src/web_ui.rs` runs
the panel in Node for each case.

### Last 7 days of airtime (station #761)

Below today's row, the OCP link panel has a "Last 7 days (UTC)" table,
closed by default. Opening it reads `/api/v1/link/airtime?days=7` (#750)
once per signed-in session; the panel says "Loading…" until the answer
comes, and later refreshes keep showing that answer (sign out and in again
for a new read). It needs no permission beyond the link panel's
(`station_status_read`). The table has one row per UTC day, newest first:
the date, then the placed and answered time as "Xm Ys", as in today's row.
With no ledger (`airtime` is `null`) it reads "not metered (the link has no
state database here)"; when the ledger can't be read (`airtime_error`) it
reads "unknown: the airtime ledger could not be read"; when the read itself
fails it reads "Could not read the last 7 days (HTTP N)." It never shows an
error string from the Station. Every value is set as text. Test:
`the_link_panel_shows_the_last_seven_days_of_airtime` in `src/web_ui.rs`.

### Watch mode and navigation collapse (SW-17)

Watch (`/#watch`) and the collapsed navigation are separate settings.
Entering or leaving Watch never collapses or expands the navigation, and
collapsing or expanding the navigation never leaves Watch. Both are kept
for the browser tab: reopening the page without a `#view` in this tab
returns to Watch if that is where it was left, with the navigation as it
was; any other view opens the dashboard as usual, and a `#view` in the URL
always wins. Like the token, the theme and the collapse, they use session
storage, so they do not survive closing the tab; whether UI preferences may
persist longer (local storage, never the token) is an open question.

### Languages and right-to-left layout (SW-20)

Every string the page shows is in one message catalogue,
`src/web_ui/messages.js`: `MESSAGES` lists them in English, and `LOCALES`
holds each language's name, direction and translations, keyed by the
English text (`{0}`, `{1}` mark the values a translation may move). A
message a language lacks shows in English. Station data (notes, warnings,
evidence states, routes) is never translated. Tests keep the catalogue
equal to the strings `app.js` and `index.html` use, and check that each
translation keeps its placeholders.

The language is the first of the browser's languages the catalogue has
(`navigator.languages`), else English. The **Language** menu in the header
changes it for this page only: nothing is stored, and a reload goes back to
the browser's choice (whether preferences may use local storage is still
open, Q15).

English is the only language so far. The menu also offers **Right-to-left
test**, a pseudo-locale that sets `dir="rtl"` and shows each string
reversed for display, so a string that skips the catalogue stands out. It
is never picked automatically. The style sheet uses logical properties only
(inline start and end, never left or right), so the whole layout mirrors:
the navigation moves to the right and its arrows turn round. In a
right-to-left language each value inside a message (a time, a route, a
number) is isolated so it keeps its own direction. All assets are served
as UTF-8.

### Dark and light themes (SW-18)

The page follows the device's light or dark setting (`prefers-color-scheme`)
and is dark when the device states no preference, for night watch. The
**Theme** menu in the header (Match system, Dark, Light) overrides it for
the browser tab (session storage). Both palettes keep every text colour at
WCAG AA contrast (4.5:1) on the page and panel backgrounds; a test checks
this. Brand colours wait on Q20.

### Accessibility baseline (SW-19)

One test, `page_and_views_meet_the_accessibility_baseline` in
`src/web_ui.rs`, checks the page and every view on each test run, so CI
fails on a regression. It needs no new dependency: the rules run in the
Node harness the other web UI tests use, over `index.html` and over each
view as `app.js` draws it for a good, an empty, a failing and an
unreachable Station.

- **Structure and names.** The page has a language, a title, one `h1`
  (the "OceanMail Station" name in the header), one `main` and a named
  `nav`. Ids are unique and every id reference resolves. Every link,
  button and summary has a name, every form control a label, every table a
  caption and header cells. Headings never skip a level. No positive
  `tabindex`, and only known `role` values.
- **No colour-only state.** Every element coloured by its state (dashboard
  tile, Watch cell, REAL/EMPTY/NOT YET/UNAVAILABLE tag, status bar
  indicator) carries text, and the same text never appears in two states.
  The test found one case: a failing Grid read showed the same words as a
  healthy one in red. It now adds "(read failing)", as Queued adds
  "(observer failing)".
- **Progress exposes numbers.** Any progress bar or meter must carry a
  numeric value and show digits. There are none yet; the rule guards the
  transfer screens to come.
- **Contrast** in both themes is `both_themes_keep_text_contrast` (SW-18).
  The SW-19 test also refuses any `opacity` other than 0 or 1 in the style
  sheet: the offline view dimmed the last values to 60 %, below AA. Those
  values now keep full contrast, with dashed borders and the banner marking
  them as stale.

The rule set covers the WCAG 2.2 A/AA checks that apply to this page; it
is not a full audit. axe-core 4 run in Chromium against a mock Station
(every view, both themes, nav open and collapsed, signed in and out)
reported no WCAG A/AA violations on this version.

### Offline and unreachable (SW-15)

When the Station does not answer at all (the health read gets no
response within 8 s, including when the browser has no network or the
Station hangs), or it answers its health check but none of the status
reads arrive (the banner says which), the page keeps the
last values it read and marks them offline: a banner says since when the
Station has not answered and that the values are **as of** the last
successful read (`HH:MMZ`, UTC), the views' panels, tiles and cells get
dashed borders (at full contrast, SW-19), the status bar's border turns
dashed and its accessible name starts "Offline. Last known status as
of HH:MMZ". The views are redrawn once with the health read failed, so the
Station tile and the watch view say "Not answering" / "DOWN"; relative ages
stay relative to that last read. Nothing is shown as live while offline.
A route that answers with an error is not "offline": its panel says
UNAVAILABLE as before. As soon as the Station answers again the mark
clears, even if it then refuses the token and shows the sign-in form, and
the views refresh in place.

### Background refresh keeps your place (SW-13)

The views refresh every 10 s (and on **Refresh**) in place. Keyboard focus
returns to the same tile, link or section after each refresh, even when its
text changes (a failure count going up); open sections such as "Not
available yet" stay open; scrolled panels keep their offset; and the page
does not scroll. If the focused item is gone after a refresh (an attention
item that cleared), focus moves to the view itself, never to the top of the
page. A view whose drawing fails says so in that view; the other views and
the status bar still refresh. Esc hides a collapsed-navigation tooltip
whether it came from keyboard focus or from hovering.

### Collapsible left navigation (SW-16)

The views are listed in a left navigation. Expanded, each entry shows an
icon and its label. The **Menu** button at the top of the
navigation narrows it to an icon rail (its arrow shows which way it will
move); in that state each label shows as a tooltip on hover or keyboard
focus, Esc dismisses the tooltip, and the label stays the link's accessible
name. On touch screens (no hover) the rail keeps a small label under each
icon instead. The toggle is a native button with a fixed name and
`aria-expanded`, so Enter and Space work and screen readers hear its state
once. The choice lasts for the browser tab
(session storage, like the token). On narrow screens the navigation is a
row of icon-and-label links above the content, and the toggle is hidden.
Watch mode does not change the navigation; see the SW-17 section for how
the two are kept.

### Persistent status bar (station #322)

Every view shows the status bar in the header: **Internet**, **Radio**,
**Grid** (`last custody record HH:MMZ`, or `not reported` with no record,
plus `(read failing)` when that indicator fails; never "last contact": a
custody record is not proof of contact) and
**Queued**. Its accessible name carries the same live values, and it reads
"Status not available" when the summary read fails. The bar is one
link, so it is keyboard-focusable, and it opens `#status`. It reads
`GET /api/v1/status/summary` (`station_status_read`, loopback only). Each
indicator has a `state`: `observed`, `no_record`, `not_configured`,
`failing`, `stale` or `not_yet`. There is no "connected" state.

| Indicator | Source | Notes |
|---|---|---|
| Internet | none | No reachability observer exists. The Station contacts no outside host; the bar shows NOT YET. |
| Radio | read-only rigctld observer | Frequency, mode and PTT at the last poll. `not_configured` without `OCEANMAIL_RIGCTLD_ADDR`. After a failed poll the views show the kept reading as STALE with its age (below). So do they when the observer has stopped (`stale` on the link route: no successful poll for over three intervals and no failure recorded, station #635); the status bar then reads `READING (observer stale)`. |
| Grid | newest record in the OCP spool's `custody-received.jsonl` / `custody-given.jsonl` | A named **proxy** (`ocp_spool_latest_custody_proxy`), any custody status; shown as `last custody record HH:MMZ`, or `not reported`. Not proof of contact. Hand-off to Postfix is local and does not count. GRID/CONTROL peer observation is not implemented. |
| Queued | background Postfix queue observer | Count at the last successful poll; the route never runs `postqueue` itself. `failing` after a failed poll (`N (observer failing)`); `stale` when the observer has had no successful poll for over three poll intervals and has not reported a failure, so it may be stuck (`N (observer stale)`, station #627). The Overview's Queue observer panel and the Watch cell show the same case as STALE. |

Source: `0.1-prototype@5761fdf:docs/USER-INTERFACE-DESIGN.md`, "Persistent
network/status bar" and "Background communications UX". Out of scope here:
Grid budgets and credits, transfer progress, trusted time, location and
registry versions (later slices).

Each panel is marked **REAL** (live Station data), **STALE** (an older
reading kept after a failed poll), **EMPTY** (real source, nothing recorded
yet), **NOT YET** (no Station source yet) or **UNAVAILABLE** (the route
refused or failed). The Radio tile, panel and Watch cell show the last
reading as STALE once a rigctld poll fails, with its age, for example "Last
heard 7 min ago: 14.105 MHz USB · RX", so frequency and TX/RX are never
shown as current; the next good poll makes it REAL again (station #531). Radio and queue state are never shown as
evidence that a message was sent, delivered or read (see `AGENTS.md`,
Evidence truthfulness).

Not in this preview: gateway and relay policy, queue actions, traffic by
band and lease split, diagnostics detail and identity/users/devices screens.
Crew devices pair over the ADR-013 TLS listener with a separate page (see
"Crew-device pairing screen" below); the operator UI is not served there.
Making codes and approving devices have their own pages too (see "Pair
device on the display, and approval" below).

## Security

- The page and its assets (`/`, `/ui/app.js`, `/ui/messages.js`, `/ui/style.css`) are compiled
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

## Crew-device pairing screen (SW-01)

A separate page for crew phones, served on the ADR-013 TLS LAN listener only
(`OCEANMAIL_LAN_TLS_BIND`): `https://STATION:PORT/` redirects to `/pair`,
with assets at `/pair/app.js` and `/pair/style.css`. The loopback listener
does not serve it (404), so the page and the device key are only reached over
TLS. The phone must trust the Station CA (`ca_sha256` comes with every
pairing code) before the browser will open the page.

1. Someone makes a code: "Pair device" on the Station's display, an
   administrator's device, or `oceanmail-device-pairing start`.
2. The page checks for a secure context, IndexedDB and WebCrypto Ed25519. If
   the browser can't make a non-extractable Ed25519 key, it says so and stops;
   there is no fallback to an exportable key.
3. The crew member enters the code (`XXXXX-XXXXX`, case and dash optional) and
   a device name. The page makes the key with `extractable: false` and saves
   it in IndexedDB (`oceanmail-station-pairing`, entry `pending:<code>`, with
   the Station id and the time) **before** it sends anything. A browser that cannot
   save the key stops there and says the code was not used. Then the page
   sends the code and the raw public key to its own route
   `POST /api/v1/devices/pair/browser` (station #782: native clients prove
   the code without sending it; this page can't, see
   [DEVICE_PAIRING.md](DEVICE_PAIRING.md#the-browser-page)), and on 201
   replaces that code's pending entry with the device record (key pair,
   device id and Station id) in one transaction; another code's pending
   entry (another tab) is left alone. The key is taken or saved in one
   read-write transaction, so two tabs pairing with the same code use one
   key, and the device name saved is the one the Station answers with (a
   resumed pairing keeps its first name). A 403 drops the code's pending entry,
   and one older than the code's 5 minutes is never used again and is
   dropped at the next page load. If that save fails, the page says to press
   Pair again with the same code: the saved key is sent again, and the
   Station answers the same code and key with the same device (station #146).
   A reload with a pending key for this Station says so and fills in the
   device name. A record for another Station id is never used here, and it
   is replaced only when a new pairing finishes.
4. Sign-in follows `docs/DEVICE_PAIRING.md`: challenge, Ed25519 signature
   over the token message, token. The token is kept in the tab's
   `sessionStorage` only. **Sign out** drops it; **Forget this device** also
   deletes the key from the browser (the operator should then revoke the
   device on the Station).
   The session line says **Signed in** only when the Station confirms the
   token (`GET /api/v1/auth/context` answers 200, or 403 with "No Station
   permissions yet"). No answer, a 5xx or any other status shows "Station
   not reachable; session not confirmed." or "Station answered N; session
   not confirmed.": the token is kept, **Sign out** stays, and the mail
   account section stays locked (station #129). A 401 drops the token.
5. The page shows the key fingerprint in the format of
   `oceanmail-device-pairing list`, so the operator can confirm the right
   device paired.

Security: same CSP, `no-store`, `nosniff`, `no-referrer` and
`X-Frame-Options` as the operator UI, plus `Strict-Transport-Security`. Text
only (`textContent`), one link (to `/pair/admin`, shown only while the
Station says this session holds `station_admin`), fetches with `credentials: "omit"` and
`redirect: "error"`. The script calls only health, pair, challenge, token,
auth context and the device's own account grants (below), with GET and POST,
and DELETE for one of its own grants; it names no Station-management route
(pairing-code creation, device list/permissions/revoke, departures, loopback
diagnostics) and not the account holder's list of every device on an account.
The page grants no Station permission: a new device has none until the code
or an admin gives some.

### Mail accounts on the device (SW-02)

Once signed in, the page shows **Mail accounts on this device**. Signed
out, or with the device forgotten, the section is hidden and its list
cleared: account screens stay locked. An answer that arrives after the
session is gone (sign-out, Forget or a new sign-in while the request was in
flight) is dropped, so it can't put the old device's accounts back on
screen (station #718).

- With no grant, it says so: account screens stay locked until an account
  is added.
- To add one, the crew member enters the mail account and its password.
  Before anything is sent, the request names this device (its paired name)
  and the account, and what the grant allows: account details,
  sent-message evidence, and approving or rejecting incoming mail before it
  crosses the radio (`context_read`, `sent_evidence_read`,
  `retrieval_plan_read`, `retrieval_plan_write`; #316). The page
  sends `POST /api/v1/devices/self/accounts` once. The password field is
  cleared on submit, and the page keeps the password nowhere.
- The result names the device and the account again, and the list shows
  each grant the same way, with a **Remove** button that sends `DELETE` for
  that account only.
- Refusals get plain messages: wrong account or password (403), too many
  failures (429, 10 minutes), account has left the Station (409), and a
  Station that can't check passwords (503).

There is no operator approval step. Since the owner decision of
2026-12-08 the account's own credential is the authority
(`docs/DEVICE_PAIRING.md`), so the Station has no approval to show.
Lock and unlock detail waits on owner question Q9.

## Pair device on the display, and approval (station #784)

Two pages, one per listener. They share `style.css` and `codes.js`.

**`/pair-device`, loopback only.** For the Station's own screen; it needs no
sign-in. "Pair device" makes a code and shows it with the minutes left. Each
tap makes another code, and each has its own card with **Cancel**. Every few
seconds a card asks what became of its code and says so: the name of the
device that paired, expired, or cancelled. The page sends no `Authorization`
header, because the Station takes a loopback request without one as its
display. It can make, read and cancel codes and nothing else: it can't list
or approve devices. The LAN listener doesn't serve it (404). A reload
forgets the codes on screen; they still expire on time.

**`/pair/admin`, TLS LAN listener only.** For a device that holds
`station_admin`. It uses the session of the `/pair` page in the same tab, so
the administrator signs in there and follows **Approve devices**. Without a
session it asks the Station for nothing and points to `/pair`. It lists
every waiting device with its name, key fingerprint, where it paired from,
when it is removed, and what it asked for. The boxes ticked beforehand are the
ones the Station names in `default_permissions`, never `station_admin`; with
no defaults, none is. What the device asked for is marked, not ticked, and the
administrator decides what to give.
Ticking "Administer the Station" shows a field for the administrator PIN
(station #876), which that approval needs. The PIN goes with that one request
and is not kept; the page says when it is wrong, and how long to wait after
too many.
**Approve** with no box ticked approves the device with no Station
permission. **Refuse** removes the pairing. The page also has its own "Pair
device" button, for a Station with no screen. A device's name and request
are its own words and are written as text only.

The first administrator device is still approved on the Station console
(`oceanmail-device-pairing approve --device-id ID --permission
station_admin --permission auth_context_read`); see
`docs/DEVICE_PAIRING.md`. `/pair` learns that a device is an administrator
from `/api/v1/auth/context`, so without `auth_context_read` it shows no
link; opening `/pair/admin` in the same tab still works.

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
no HTML writes, read-only routes, status bar in the header as one focusable
link, no "connected" wording); `src/status_summary.rs` tests (no source gives
null values and `not_yet`/`not_configured`, never connected; Grid proxy uses
custody only; failures stay visible). INTEGRATION: `tests/station_lifecycle.rs`
(served on loopback without data, guard refuses cross-site and rebound
Host; `/api/v1/status/summary` needs `station_status_read` and reports
sources truthfully; pairing screen 404 on loopback), `tests/lan_tls.rs`
(operator UI not served on the LAN listener; pairing screen served there with
CSP and HSTS, `/` redirects to it). `src/pairing_ui.rs` tests: non-extractable
Ed25519 key generation, public key only exported, IndexedDB, signed-message
domain matches `devices.rs`, only pairing/sign-in routes, no management routes,
and the one link to `/pair/admin`. `src/pairing_screens/tests.rs` runs both
pages' scripts in Node (codes, approve, refuse, no session); the two
INTEGRATION tests above also check that each page is on its own listener only.
No LIVE/PRODUCT or RF evidence.
