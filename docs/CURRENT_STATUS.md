# OceanMail Station — Current Status

> Dependency reconciliation merged on 2026-09-26; HERMES pin
> refreshed 2026-12-04 to `bf57ef14306b5788cdd1d3c2247d6552a631521c` with an isolated temporary retirement
> patch, and unmodified Mercury v1.9.27 `2433fa0d2141af4671b5b0d0391566667720c1c5` (refreshed 2026-12-04).
> [Current inputs, regression and acceptance gates](UPSTREAM_RECONCILIATION.md)
> supersede dependency selection below; older phase evidence remains historical.


Updated: 2026-12-06 (drift corrections against merged `main` @ `0b76bfb`; older sections keep their own dates)

This is the authoritative live implementation-status document for `OceanMail/oceanmail-station`.

Organization-level OceanMail architecture, cross-repository decisions, terminology, repository inventory, and workstream state are authoritative in [`OceanMail/oceanmail-project`](https://github.com/OceanMail/oceanmail-project). For substantial Station work, also read root `AGENTS.md`, `docs/STATION_ARCHITECTURE.md`, the applicable security/upstream/contract documents, current `main`, and open PRs/issues.

## Current architecture

OceanMail 0.2 is upstream-first around standard SMTP/IMAP above a constrained HERMES/Mercury/Taylor UUCP transport path.

Proven laboratory path:

```text
standard mail client
    -> SMTP / Postfix
    -> HERMES uuxcomp
    -> Taylor UUCP
    -> HERMES uuport/uucpd
    -> Mercury
    -> simulated constrained channel
    -> Mercury + HERMES + UUCP
    -> crmail / Postfix
    -> Dovecot / authenticated IMAP
    -> standard mail client
```

The Station is a persistent headless service that observes/correlates authoritative Postfix/UUCP stores, owns OceanMail policy/evidence metadata, and does not duplicate payload queues already authoritatively maintained by Postfix, Taylor UUCP, Dovecot/mailbox storage, or upstream transport components.

Current internal architecture distinguishes:

- **STORE / TRANSPORT Plane** — durable holding/movement of accepted traffic and measurable transport/receipt evidence.
- **GRID / CONTROL Plane** — OceanMail-specific peer/Grid observations, relay/gateway policy, topology, telemetry/reputation inputs, OChat Grid behavior, maps/network state, and future routing/selection intelligence.

### Chosen future transport: OCP (ADR-014)

Project [ADR-014](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-014-thin-framing-custody-layer-on-mercury-arq.md) was accepted on 2026-12-06: OCP (OceanMail Custody Protocol), a thin framing and custody layer inside one Mercury ARQ session, is the transport OceanMail builds toward. The UUCP path above stays the running path until an OCP implementation in the Station is built, tested and switched on; nothing in today's mail path changed with that acceptance.

What exists in this repository today is lab code only:

- the S0 no-radio channel simulator (Mercury lockstep socket mode plus a Watterson HF channel model), merged in #40 (`da54cf1`); see [`lab/s0-sim/README.md`](../lab/s0-sim/README.md);
- the OCP 0.1 Python prototype and simulator arm C4 (`lab/s0-sim/ocp.py`, `lab/s0-sim/arm_c4.py`), merged in #41 (`6c13e68`).

Neither is a Station component, and the Station daemon contains no OCP code. Every S0 result is `SIMULATOR` / `not_on_air`, never RF evidence.

Exact accepted upstream pins and integration-delta policy are authoritative in [`UPSTREAM_BASELINE.md`](UPSTREAM_BASELINE.md). Required downstream changes must remain explicit, narrow, auditable, provenance-tracked, and license-preserving.

## Proven phase state

- Phase 0 — Mercury loopsim: **COMPLETE**.
- Phase 1 — Taylor UUCP / HERMES durable store-forward: **COMPLETE**.
- Phase 2 — RFC mail + HERMES compression path: **COMPLETE**.
- Phase 3 — standard SMTP/IMAP client path: **COMPLETE**, including the merged Debian trixie/Dovecot 2.4 compatibility and writable-IMAP proof recorded in the [upstream baseline](UPSTREAM_BASELINE.md). The accepted Phase 3A path proves authenticated writable IMAP and an explicit `\Seen` state transition after non-mutating `BODY.PEEK[]` retrieval.
- Phase 4A–4H — persistent Station, evidence correlation, transport progress, and far-side mailbox evidence: **COMPLETE**.
- Phase 4I — returned receipt evidence across the reciprocal constrained path: **COMPLETE**.

Canonical Phase 4I evidence and exact accepted CI/artifact details remain in [`PHASE4I_RETURNED_RECEIPT_EVIDENCE.md`](PHASE4I_RETURNED_RECEIPT_EVIDENCE.md).

`returned_remote_receipt_observed` means the origin Station received, structurally validated, and correlated the returned laboratory receipt to the original message/job. Accepted trust remains exactly `lab_peer_transport_unverified`; this is not production cryptographic peer authentication and is not human-read proof.

A historical Dovecot compatibility rerun exposed one nondeterministic Phase 4I laboratory readiness failure (`original-message attempt snapshot missing`) that passed on immediate rerun with the exact same source/head. The merged readiness correction addresses the race: an explicit bounded durable state/evidence gate, including a final fresh read after caller completion, replaces the readiness race. Current-base Phase 4I run `35559385475` passed on source `b001a11d085baa3b0bc3abe419f90f99034bf136`; the exact snapshot, far-side mailbox proof, session retirement, negative pre-return assertion, returned receipt correlation, and restart durability all passed. The trust state remains `lab_peer_transport_unverified`; no physical-radio evidence is claimed.

Physical-radio Phase 5 remains held until explicitly authorized with a suitable hardware/test scope.

## Available/account contract

The logical Available/account-authorization/retrieval-plan foundation was accepted on 2026-09-11 and is included in the public [contract](AVAILABLE_MANIFEST_ACCOUNT_CONTRACT.md).

Current boundaries include:

- Available is private recipient pre-transfer metadata, not an IMAP folder or already-local content;
- authenticate the principal and enforce explicit principal-to-account grants before private account state is disclosed;
- account IDs, message IDs, email strings, loopback access, device trust, and Captain/Admin authority are not substitutes for account authorization;
- when no recipient Station exists, the hosted Server/service must provide equivalent client authentication, account-grant, durable-plan, and retrieval/synchronization ownership;
- holder-side private manifest metadata must be recipient/account-authorized or equivalently end-to-end confidential before disclosure;
- native boat-to-boat availability must not require central Server availability.

The contract is architecture/documentation. It does not itself implement HTTP endpoints, authentication, holder cryptography, protected persistence, accounting, scheduling, or payload retrieval.

## Current API/security boundary

Phase 4J implements the bounded first slice of production authentication work: runtime-provisioned
laboratory bearer credentials, immutable principal/account/device context,
explicit account permissions and protected loopback context endpoints. See
[`PHASE4J_AUTH_FOUNDATION.md`](PHASE4J_AUTH_FOUNDATION.md) for the exact contract,
runtime provisioning, acceptance tests, and remaining gates. It is not completion
of production authentication and does not implement the Available/retrieval/accounting APIs.

The read-only link/radio status and per-message evidence-trail routes
(`/api/v1/link`, `/api/v1/link/attempts`, `/api/v1/messages/.../evidence`, #39,
`17ed51e`) require explicit `station_status_read` / `outbound_evidence_read`
permissions. On loopback they accept the Phase 4J bearer context; on the optional
TLS listener (below) they accept paired-device tokens only. See
[`STATION_STATUS_API.md`](STATION_STATUS_API.md); the optional read-only rigctld
observer is off unless configured.

ADR-013 (accepted 2026-12-05) slices 1, 2 and 3a are merged: crew-device pairing
(one-time codes, Ed25519 device keys, 1-hour in-memory tokens, admin device
management, console bootstrap tool) in #42 (`6d4bd7d`), and an optional TLS 1.3
vessel-network listener using a Station-local CA in #43 (`0b76bfb`). The TLS
listener serves health plus authenticated routes only and never mounts the
legacy lab routes; see [`DEVICE_PAIRING.md`](DEVICE_PAIRING.md). Account grants
through the account holder's own mail credential (ADR-013 §4, slice 3a,
`/api/v1/devices/self/accounts`) merged in #44 (`454246d`). Recording the SMTP
submission account per message and serving Sent evidence per account (ADR-013
§5, slice 3b) merged in #52 (`ef71537`): a Postfix policy service on a Unix
socket records the SASL account per queue id and never affects mail flow; see
[`STATION_STATUS_API.md`](STATION_STATUS_API.md). Postfix submission itself is
still not packaged.

