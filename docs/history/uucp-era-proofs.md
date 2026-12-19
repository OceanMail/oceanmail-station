# UUCP-era proof phases (history)

Moved verbatim from [`STATION_ARCHITECTURE.md`](../STATION_ARCHITECTURE.md)
(station #166), where they followed Phase 0 under "Proof phases". These
phases were proved while the Station's transport was Taylor UUCP / HERMES,
before OCP. They are kept as history: the transport proofs are not evidence
about the OCP link, and the UUCP tools they name were removed on 2026-12-08.

## Phases 1 to 4I

### Phase 1 — two-station store-forward proof — COMPLETE (UUCP, historical)

Proved Taylor UUCP/HERMES durable job retention, interruption, exact retry, and partial-progress reuse. The canonical Phase 1C `rx_total` parser is now Debian/mawk portable.

### Phase 2 — RFC mail semantics + HERMES compression — COMPLETE (UUCP, historical)

Proved Postfix -> HERMES `uuxcomp` -> Taylor UUCP -> HERMES/Mercury -> `crmail` -> Postfix/mailbox.

Pinned HERMES queue policy currently defaults to a 20,000-byte maximum queued email and 80,000-byte per-host UUCP email queue. Acceptance fixtures must remain aware of those upstream limits.

### Phase 3 — standard mail-client compatibility — COMPLETE

Proved standard SMTP submission and authenticated IMAP retrieval across the complete constrained path.

### Phase 4A — persistent Station foundation — COMPLETE

Rust + SQLite + Axum service, persistent identity, loopback API, Postfix parsing, security gates.

### Phase 4B — real Postfix observation — COMPLETE

Stable Station observation identity over real `postqueue -j` state.

### Phase 4C — durable queue evidence — COMPLETE

Persistent `first_seen`, `queue_state_changed`, `left_postfix_queue`, and `reappeared` events.

A job's recipients are every address Postfix has listed for it: Postfix lists only the recipients it still has to deliver, so a recipient handed on (to the OCP pipe, for one) leaves the listing, and the history keeps it rather than replace the list.

### Phase 4D — autonomous Postfix observer — COMPLETE

Background polling with explicit observer health/failure state; observer failure cannot fabricate an empty queue.

### Phase 4E — deterministic Postfix -> Taylor job correlation — COMPLETE (UUCP, historical; tools removed 2026-12-08)

Postfix authoritative queue ID is carried into an OceanMail-owned HERMES `uuxcomp` boundary; Taylor's own `uux -j` job ID is captured/verified and durably correlated.

### Phase 4F — Taylor caller-attempt evidence — COMPLETE (UUCP, historical; tools removed 2026-12-08)

Historical implementation included in the initial public snapshot.

Proved a real system-level `uucico` caller attempt, exact queued-job snapshot, no-link failure with job retention, conservative process semantics, and restart durability.

### Phase 4G — simulated Mercury progress evidence — COMPLETE (UUCP, historical; tools removed 2026-12-08)

Historical implementation included in the initial public snapshot.

Proved exact mapping -> caller attempt -> measured remote-side Mercury progress, followed by forced link loss with the exact Taylor job retained and no remote mailbox delivery.

### Phase 4H — far-side mailbox receipt evidence — COMPLETE (UUCP, historical; tools removed 2026-12-08)

Historical implementation included in the initial public snapshot.

Accepted verification workstation run proved:

- exact Postfix observation -> exact Taylor job mapping;
- successful system-level `uucico` attempt association;
- 17,076-byte compressed `crmail` payload within pinned HERMES policy;
- actual Station B mailbox presence of the exact RFC `Message-ID` after approximately 350 seconds of simulated transfer;
- Subject, recipient, and deterministic body token verification at Station B;
- Taylor job retirement after successful constrained transfer;
- caller exit 0 recorded separately from receipt evidence;
- `remote_mailbox_receipt_observed` persisted only after far-side mailbox verification;
- durable receipt mapping across Station restart;
- no physical radio usage.

### Phase 4I — returned receipt evidence — COMPLETE (UUCP, historical; tools removed 2026-12-08)

Historical implementation included in the initial public snapshot.

Phase 4I removes the origin's dependence on omniscient direct access to the far-side mailbox for sender-visible returned evidence. The accepted no-radio chain proves:

1. Station B creates a compact versioned receipt only after exact far-side mailbox proof;
2. that receipt identifies/correlates the original message/observation identity;
3. the receipt is queued as its own exact Taylor B -> A job;
4. reciprocal work waits for both Mercury to return to `LISTENING` and HERMES to reach explicit cleanup-complete boundaries;
5. the receipt traverses the same constrained HERMES/Mercury path and arrives byte-identical at Station A;
6. Station A validates/correlates the returned artifact to the original message/job;
7. only then is `returned_remote_receipt_observed` persisted;
8. the evidence survives Station restart.

Accepted source head is `563bf08ea2d06f478db5f559c499d88c70c15eca`; accepted self-hosted run is `34517583360`. The returned receipt is 264 bytes with SHA-256 `81516f76ed78ec0872f74333e2c5a7539a8061c878f9093a6262bffae6be6755`. Trust remains `lab_peer_transport_unverified`.

This completes the current no-radio STORE / TRANSPORT evidence chain through returned sender-visible laboratory receipt without claiming production cryptographic trust.
