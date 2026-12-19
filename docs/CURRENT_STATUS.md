# OceanMail Station — Current Status

> 2026-12-08: the Station runs on OCP only. UUCP (Taylor UUCP fork, HERMES
> `uucpd`/`uuport`/`uuxcomp`, the temporary HERMES patch) was removed. Mercury
> stays at unmodified v1.9.27 `2433fa0d2141af4671b5b0d0391566667720c1c5`
> ([UPSTREAM_BASELINE.md](UPSTREAM_BASELINE.md)). Phase sections below keep
> their own dates and describe the UUCP-era proofs historically.


Updated: 2026-12-08 (UUCP removed; Station on OCP only; older sections keep their own dates)

This is the authoritative live implementation-status document for `OceanMail/oceanmail-station`.

Organization-level OceanMail architecture, cross-repository decisions, terminology, repository inventory, and workstream state are authoritative in [`OceanMail/oceanmail-project`](https://github.com/OceanMail/oceanmail-project). For substantial Station work, also read root `AGENTS.md`, `docs/STATION_ARCHITECTURE.md`, the applicable security/upstream/contract documents, current `main`, and open PRs/issues.

## Current architecture

OceanMail 0.2 is upstream-first around standard SMTP/IMAP above a constrained OCP-over-Mercury transport path.

Laboratory path (two Stations installed from the boat packages, Mercury over a PulseAudio loop, no radio; INTEGRATION evidence):

```text
standard mail client
    -> SMTP / Postfix
    -> ocp pipe -> OCP disk queue
    -> oceanmail-ocp.service (OCP 0.2 two-way call)
    -> Mercury
    -> lab audio loop
    -> Mercury
    -> oceanmail-ocp.service -> sendmail / Postfix
    -> Dovecot / authenticated IMAP
    -> standard mail client
```

The Station is a persistent headless service that observes/correlates the authoritative Postfix store, owns OceanMail policy/evidence metadata, and does not duplicate payload queues already authoritatively maintained by Postfix, the OCP spool, Dovecot/mailbox storage, or upstream transport components.

Current internal architecture distinguishes:

- **STORE / TRANSPORT Plane** — durable holding/movement of accepted traffic and measurable transport/receipt evidence.
- **GRID / CONTROL Plane** — OceanMail-specific peer/Grid observations, relay/gateway policy, topology, telemetry/reputation inputs, OChat Grid behavior, maps/network state, and future routing/selection intelligence.

### Transport: OCP (ADR-014)

Project [ADR-014](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-014-thin-framing-custody-layer-on-mercury-arq.md) (accepted 2026-12-06) chose OCP (OceanMail Custody Protocol), a thin framing and custody layer inside one Mercury ARQ session. OCP became the Station's mail path in #93 (Postfix -> OCP disk queue -> OCP 0.2 two-way exchange -> sendmail), and UUCP was then removed. The Rust implementation is in `ocp/` and `src/bin/oceanmail-ocp.rs` ([`OCP_RUST.md`](OCP_RUST.md)); the Python prototype and the S0 simulator stay in [`lab/s0-sim/`](../lab/s0-sim/README.md). Evidence so far is UNIT, INTEGRATION (lab audio loop) and SIMULATOR only, never RF.

Exact accepted upstream pins and integration-delta policy are authoritative in [`UPSTREAM_BASELINE.md`](UPSTREAM_BASELINE.md). Required downstream changes must remain explicit, narrow, auditable, provenance-tracked, and license-preserving.

## Proven phase state

- Phase 0 — Mercury loopsim: **COMPLETE**.
- Phase 1 — Taylor UUCP / HERMES durable store-forward: **COMPLETE** (historical; UUCP removed 2026-12-08).
- Phase 2 — RFC mail + HERMES compression path: **COMPLETE** (historical; removed with UUCP).
- Phase 3 — standard SMTP/IMAP client path: **COMPLETE**, including Debian trixie/Dovecot 2.4 compatibility and writable IMAP. The proof is the required `phase3a` check ([`phase3-dovecot-compat.yml`](../.github/workflows/phase3-dovecot-compat.yml), x86_64 and aarch64), which runs [`scripts/phase3a-standard-mail-client.sh`](../scripts/phase3a-standard-mail-client.sh) on `debian:trixie` ([`lab/phase3/Dockerfile`](../lab/phase3/Dockerfile)) on every pull request and push to `main`. It proves authenticated writable IMAP and an explicit `\Seen` state transition after non-mutating `BODY.PEEK[]` retrieval. [`UPSTREAM_BASELINE.md`](UPSTREAM_BASELINE.md) now covers Mercury only and does not record it.
- Phase 4A–4H — persistent Station, evidence correlation, transport progress, and far-side mailbox evidence: **COMPLETE**.
- Phase 4I — returned receipt evidence across the reciprocal constrained path: **COMPLETE** over UUCP (historical). Its recorders were UUCP-keyed and were removed; the required check named `phase4i` is now the gate of `station-debs.yml` (packages plus two-Station OCP mail on amd64 and arm64).

Phase 4I evidence and CI details are in Git history (`docs/PHASE4I_RETURNED_RECEIPT_EVIDENCE.md`, removed 2026-12-08). Its trust state was `lab_peer_transport_unverified`: never production cryptographic peer authentication or human-read proof.

Implementation of the full scheduler/Grid/gateway behavior remains future work; these are current semantics, not a claim that every behavior is already coded.

## Packaging and target architectures

- **Boat Debian packages and systemd units** (ADR-010: the mounted Station runs Debian packages under systemd; containers are lab only) merged in #38 (`6b1ffd8`): today `oceanmail-station`, `oceanmail-station-radio`, `oceanmail-station-mail` (setup/peer/doctor tools and the OCP link unit) and unmodified Mercury v1.9.27 built from source. [`station-debs.yml`](../.github/workflows/station-debs.yml) builds them on native amd64 and arm64 runners and install-smoke-tests them in a fresh Debian 13 container, then run two packaged Stations exchanging mail over OCP. `oceanmail-station-setup --submission` makes SMTP AUTH (Dovecot) required for every SMTP client on loopback and binds each message to its login (#200); LAN submission needs TLS and is not configured. See [`packaging/README.md`](../packaging/README.md).
- **arm64 (aarch64)**: [`rust-cross-arch.yml`](../.github/workflows/rust-cross-arch.yml) builds and tests the Rust crate on native x86_64 and arm64 runners since #32 (`c26d114`); the packaged two-Station OCP mail test runs on native arm64. See [`ARCHITECTURE_SUPPORT.md`](ARCHITECTURE_SUPPORT.md). This is CI evidence on hosted runners, not qualification of any boat hardware.
- **Upstream pins**: Mercury release v1.9.27 since #36 (`814aa14`). The HERMES and UUCP fork pins were removed with UUCP.

## Current upstream integration debt

None carried in this repository: Mercury is unmodified. The HERMES session-retirement patch went with UUCP (its upstream proposal, hermes-net #33, is no longer an OceanMail dependency).

## Immediate next work

Configurable lease controller and ADR-008 follow-on: the library contains a
deterministic, in-memory lease controller (`src/lease.rs`), typed traffic
classification (`src/classify.rs`), bounded route-attempt admission/backoff
(`src/route_admission.rs`), Band 2 fair selection (`src/band2_fairness.rs`),
and a no-radio scheduling harness composing all four with deterministic,
machine-readable traces (`src/scheduling_harness.rs`), all with deterministic
STATIC/UNIT tests. Lease duration and normal control allowance are independent
explicit inputs, with no fixed ten-minute/four-minute or 40% rule. See
[`LEASE_CONTROLLER.md`](LEASE_CONTROLLER.md) for each module's caller contract
and remaining gates. None of this is used by daemon transport dispatch.
Restart-durable storage for both ledgers (`src/scheduler_store.rs`)
and ADR-007 capacity classification and cost exist (`src/capacity_tier.rs`).
The daemon does not use either yet. Real channel coordination and
RF/transport validation remain open.

Remaining scheduler work needs public tracking and separately scoped implementation.

1. production authentication work — ADR-013 slices 1–3b (pairing, device tokens, TLS listener, account grants, submission-account binding) are merged (#42, #43, #44, #52); Postfix submission with required SMTP AUTH is packaged on loopback (#200), and a LAN listener with TLS remains;
2. Available API work — account-scoped Available manifest, retrieval intent, and working-ledger API after production authentication;
3. [ADR-008](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-008-four-band-scheduling-and-channel-use.md) follow-on (remaining scope above): classification, admission/backoff, Band 2 fairness, and a composed no-radio harness are implemented and unit-tested, with restart-durable snapshot storage that credits no downtime; daemon use of that storage, wiring of ADR-007 capacity classification and cost, real single-radio channel/check-in behavior, and daemon transport dispatch remain outstanding;
4. production storage encryption and per-user key separation;
5. OCP (ADR-014) — the status API reads OCP spool custody/hand-off records read-only (link counts; evidence-trail steps joined by Message-ID and fingerprint, empty on an observation until the spool can be joined to it; a vessel-wide Message-ID lookup answers from the spool alone; no session records); then the production implementation decision per ADR-014;
6. scheduler/resource accounting, Grid/control state, relay/gateway execution, and API expansion as separately bounded phases;
7. physical-radio validation only after explicit Phase 5 authorization.

## Workflow

Organization-wide agent/contributor workflow is authoritative in `OceanMail/oceanmail-project/AGENTS.md`. Root `AGENTS.md` in this repository contains only Station-specific implementation constraints.

Keep implementation evidence separated into STATIC / UNIT, INTEGRATION, and LIVE / PRODUCT. Do not claim live RF/product verification from no-radio labs or CI.

## CI retrofit S1

[Report-only measurement tooling](../.quality/README.md) records historical
diagnostics separately from current public CI. It does not establish a diagnostic
baseline or enforce quality ratchets. Public `main` is protected and requires
hosted checks; further retrofit work needs review and a separate assignment.

Clippy and dependency advisories are the exception: since 2026-10-27,
[`rust-quality.yml`](../.github/workflows/rust-quality.yml) fails on any
`cargo clippy --all-targets` warning or `cargo audit` advisory, with no baseline,
and runs weekly to catch new advisories. Exceptions must be explicit, reviewed
entries with a reason; advisories go in `.cargo/audit.toml`. Making the job a
required check is an owner branch-protection step.