The legacy evidence API remains unauthenticated loopback laboratory diagnostics;
`api_authentication` remains false for that API as a whole. Never use these routes
as a bypass for private account data or proxy them onto a LAN.

The plain-HTTP listener stays loopback-only. The only vessel-network exposure is the optional TLS listener, which is off unless `OCEANMAIL_LAN_TLS_BIND` is set and which serves only authenticated routes. No other LAN exposure may precede accepted authentication/authorization.

Current production-storage gates remain unsatisfied:

- application storage encryption is not accepted as production-ready;
- per-user key separation is not accepted as production-ready;
- host/offline volume encryption remains an independent deployment/security requirement.

API authentication must not be used to bypass those storage/key-separation gates. Captain/Station administration does not inherently grant another user's private mailbox or Available data access.

## Current mail, relay, and gateway policy

- User-originated transport classes are **Emergency** and **Ordinary** only.
- There is no ordinary sender-selectable Priority transport class.
- `Important` is conventional message metadata only; it must not alter RF/Station/relay precedence, gateway/path choice, credits/quota treatment, or automatic Available ordering.
- Recipient Available ordering is retrieval intent within ordinary local-account work; Station remains authoritative for actual scheduling, fairness, age protection, and Emergency preemption.

Relay and gateway policy are separate:

