# Changelog — OceanMail Station

All notable changes to this repository. Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions: [SemVer 2.0.0](https://semver.org/) per OceanMail ADR-020 (`MAJOR.MINOR.PATCH+BUILD`; 0.x = prototype).

Rules: every PR that changes behaviour adds a line under **Unreleased** (Added / Changed / Fixed / Removed / Security). A release moves those lines under a new version heading, tags `vX.Y.Z`, publishes a GitHub Release with that section, and updates the compatibility table in `oceanmail-project` `docs/compatibility/COMPATIBILITY.md`.

## [Unreleased]

### Added

- CI: `ocp-fuzz.yml` runs a nightly fuzz of every OCP target for 1 h (also as a `long` dispatch), starting from a minimised corpus now committed in `ocp/fuzz/corpus/` (every target, `mail_item` included). A crash prints only the target, the panic message and the error kind, and uploads nothing. `ocp/fuzz/README.md` covers running and refreshing the corpus. (station #333, gate OCP-8)
- Station web UI preview (M0): a built-in, read-only page at `/` on the loopback listener with an operator overview and a compact watch view, reading the existing status routes with the operator's bearer token. Assets compiled into the binary, strict CSP, nothing loaded from outside the Station, not served on the TLS LAN listener. Runbook for a lab host in `docs/STATION_WEB_UI.md`.
- Station web UI status bar (station #322): a persistent Internet / Radio / Grid freshness / Queued bar on every view, a `#status` detail view, and `GET /api/v1/status/summary` (`station_status_read`, loopback only). Internet has no observer and shows NOT YET; Grid shows the newest OCP custody record as `last custody record HH:MMZ` (or `not reported`); nothing is reported as connected.
- Station web UI collapsible left navigation (SW-16): the views move to a left navigation with icons and labels; a native toggle button collapses it to an icon rail with labels as hover/focus tooltips (still the accessible names), state in `aria-expanded`, kept for the tab in session storage. A row above the content on narrow screens.
- Station web UI landing dashboard (owner 2026-12-11 17:43Z): the page opens on a dashboard with four drill-down tiles (Station, Radio, Outbound queue, Grid) and a "Needs attention" list from the same reads; the old Overview is now "Details". Navigation follow-ups from the #394 review: the toggle is a fixed-name "Menu" button whose arrow shows its direction (no clash with the Status icon, state announced once through `aria-expanded`), Esc dismisses the collapsed tooltips, and touch screens keep small labels on the icon rail.
- `oceanmail-ocp station` stops cleanly on SIGTERM/SIGINT: no new call starts, a running session gets `--stop-grace-s` (default 30) to finish and then ends as a link loss with its custody recorded, the TNC session is disconnected, the reason is logged and the process exits 0; a second signal exits 1 at once (station #130).
- CI: `shellcheck.yml` lints the packaging and lab shell scripts with pinned ShellCheck 0.10.0 on PRs that touch them (informational, not a required check). Existing findings fixed, or suppressed on the line with a reason; `oceanmail-station-setup` waits for #113. `oceanmail-radio-setup --disable` had its SC2086 suppression on the wrong line, now moved back to the `systemctl disable` it was written for. (station #144)
- Manual pages `oceanmail-ocp(8)` and `oceanmail-device-pairing(8)`, installed by the `oceanmail-station` package; the package smoke test now checks that every packaged page renders without groff warnings (station #148).
- `oceanmail-ocp station`: inbound spool limits per peer and in total (items and bytes) and a free-disk floor, checked before each WANT on both the answered and the pulled path. An over-limit item gets `CUSTODY 2`, is not wanted, has nothing written, and is recorded with its reason in `state/inbound-refused.jsonl`. Partial items count at their offered size, and nothing held is deleted. On by default with conservative values (`--max-peer-items 500`, `--max-peer-bytes` 64 MiB, `--max-total-items 2000`, `--max-total-bytes` 256 MiB, `--min-free-bytes` 256 MiB); `0` turns each one off. The `ocp` crate gains an optional `Inbox::admit` check for this. (#187, #124)
- `repair_store::DurableRepairs`: applies each ADR-005 delivery-repair event and saves the new state in the same transaction, returning load and save errors; restart test covers probe, back-off and re-injection (#159).
- `scheduler_store::DurableScheduler`: route backoff and Band 2 fairness state saved to the scheduler store after every change, with failed saves returned as errors (station #158). Not wired into the daemon yet (#7/#21).
- Account departure (ADR-015 §5): a `station_admin` principal sets, changes or cancels an account's departure date with `GET`/`PUT`/`DELETE /api/v1/accounts/{account}/departure`, and the Station's default grace (30 days) with `/api/v1/accounts/departure-policy`. From the departure time the account's grants authorize nothing. Grace below 7 days needs the account holder's confirmation. Purge is not implemented yet. (#136)
- `scheduling_harness`: scripted OCP session start, link drop with partial custody, and resume from the stored offset, reported as OCP custody outcomes; enqueue is idempotent so a resume never queues a duplicate payload (station #160). Simulation only, not wired into the daemon (#21).
- Device pairing: `oceanmail-device-pairing list` shows each device's `key_fingerprint` (SHA-256 of the public key, grouped hex), and the `device_paired` event records that fingerprint, where the request arrived (`loopback` or `lan_tls`, with the peer address) and who created the code. (#141)

### Removed

- UUCP mail path: `oceanmail-hermes-uucpd` package (HERMES `uucpd`/`uuport` and the temporary HERMES patch), the Rhizomatica Taylor UUCP fork build (`BUILD_UUCP`), `oceanmail-uucpd.service`, `oceanmail-uucp-poll.timer`, `rmail`, the UUCP setup in `oceanmail-station-setup`/`oceanmail-peer`, and the UUCP-to-OCP package upgrade step.
- UUCP evidence tools `oceanmail-uucp-evidence`, `oceanmail-remote-receipt-evidence`, `oceanmail-returned-receipt-evidence`; the Phase 1-4I UUCP lab scripts and images; HERMES regression CI; S0 arms C1 (UUCP) and E3 (NNCP) and the UUCP/NNCP 64-hop chain.

### Security

- Loopback diagnostic routes `/api/v1/station`, `/api/v1/queues/outbound`, `/api/v1/queues/outbound/history`, `/api/v1/queues/outbound/observer` and `/api/v1/security/storage` require a `station_status_read` credential (401 without one, 403 without the permission). `/api/v1/health` stays public. Lab and CI scripts use a per-run laboratory token (`scripts/lab-auth.sh`). (#116)
- The laboratory bearer file `OCEANMAIL_LAB_AUTH_FILE` is honoured only when `OCEANMAIL_LAB_MODE=1`. Outside lab mode (every packaged Station) a set file is ignored with a logged warning and no laboratory bearer is accepted; any other `OCEANMAIL_LAB_MODE` value fails startup. The package smoke job checks that the shipped unit and defaults leave lab mode off and that a stray file is ignored. Lab and CI scripts set `OCEANMAIL_LAB_MODE=1`. (#188)

### Changed

- `ocp/fuzz/README.md` says what a fuzz crash log can contain: never the input bytes, but the panic message, which can quote input-derived text such as a bad mail-item header (station #391).
- `ocp` OCP 0.3 under `peer_auth = prefer`: a side that lists 0.3 and holds a valid link key for the peer now refuses a session negotiated below 0.3, with `ERROR 1` naming the key file, on every band (owner-confirmed Q40, ADR-026 §4). Peers without a valid key held still fall back to an unauthenticated 0.2 session. (station #375 follow-up)
- `oceanmail-ocp station`: at OCP 0.3 the inbound admission records (`delivered/<fp>.offered`, `state/inbound-refused.jsonl`) are written only after the session authenticates, so a replayed HELLO and OFFER leaves nothing behind. Below 0.3 they are written at the end of the session as before (station #377).
- OCP mail items are xz-compressed (`OCEANMAIL-MAIL 2`: same header, message as one xz stream, preset 9|extreme, CRC64, headers kept) unless that is not smaller than `OCEANMAIL-MAIL 1`. Version 1 items still deliver; a version 2 message over 32 MiB decompressed is set aside, not delivered. New pinned dependency `liblzma` (bundled, static). No wire change, but an **upgrade order** applies: a Station from before this version sets every version 2 item aside, and its `delivered/<fp>.rejected` marker keeps it aside after an upgrade. Upgrade every Station that receives OCP mail before any Station that sends to it runs this version; there is no setting to turn compression off. Items already set aside this way are released by removing their marker after the upgrade (`docs/OCP_RUST.md`, "Upgrading to version 2"). (#111, #226)
- The Station runs on OCP only. The required check `phase4i` is now the gate of the Station packages workflow (packages plus two-Station OCP mail, amd64 and arm64).
- Status API: trail steps `uucp_job_created` and `queued_at_transport_attempt_start` are gone; `remote_mailbox_receipt_observed` and `returned_remote_receipt_observed` have no recorder; `/api/v1/link` and `/api/v1/link/attempts` report no transport recorder (OCP records are in its spool, not read yet).
- Capability `constrained_transport` is `ocp-mercury` (was `hermes-mercury`).
- `oceanmail-station-radio` no longer depends on `uucp` or `postfix`; `oceanmail-station-mail` no longer depends on `uucp`.
- OCP spool evidence: `deliver_pending` records set-aside items, failed Postfix hand-offs (once per distinct error) and hand-offs left in doubt by a crash, a `sendmail` timeout or a `sendmail` killed by a signal in `state/handoff-exceptions.jsonl` (#123). A failed set-aside marker write is logged. A `handed_to_postfix` record that cannot be written is written on a later pass (`delivered/FP.handed`), only from stored bytes that still match the fingerprint.
- **Inbound OCP mail is fail-closed by default (#134).** `oceanmail-ocp station` hands an item to Postfix only for recipients in the Station's own mail domain (`mail_domain` in `station.conf`), and sets aside an item whose envelope sender claims that domain. Relaying for other domains needs `--accept-rcpt-domains`; `--local-domains` and `--peer-senders` adjust the rest. Items that fail are set aside and recorded in `state/handoff-exceptions.jsonl`; recipients left out of a hand-off are recorded as `recipients_dropped`.

### Fixed

- `ocp` lab link keys: a Station's own key past `not_after` is now remade at start instead of being presented until every peer rejects it. The old pair is kept as `NAME.pub.expired-<date>` and `NAME.secret.expired-<date>`, and one line is logged. Lab mode only. (station #373)

## [0.2.0] — baseline, 2026-12-07 (not tagged)

Version history starts here. Earlier changes are recorded in the git log and merged pull requests.
