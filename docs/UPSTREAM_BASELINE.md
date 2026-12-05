# OceanMail Station — Upstream Baseline

Reconciliation merged on 2026-09-26 in [Station PR #3](https://github.com/OceanMail/oceanmail-station/pull/3).
Exact-head public CI remains the acceptance gate for future changes.
See [reconciliation findings and implementation](UPSTREAM_RECONCILIATION.md).

This document records the external components selected for OceanMail 0.2 Station proofs. It is a reproducibility and boundary record, not a vendoring list.

## Policy

- Prefer unmodified upstream HERMES/Mercury components.
- Keep OceanMail-specific adapters, configuration, orchestration, queue policy, and product semantics in this repository.
- Do not copy upstream source into OceanMail merely for convenience.
- Pin reproducible lab inputs. Track upstream development separately and advance pins deliberately.
- If a proven integration defect requires a downstream patch before upstream resolution, keep the patch narrow, explicit, source-pinned, license-preserving, independently build-tested, and documented as an integration delta rather than pretending the upstream pin is unmodified.
- Prefer reporting/contributing confirmed integration fixes upstream rather than accumulating a private fork.
- Treat license compatibility as a release gate before distributing a combined product or maintaining downstream modifications.

## Critical-path components

### Mercury

Repository: https://github.com/Rhizomatica/mercury

Role: HF modem and ARQ data link.

Current reproducible input: unmodified release v1.9.27 `2433fa0d2141af4671b5b0d0391566667720c1c5` (2026-12-04 refresh).
Previous input: development commit `638193b9a9cc5ab15f272805af116e94b2fdf4c6` (v1.9.15-50); kept with v1.9.15 (`8a47831882c9751b1fee5bcbf5f9de11fb46ac4b`) in comparison CI.

On-air compatibility: Mercury changed its wire protocol after the old pin (1.9.18
protocol version 2, later version 3 for BW500). v1.9.27 does not connect to the old
pin on air; both ends of any link must run the same build. The lab builds both peers
from one pin, so this does not affect lab runs.

TNC behavior changes that touch the HERMES boundary:

- Since 1.9.23 Mercury holds `DISCONNECTED` until the air-side teardown ends (up to
  minutes at the slowest rung); earlier builds sent it at once. HERMES `uucpd` keeps
  its 90 s no-DISCONNECTED fallback. The clean Pulse loop runs at fast rungs, so lab
  timing is expected to stay inside it; a weak real link may not.
- Mercury's own `utils/loopsim/drive.py` at v1.9.27 still expects the old
  two-notice pattern and reports a clean v1.9.27 teardown as `NOT CONFIRMED`. The
  lab drive step therefore uses OceanMail's `scripts/mercury-tnc-drive.py`, which
  expects one notice from 1.9.23 (`09f258f8`) on and two before it, and still
  requires both ends to confirm teardown within 90 s.
- The control port no longer drops status lines.
- New `ENCRYPT` / `[crypto]` support, off by default; the lab leaves it off and does
  not install libsodium.

Development branch to track: `mercuryv2`.

Why:

- Mercury v2 is the upstream-recommended implementation.
- It exposes a VARA-style TCP TNC interface: control on the base port and data on base+1.
- HERMES `uucpd` already consumes that interface; OceanMail does not need a modem-specific transport shim.
- Mercury includes a two-instance ALSA loopback testbed (`utils/loopsim`) that can exercise two real modem instances on one Linux host without radio hardware.
- Phase 4I additionally proved exact pinned Mercury through a disposable Debian/PulseAudio container on the OceanMail self-hosted runner, avoiding a host `snd-aloop` requirement while preserving the same TCP TNC boundary.
- v1.9.27 includes the post-v1.9.15 stale-RX, session-resurrection and forced-exit fixes the previous pin carried; permanent comparison CI retains the earlier releases/candidate.

License note: the repository is identified by GitHub as GPL-3.0. Preserve upstream license/notices and re-check the exact applicable terms before distribution.

### HERMES networking (`hermes-net`)

Repository: https://github.com/Rhizomatica/hermes-net

Current input commit: `bf57ef14306b5788cdd1d3c2247d6552a631521c`.

Critical pieces:

- `uucpd` — bridges UUCP/uucico to ARDOP/VARA-compatible TNCs, including Mercury.
- `uuport` — UUCP pipe transport used by uucico to reach `uucpd`.
- `uuxcomp` — mail-oriented UUCP wrapper/compression tooling for the end-to-end email path.

The upstream Mercury systemd configuration intentionally runs `uucpd` with the VARA backend against Mercury on TCP base port 8300. OceanMail uses that compatibility boundary rather than adding a Mercury-specific protocol inside OceanMail.

License note: do **not** infer the `uucpd` license from the repository-level GitHub badge. `uucpd/LICENSE` is GNU AGPL v3 and the README also contains inconsistent GPL/AGPL wording. Treat `uucpd` as AGPLv3-covered for OceanMail planning unless clarified upstream. Keep it as a separate upstream program and preserve its applicable source/license obligations for any downstream modification/distribution.

#### Temporary HERMES integration patch

**Temporary downstream integration delta pending upstream resolution.**
Current unmodified upstream still fails executable delayed-bridge, retained TX,
stale RX/tail and TCP error regressions. The old drain-only patch is replaced by
the isolated session-retirement patch. Both uucpd and uuport must be rebuilt and
restarted together. Exact source SHA, patch SHA-256, licensing, reproducer,
limitations and removal criteria are in
[HERMES_PATCH_NOTICE.md](../lab/phase1/HERMES_PATCH_NOTICE.md).

Builds reject unexpected upstream SHAs and require `git apply --check` before
applying the patch. Permanent hosted regression and combined acceptance cover
the selected HERMES + patch + unmodified Mercury combination.

### Taylor UUCP (Rhizomatica fork)

Repository: https://github.com/Rhizomatica/uucp

Current input commit: `7d078eace86a18c8b861155777e40fcfbfd99c87` (no release tag
upstream yet; pinned by SHA and asserted in `lab/phase1/Dockerfile`).

Contents: Taylor UUCP 1.07 with the Debian 1.07 patch set applied, Rhizomatica's
optional shared-memory status messages (`-m`, off unless passed), the pre-agreed
session startup (`-Y`/`--pre-agreed`, used by HERMES `uucpd -F`), and a 180 s wait
for a required command such as the called system's `Shere` (Debian: 120 s).

Build: the fork's own `debian/` packaging, built in a separate stage and installed
as package `uucp` `1.07-39` (held), so paths, the `uucp` user, setuid modes and
`/etc/uucp` match the Debian package it replaces.

Use: lab `sys` files keep the normal `Shere` handshake; `uucpd` runs without `-F`,
so uucico runs without `-Y`. Enabling the pre-agreed startup is a separate,
deliberate change with its own acceptance evidence. The only behavior change from
adopting the fork today is the longer required-command wait. It matches HERMES
`uuport`'s 180 s link-up window once HERMES is at `bf57ef1` or later.

License note: Taylor UUCP is GPL-2.0-or-later (`COPYING` is GPLv2); fork additions
such as `shm.c` carry GPL-3.0-or-later headers.
`debian/copyright` is installed with the package.

### libcmime — superseded dependency

Current upstream HERMES removed libcmime in its email-header rewrite. The lab
therefore removes its build, old compatibility patch and image notices. Historical
0.2.2 pin/patch evidence remains in Git; it is not part of the current image.
The compressed uuxcomp/crmail path remains enabled and is gated by fresh mail
and returned-receipt acceptance.

## Deferred upstream components

### HERMES radio daemon

Repository: https://github.com/Rhizomatica/hermes-radio-daemon

Use later when physical radio control is introduced. It supports HERMES shared-memory integration and Hamlib-class radios and already carries UUCP transfer status into its station status path.

Not required for the no-radio Mercury/UUCP proof.

License status must be checked directly before redistribution; GitHub's repository metadata does not currently identify a standard SPDX license.

### HERMES Broadcast

Repository: https://github.com/Rhizomatica/hermes-broadcast

RaptorQ/fountain-coded one-to-many delivery over Mercury broadcast mode. Potentially valuable for later OceanMail bulk synchronization, directory/manifest distribution, emergency information, and other acknowledgement-poor traffic.

Not on the first point-to-point email critical path.

### Mercury Connector

Repository: https://github.com/Rhizomatica/mercury-connector

Useful as an upstream file-transfer reference and diagnostic comparator. OceanMail's current store-forward proof uses UUCP/uucpd because that tests the actual mail-oriented path we depend on.

### Skywave

Repository: https://github.com/Rhizomatica/skywave

Use later for comparative modem/channel testing. Mercury's own two-instance simulation remains the closer current proof because it exercises real Mercury ARQ instances directly.

### HERMES GUI / backend / frontend

These remain references for HERMES station behavior, not OceanMail product dependencies for the current Station milestone.

Current upstream relationship as of 2026-09-08:

- `Rhizomatica/hermes-gui` is the established Angular HERMES station GUI.
- `Rhizomatica/hermes-frontend` is the newer next-generation frontend under development; its README describes a Next.js/React monorepo consuming `Rhizomatica/hermes-api`.
- Rhizomatica maintainer Rafael Diniz directly confirmed to OceanMail that their code is intended to be GPL-covered, including `hermes-frontend`, and invited OceanMail to send upstream PRs and create issues.
- The same maintainer confirmed that maritime/mobile operation is of interest to HERMES and specifically identified automatic gateway selection as desired future functionality.

The maintainer statement establishes upstream licensing intent, but `hermes-frontend` still does not carry a top-level `LICENSE` file in its current Git tree. For redistribution or derivative/product use, do not rely on an email statement alone: obtain or verify explicit repository license/SPDX metadata and the exact applicable terms first.

Do not infer from the new frontend repository that HERMES has already finalized the long-term boundary between `hermes-api`, the newer frontend, the existing GUI/backend, and the existing email/UUCP stack. Treat that relationship as an upstream architecture question.

OceanMail should prefer focused written technical collaboration through upstream issues/PRs and email. Candidate areas for upstream discussion include automatic peer/gateway selection, mobile/changing peers, short or asymmetric contact opportunities, and the boundary between generic HERMES store-carry-forward behavior and OceanMail-specific maritime/product policy.

## Laboratory dependency chain

```text
OceanMail test/mail handoff
            |
         UUCP spool
            |
          uucico
            |
          uuport
            |
          uucpd
            |
  VARA-compatible TCP TNC
            |
       Mercury v2
            |
  simulated audio / later HF
```

The boundary is intentional: OceanMail owns application/station policy above this chain. HERMES/Mercury owns UUCP-to-link integration and modem/link behavior below it. OceanMail evidence/orchestration may observe these components but must not silently absorb their protocol responsibilities.

## Pin/update rule

A newer upstream commit or release does not automatically replace these inputs. Update a pin or retire an integration patch only after:

1. recording the new upstream ref and applicable license/interface changes;
2. comparing the downstream patch against the new upstream source and determining whether it is still required;
3. rerunning the applicable acceptance tests, including reciprocal returned-receipt behavior where HERMES/Mercury session lifecycle is affected;
4. comparing transfer correctness, interruption/retry behavior, evidence semantics, and measured performance;
5. recording whether the resulting input is unmodified upstream or still carries an explicit reviewed delta.