- there is no relay `Off` mode while a Station is running;
- **Eager** relays advertise/volunteer broadly subject to resource controls;
- **Reluctant** relays remain non-advertising/fallback and may intervene for Emergency or stranded/stalled ordinary traffic under accepted policy;
- **Full Gateway** normally offers ordinary third-party gateway service;
- **Minimal Gateway** normally does not, but may serve accepted fallback policy for stranded/stalled ordinary traffic;
- **Gateway Off** offers no ordinary third-party gateway service;
- Emergency remains eligible in all gateway modes when technically, legally, and operationally permitted.

Implementation of the full scheduler/Grid/gateway behavior remains future work; these are current semantics, not a claim that every behavior is already coded.

## Packaging and target architectures

- **Boat Debian packages and systemd units** (ADR-010: the mounted Station runs Debian packages under systemd; containers are lab only) merged in #38 (`6b1ffd8`): `oceanmail-station`, `oceanmail-hermes-uucpd`, `oceanmail-station-radio`, plus the Rhizomatica Taylor UUCP fork and unmodified Mercury v1.9.27 built from source. [`station-debs.yml`](../.github/workflows/station-debs.yml) builds them on native amd64 and arm64 runners and install-smoke-tests them in a fresh Debian 13 container. UUCP `port`/`sys`, Postfix transport configuration and Postfix submission are not packaged yet; HERMES `uuxcomp` is not packaged. See [`packaging/README.md`](../packaging/README.md).
- **arm64 (aarch64)**: [`rust-cross-arch.yml`](../.github/workflows/rust-cross-arch.yml) builds and tests the Rust crate on native x86_64 and arm64 runners since #32 (`c26d114`); the full lab mail stack, including the Phase 4I acceptance, runs on native arm64 since #37 (`a0a18d4`). See [`ARCHITECTURE_SUPPORT.md`](ARCHITECTURE_SUPPORT.md). This is CI evidence on hosted runners, not qualification of any boat hardware.
- **Upstream pins**: HERMES advanced to `bf57ef1` with the refreshed retirement patch in #34 (`a4327b0`); Mercury advanced to release v1.9.27 in #36 (`814aa14`).

## Current upstream integration debt

Phase 4I proved a reciprocal-session defect in the pinned HERMES VARA/Mercury data bridge. OceanMail carries a narrow tracked laboratory patch because retired UUCP tail bytes could otherwise leak into a later reciprocal session and produce `OOOOOO` where Taylor expected the new `Shere` greeting.

`Rhizomatica/hermes-net/main` was rechecked on 2026-09-11 and still does not contain the OceanMail stale-tail guard/drain or explicit cleanup-complete boundary. Upstream follow-up is tracked in upstream lifecycle work. Until an upstream fix is deliberately accepted and the pin is advanced/retested, preserve the explicit patch/provenance and Phase 4I lifecycle gates.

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

1. production authentication work — ADR-013 slices 1–3b (pairing, device tokens, TLS listener, account grants, submission-account binding) are merged (#42, #43, #44, #52); packaging Postfix submission with required SMTP AUTH remains;
2. Available API work — account-scoped Available manifest, retrieval intent, and working-ledger API after production authentication;
3. [ADR-008](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-008-four-band-scheduling-and-channel-use.md) follow-on (remaining scope above): classification, admission/backoff, Band 2 fairness, and a composed no-radio harness are implemented and unit-tested, with restart-durable snapshot storage that credits no downtime; daemon use of that storage, wiring of ADR-007 capacity classification and cost, real single-radio channel/check-in behavior, and daemon transport dispatch remain outstanding;
4. upstream lifecycle work — upstream HERMES reciprocal-session stale-TCP-tail report/fix while retaining the accepted local laboratory delta until upstream resolution is proven;
5. production storage encryption and per-user key separation;
6. OCP (ADR-014) — a Station implementation of OCP, built, tested and switched on, before it replaces the UUCP path; the production implementation is its own later decision per ADR-014;
7. scheduler/resource accounting, Grid/control state, relay/gateway execution, and API expansion as separately bounded phases;
8. physical-radio validation only after explicit Phase 5 authorization.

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
