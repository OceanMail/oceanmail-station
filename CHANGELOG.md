# Changelog — OceanMail Station

All notable changes to this repository. Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions: [SemVer 2.0.0](https://semver.org/) per OceanMail ADR-020 (`MAJOR.MINOR.PATCH+BUILD`; 0.x = prototype).

Rules: every PR that changes behaviour adds a line under **Unreleased** (Added / Changed / Fixed / Removed / Security). A release moves those lines under a new version heading, tags `vX.Y.Z`, publishes a GitHub Release with that section, and updates the compatibility table in `oceanmail-project` `docs/compatibility/COMPATIBILITY.md`.

## [Unreleased]

### Added

- `repair_store::DurableRepairs`: applies each ADR-005 delivery-repair event and saves the new state in the same transaction, returning load and save errors; restart test covers probe, back-off and re-injection (#159).
- `scheduler_store::DurableScheduler`: route backoff and Band 2 fairness state saved to the scheduler store after every change, with failed saves returned as errors (station #158). Not wired into the daemon yet (#7/#21).
- Account departure (ADR-015 §5): a `station_admin` principal sets, changes or cancels an account's departure date with `GET`/`PUT`/`DELETE /api/v1/accounts/{account}/departure`, and the Station's default grace (30 days) with `/api/v1/accounts/departure-policy`. From the departure time the account's grants authorize nothing. Grace below 7 days needs the account holder's confirmation. Purge is not implemented yet. (#136)
- `scheduling_harness`: scripted OCP session start, link drop with partial custody, and resume from the stored offset, reported as OCP custody outcomes; enqueue is idempotent so a resume never queues a duplicate payload (station #160). Simulation only, not wired into the daemon (#21).
- Device pairing: `oceanmail-device-pairing list` shows each device's `key_fingerprint` (SHA-256 of the public key, grouped hex), and the `device_paired` event records that fingerprint, where the request arrived (`loopback` or `lan_tls`, with the peer address) and who created the code. (#141)
- Device pairing: `GET /api/v1/devices` returns each device's `key_fingerprint` and its recorded pairing source (`pairing`: `source`, `peer`, `code_created_by`, or `null` for devices paired before #141), like the console `list`. Both list a device whose stored permissions do not parse, with `permissions: null`; it stays unusable. (#192)

### Removed

- UUCP mail path: `oceanmail-hermes-uucpd` package (HERMES `uucpd`/`uuport` and the temporary HERMES patch), the Rhizomatica Taylor UUCP fork build (`BUILD_UUCP`), `oceanmail-uucpd.service`, `oceanmail-uucp-poll.timer`, `rmail`, the UUCP setup in `oceanmail-station-setup`/`oceanmail-peer`, and the UUCP-to-OCP package upgrade step.
- UUCP evidence tools `oceanmail-uucp-evidence`, `oceanmail-remote-receipt-evidence`, `oceanmail-returned-receipt-evidence`; the Phase 1-4I UUCP lab scripts and images; HERMES regression CI; S0 arms C1 (UUCP) and E3 (NNCP) and the UUCP/NNCP 64-hop chain.

### Security

- Loopback diagnostic routes `/api/v1/station`, `/api/v1/queues/outbound`, `/api/v1/queues/outbound/history`, `/api/v1/queues/outbound/observer` and `/api/v1/security/storage` require a `station_status_read` credential (401 without one, 403 without the permission). `/api/v1/health` stays public. Lab and CI scripts use a per-run laboratory token (`scripts/lab-auth.sh`). (#116)
- The laboratory bearer file `OCEANMAIL_LAB_AUTH_FILE` is honoured only when `OCEANMAIL_LAB_MODE=1`. Outside lab mode (every packaged Station) a set file is ignored with a logged warning and no laboratory bearer is accepted; any other `OCEANMAIL_LAB_MODE` value fails startup. The package smoke job checks that the shipped unit and defaults leave lab mode off and that a stray file is ignored. Lab and CI scripts set `OCEANMAIL_LAB_MODE=1`. (#188)

### Changed

- Device pairing: the `device_paired` record's `source` now comes from the listener that took the request (each listener tags its requests), not from the peer address, so a TLS pairing from the Station host is `lan_tls`. The pair route refuses an untagged request instead of recording `in_process`, which only in-process callers (tests) use. (#192)
- OCP mail items are xz-compressed (`OCEANMAIL-MAIL 2`: same header, message as one xz stream, preset 9|extreme, CRC64, headers kept) unless that is not smaller than `OCEANMAIL-MAIL 1`. Version 1 items still deliver; a version 2 message over 32 MiB decompressed is set aside, not delivered. New pinned dependency `liblzma` (bundled, static). No wire change. (#111)
- The Station runs on OCP only. The required check `phase4i` is now the gate of the Station packages workflow (packages plus two-Station OCP mail, amd64 and arm64).
- Status API: trail steps `uucp_job_created` and `queued_at_transport_attempt_start` are gone; `remote_mailbox_receipt_observed` and `returned_remote_receipt_observed` have no recorder; `/api/v1/link` and `/api/v1/link/attempts` report no transport recorder (OCP records are in its spool, not read yet).
- Capability `constrained_transport` is `ocp-mercury` (was `hermes-mercury`).
- `oceanmail-station-radio` no longer depends on `uucp` or `postfix`; `oceanmail-station-mail` no longer depends on `uucp`.
- OCP spool evidence: `deliver_pending` records set-aside items, failed Postfix hand-offs (once per distinct error) and hand-offs left in doubt by a crash, a `sendmail` timeout or a `sendmail` killed by a signal in `state/handoff-exceptions.jsonl` (#123). A failed set-aside marker write is logged. A `handed_to_postfix` record that cannot be written is written on a later pass (`delivered/FP.handed`), only from stored bytes that still match the fingerprint.
- **Inbound OCP mail is fail-closed by default (#134).** `oceanmail-ocp station` hands an item to Postfix only for recipients in the Station's own mail domain (`mail_domain` in `station.conf`), and sets aside an item whose envelope sender claims that domain. Relaying for other domains needs `--accept-rcpt-domains`; `--local-domains` and `--peer-senders` adjust the rest. Items that fail are set aside and recorded in `state/handoff-exceptions.jsonl`; recipients left out of a hand-off are recorded as `recipients_dropped`.

## [0.2.0] — baseline, 2026-12-07 (not tagged)

Version history starts here. Earlier changes are recorded in the git log and merged pull requests.
