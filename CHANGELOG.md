# Changelog — OceanMail Station

All notable changes to this repository. Format: [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Versions: [SemVer 2.0.0](https://semver.org/) per OceanMail ADR-020 (`MAJOR.MINOR.PATCH+BUILD`; 0.x = prototype).

Rules: every PR that changes behaviour adds a line under **Unreleased** (Added / Changed / Fixed / Removed / Security). A release moves those lines under a new version heading, tags `vX.Y.Z`, publishes a GitHub Release with that section, and updates the compatibility table in `oceanmail-project` `docs/compatibility/COMPATIBILITY.md`.

## [Unreleased]

### Removed

- UUCP mail path: `oceanmail-hermes-uucpd` package (HERMES `uucpd`/`uuport` and the temporary HERMES patch), the Rhizomatica Taylor UUCP fork build (`BUILD_UUCP`), `oceanmail-uucpd.service`, `oceanmail-uucp-poll.timer`, `rmail`, the UUCP setup in `oceanmail-station-setup`/`oceanmail-peer`, and the UUCP-to-OCP package upgrade step.
- UUCP evidence tools `oceanmail-uucp-evidence`, `oceanmail-remote-receipt-evidence`, `oceanmail-returned-receipt-evidence`; the Phase 1-4I UUCP lab scripts and images; HERMES regression CI; S0 arms C1 (UUCP) and E3 (NNCP) and the UUCP/NNCP 64-hop chain.

### Changed

- The Station runs on OCP only. The required check `phase4i` is now the gate of the Station packages workflow (packages plus two-Station OCP mail, amd64 and arm64).
- Status API: trail steps `uucp_job_created` and `queued_at_transport_attempt_start` are gone; `remote_mailbox_receipt_observed` and `returned_remote_receipt_observed` have no recorder; `/api/v1/link` and `/api/v1/link/attempts` report no transport recorder (OCP records are in its spool, not read yet).
- Capability `constrained_transport` is `ocp-mercury` (was `hermes-mercury`).
- `oceanmail-station-radio` no longer depends on `uucp` or `postfix`; `oceanmail-station-mail` no longer depends on `uucp`.
- OCP spool evidence: `deliver_pending` records set-aside items, failed Postfix hand-offs (once per distinct error) and hand-offs left in doubt by a crash in `state/handoff-exceptions.jsonl` (#123). A failed set-aside marker write is logged.
- **Inbound OCP mail is fail-closed by default (#134).** `oceanmail-ocp station` hands an item to Postfix only for recipients in the Station's own mail domain (`mail_domain` in `station.conf`), and sets aside an item whose envelope sender claims that domain. Relaying for other domains needs `--accept-rcpt-domains`; `--local-domains` and `--peer-senders` adjust the rest. Items that fail are set aside and recorded in `state/handoff-exceptions.jsonl`; recipients left out of a hand-off are recorded as `recipients_dropped`.

## [0.2.0] — baseline, 2026-12-07 (not tagged)

Version history starts here. Earlier changes are recorded in the git log and merged pull requests.
