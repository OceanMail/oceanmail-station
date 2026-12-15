# OceanMail Station — Upstream Baseline

This document records the external components selected for OceanMail 0.2 Station proofs. It is a reproducibility and boundary record, not a vendoring list.
Exact-head public CI remains the acceptance gate for future changes.

## Current state

The Station runs on OCP only. **Mercury v1.9.27** (unmodified, `2433fa0d`) is the only upstream runtime component; see [Mercury](#mercury) for the exact pin.
HERMES, UUCP and libcmime are no longer inputs; see [Removed inputs](#removed-inputs).
The components under [Deferred upstream components](#deferred-upstream-components) are references for later work, not current dependencies.

## Policy

- Prefer unmodified upstream components (today: Mercury).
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
Mode table pin: [`packaging/mercury-pin.txt`](../packaging/mercury-pin.txt) (station #205, gate G-8 row TRN-2).
It records the version and git hash that `mercury -V` prints, the ARQ protocol minor (3),
the TNC session bandwidths (BW500, BW2300, BW2750) and every mode that `mercury -l` lists:
index, name, mode id, modem frame bits and occupied bandwidth. `oceanmail-ocp mercury-check`
compares a Mercury binary against it and names each difference. The packaged
`oceanmail-ocp.service` runs it as `ExecStartPre`, so the link does not start with another
build, and the packaged two-Station test checks the installed Mercury with it. A unit test
keeps the file's tag and SHA equal to `MERCURY_TAG`/`MERCURY_SHA` in `packaging/build-debs.sh`.
Moving the pin means updating this file in the same change, with the new build's `mercury -l`
output, after reading the upstream diff for mode and protocol changes.

Previous input: development commit `638193b9a9cc5ab15f272805af116e94b2fdf4c6` (v1.9.15-50); kept with v1.9.15 (`8a47831882c9751b1fee5bcbf5f9de11fb46ac4b`) in comparison CI.

On-air compatibility: Mercury changed its wire protocol after the old pin (1.9.18
protocol version 2, later version 3 for BW500). v1.9.27 does not connect to the old
pin on air; both ends of any link must run the same build. The lab builds both peers
from one pin, so this does not affect lab runs.

TNC behavior changes that touch the OCP boundary:

- Since 1.9.23 Mercury holds `DISCONNECTED` until the air-side teardown ends (up to
  minutes at the slowest rung); earlier builds sent it at once. OCP's TNC adapter
  waits for it.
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
- OCP's TNC adapter (`ocp/src/tnc.rs`) consumes that interface; OceanMail does not need a Mercury fork or modem-specific shim.
- Mercury includes a two-instance ALSA loopback testbed (`utils/loopsim`) that can exercise two real modem instances on one Linux host without radio hardware.
- The two-Station packaged mail test runs exact pinned Mercury in a disposable Debian/PulseAudio container (`scripts/phase4i-mercury-docker-loop.sh`), avoiding a host `snd-aloop` requirement while preserving the same TCP TNC boundary.
- v1.9.27 includes the post-v1.9.15 stale-RX, session-resurrection and forced-exit fixes the previous pin carried; permanent comparison CI retains the earlier releases/candidate.

License note: the repository is identified by GitHub as GPL-3.0. Preserve upstream license/notices and re-check the exact applicable terms before distribution.

## Removed inputs

None of these is built, packaged or tested here any more. Their pins, patches and evidence remain in Git history and in
[UPSTREAM_RECONCILIATION.md](UPSTREAM_RECONCILIATION.md) (historical).

| Input | Removed | Notes |
| --- | --- | --- |
| HERMES `hermes-net` (`uucpd`, `uuport`, `uuxcomp`, `crmail`) | 2026-12-08 | The Station moved to OCP only (Station PR #94). |
| OceanMail's temporary HERMES session-retirement patch | 2026-12-08 | Removed with `hermes-net`. |
| Rhizomatica Taylor UUCP fork | 2026-12-08 | Removed with the UUCP mail path. |
| libcmime (build, compatibility patch, notices) | 2026-09-26 | HERMES dropped the dependency upstream (`7ac4fbc`); removed in the reconciliation, [Station PR #3](https://github.com/OceanMail/oceanmail-station/pull/3). |

## Deferred upstream components

### HERMES radio daemon

Repository: https://github.com/Rhizomatica/hermes-radio-daemon

Use later when physical radio control is introduced. It supports Hamlib-class radios and HERMES shared-memory integration.

Not required for the Station's current no-radio OCP path; rigctld owns CAT today (ADR-012).

License status must be checked directly before redistribution; GitHub's repository metadata does not currently identify a standard SPDX license.

### HERMES Broadcast

Repository: https://github.com/Rhizomatica/hermes-broadcast

RaptorQ/fountain-coded one-to-many delivery over Mercury broadcast mode. Potentially valuable for later OceanMail bulk synchronization, directory/manifest distribution, emergency information, and other acknowledgement-poor traffic.

Not on the first point-to-point email critical path.

### Mercury Connector

Repository: https://github.com/Rhizomatica/mercury-connector

Useful as an upstream file-transfer reference and diagnostic comparator. OceanMail's store-and-forward path is OCP (ADR-014).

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

Do not infer from the new frontend repository that HERMES has already finalized the long-term boundary between `hermes-api`, the newer frontend, the existing GUI/backend, and the existing HERMES email stack. Treat that relationship as an upstream architecture question.

OceanMail should prefer focused written technical collaboration through upstream issues/PRs and email. Candidate areas for upstream discussion include automatic peer/gateway selection, mobile/changing peers, short or asymmetric contact opportunities, and the boundary between generic HERMES store-carry-forward behavior and OceanMail-specific maritime/product policy.

## Laboratory dependency chain

```text
Postfix (ocp pipe) -> OCP disk queue
            |
  oceanmail-ocp station (OCP 0.2)
            |
  VARA-compatible TCP TNC
            |
       Mercury v2
            |
  simulated audio / later HF
```

The boundary is intentional: OceanMail owns the mail path and custody protocol
(OCP) above the TNC. Mercury owns modem/ARQ link behavior below it. OceanMail
evidence may observe Mercury but must not absorb its responsibilities.

## Pin/update rule

A newer upstream commit or release does not automatically replace these inputs. Update a pin or retire an integration patch only after:

1. recording the new upstream ref and applicable license/interface changes;
2. comparing the downstream patch against the new upstream source and determining whether it is still required;
3. rerunning the applicable acceptance tests, including the two-Station packaged OCP mail test where the Mercury session lifecycle is affected;
4. comparing transfer correctness, interruption/retry behavior, evidence semantics, and measured performance;
5. recording whether the resulting input is unmodified upstream or still carries an explicit reviewed delta.
