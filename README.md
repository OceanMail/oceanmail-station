# OceanMail Station

OceanMail Station is the autonomous onboard/edge communications component for OceanMail 0.2.

## Authority and purpose

Organization-level OceanMail architecture, cross-repository decisions, terminology, repository inventory, and current project state are authoritative in [`OceanMail/oceanmail-project`](https://github.com/OceanMail/oceanmail-project).

This repository is authoritative for Station implementation, Station-specific architecture/status/evidence, OCP and Mercury integration, Station APIs/state/policy, and Grid/control implementation.

Start with root [`AGENTS.md`](AGENTS.md), [`docs/CURRENT_STATUS.md`](docs/CURRENT_STATUS.md), central [`workstreams/station.md`](https://github.com/OceanMail/oceanmail-project/blob/main/workstreams/station.md), and project ADR-006 for the public Internet-mail boundary.

## Communications foundation

Station uses the Rhizomatica Mercury HF modem unmodified instead of recreating an HF stack, and carries mail over it with OCP (OceanMail Custody Protocol, project ADR-014).

Current laboratory path (integration-tested from the boat packages, no radio):

```text
standards-based mail client
    -> SMTP / Postfix
    -> ocp pipe -> OCP disk queue
    -> oceanmail-ocp.service (OCP 0.2: every call sends and pulls)
    -> Mercury
    -> constrained link
    -> oceanmail-ocp.service -> sendmail / Postfix
    -> authenticated IMAP
    -> standards-based mail client
```

SMTP and IMAP terminate at the local Station/mailbox boundary; they are not sent across the constrained link. A correctly configured and authenticated standards-based mail client can therefore interoperate with the ordinary submission/retrieval boundary, but a generic client is not a complete OceanMail client: Available, constrained-link planning, budgets/accounting, evidence semantics, Station/Grid/link state, Emergency product behavior, and other OceanMail-specific controls remain behind OceanMail APIs and product surfaces.

Local SMTP/Postfix capability does **not** make a Station a public Internet MTA. Under the accepted architecture, OceanMail-operated Server/infrastructure is the sole public SMTP/MX boundary. An Internet-connected Full/Minimal/emergency gateway Station exchanges eligible OMail traffic toward/from OceanMail Server through the accepted authenticated service boundary; it does not deliver directly to arbitrary public SMTP systems.

Native OMail remains decentralized. A viable boat-to-boat/store-carry-forward OMail path must continue without Internet access or central Server availability. If central Server is unreachable, Internet-boundary work may be retained/retried while native OMail continues where a viable path exists.

OceanMail-owned Station code concentrates on persistent state, evidence/correlation, policy, management APIs, GRID / CONTROL behavior, and adapters around authoritative upstream STORE / TRANSPORT components rather than duplicating their payload queues or modem behavior.

Additional supported transports may later include VARA, ARDOP, PACTOR, VHF, and IP without changing OceanMail application semantics.

Project ADR-014 (accepted 2026-12-06) chose OCP (OceanMail Custody Protocol), a thin framing and custody layer inside one Mercury ARQ session, as the transport OceanMail builds toward. OCP became the Station's mail path in #93; UUCP (Taylor UUCP, HERMES `uucpd`/`uuport`/`uuxcomp`) was removed afterwards. The Rust implementation is described in [`docs/OCP_RUST.md`](docs/OCP_RUST.md); the Python prototype stays in the S0 no-radio simulator ([`lab/s0-sim/`](lab/s0-sim/README.md)). Simulator and lab-loop results are not on-air evidence.

## Key Station documentation

- [`docs/CURRENT_STATUS.md`](docs/CURRENT_STATUS.md) — live Station implementation state and next work.
- [`docs/STATION_ARCHITECTURE.md`](docs/STATION_ARCHITECTURE.md) — STORE / TRANSPORT and GRID / CONTROL architecture.
- [`docs/PHASE4_STORAGE_SECURITY.md`](docs/PHASE4_STORAGE_SECURITY.md) — production storage/key-separation gates.
- [`docs/UPSTREAM_BASELINE.md`](docs/UPSTREAM_BASELINE.md) — pinned Mercury dependency and integration-delta policy.
- [`docs/DEVICE_PAIRING.md`](docs/DEVICE_PAIRING.md) — ADR-013 crew-device pairing, device-key tokens and the optional TLS vessel-network listener.
- [`docs/STATION_STATUS_API.md`](docs/STATION_STATUS_API.md) — read-only link/radio status and per-message evidence-trail API.
- [`docs/ARCHITECTURE_SUPPORT.md`](docs/ARCHITECTURE_SUPPORT.md) — x86_64 and arm64 build/test support.
- [`packaging/README.md`](packaging/README.md) — boat Debian packages and systemd units.
- [`docs/OCP_TWO_STATION_LAB.md`](docs/OCP_TWO_STATION_LAB.md) — runbook: two lab Stations from the packages exchanging mail over OCP (lab modem, no radio).
- [`lab/s0-sim/README.md`](lab/s0-sim/README.md) — S0 no-radio channel simulator and the OCP 0.1 prototype (simulator evidence only).
- [`docs/AVAILABLE_MANIFEST_ACCOUNT_CONTRACT.md`](docs/AVAILABLE_MANIFEST_ACCOUNT_CONTRACT.md) — logical Available/account-authorization/retrieval-plan boundary.
- [`docs/testing-hardware-acquisition-plan.md`](docs/testing-hardware-acquisition-plan.md) — staged virtual/bench/RF/maritime validation and hardware-acquisition plan; planning only, not authorization to begin physical-radio Phase 5.

## Upstream policy

Prefer direct use of and contributions to Rhizomatica upstream projects. Maintain OceanMail-specific adapters/configuration here. Keep exact upstream pins and required downstream integration deltas explicit, narrow, auditable, provenance-tracked, and license-preserving. Do not silently fork or copy Mercury implementation into OceanMail product code.

## Current milestone

No-radio STORE / TRANSPORT proof was completed over UUCP through Phase 4I; the Station now runs on OCP only (#93 and the UUCP removal). Since then, merged on `main`: ADR-013 crew-device pairing, device-key tokens and the optional TLS vessel-network listener (#42, #43), account grants from the account holder's mail credential (#44), and per-message submission-account binding with per-account Sent evidence (#52); read-only link/status and evidence-trail API (#39); boat Debian packages and systemd units built for amd64 and arm64 (#38); native arm64 CI for the crate and the full lab stack (#32, #37); the S0 simulator and OCP 0.1 prototype as lab code (#40, #41). The next foundational work is account-scoped Available/retrieval/accounting interfaces, production storage/key separation, scheduling/resource policy, Grid state, relay/gateway implementation, authenticated Station/Server gateway exchange, and broader API capability.

Physical-radio Phase 5 remains held until explicitly authorized with a suitable hardware/test scope. The staged hardware/test plan above defines the current candidate scope but does not itself authorize execution.

The former OceanMail 0.1 communications architecture is preserved in historical repositories and is not inherited into this active Station implementation.

## Quality baseline

[S1 report-only measurement](.quality/README.md) inventories owned source and records lint/types/tests/coverage/security evidence. No diagnostic baseline is established. The exception is [`rust-quality.yml`](.github/workflows/rust-quality.yml), which since #29 (`29a732f`) fails on any `cargo clippy --all-targets` warning or `cargo audit` advisory with no baseline; whether it is a required check is a branch-protection setting. Missing/partial measurements remain unknown, and report-only success is not clean CI. Further retrofit phases require independent review and a separate assignment.


## Source publication and licenses

See [PUBLICATION.md](PUBLICATION.md) for the fresh-history boundary and historical evidence limitations. OceanMail-owned code uses **AGPL-3.0-only**; documentation uses **CC-BY-SA-4.0**. See [LICENSING.md](LICENSING.md), [LICENSE](LICENSE), and [LICENSE-DOCS](LICENSE-DOCS). Third-party terms remain unchanged.
