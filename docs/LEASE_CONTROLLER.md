# Configurable lease controller and ADR-008 follow-on slices

`src/lease.rs` implements a deterministic, in-memory GRID/CONTROL policy module.
`src/classify.rs`, `src/route_admission.rs`, `src/band2_fairness.rs`, and
`src/scheduling_harness.rs` are the follow-on slices described below. All five
are exported by the Station library. Route admission, the lease controller
and Band 2 fair selection are wired into a daemon: `oceanmail-ocp station
--state-db` asks route admission before each call it places (#625, below),
holds one lease per placed call (#643, below), and picks what a placed call
offers with Band 2 fair selection, each queued item classified by its
sender's Station account (`ocp_scheduler.rs`, #645, below). The ADR-008
traffic classification in `classify.rs` is not used by the daemon; only the
scheduling harness runs it.

The initial lease controller and subsequent classification/admission/fairness
modules are present in public source. Track remaining production integration work
in public issues; the implementation and test boundaries below remain explicit.

Authority: [ADR-008](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-008-four-band-scheduling-and-channel-use.md).
Ten/four minutes are arithmetic examples, not selected defaults.
`LeasePolicy::new(duration, control_cap)` requires independent explicit values.
There is no default duration, fixed 40% relationship, or wire constant.
Zero control allowance and a full-lease control allowance are supported;
zero-length leases and caps exceeding their lease are rejected.

## Behavior and caller contract

- Supply monotonic elapsed time from the agreed opportunity start. Delays and
  negotiation/switching/ACK/retry overhead consume the opportunity too.
- Each decision accounts elapsed time since the preceding decision against its
  selected work. Band 1 setup counts toward the normal cap; establishing a route
  does not reset the allowance. Late adapter calls count actual overruns.
- Route setup can use the remaining lease only while separately admitted as
  necessary. Routine Grid/topology manifests and Server-promoted updates use
  normal control (Band 1). Ordinary per-account mail manifests/receipts are a
  different "manifest" in ADR-008/ADR-009 prose and never use this control
  budget — see `classify.rs` below, which makes the two kinds of "manifest"
  distinct closed-set variants instead of one ambiguous label.
- Payload receives all remaining time when no eligible control can run.
  Background has no reservation and runs only when no higher eligible work runs.
- No eligible work releases the ordinary opportunity permanently. Later work
  needs a newly negotiated opportunity, not resurrection of a released lease.
- Emergency returns a handoff to a separate Emergency coordinator, even after
  ordinary expiry. It does not renew the ordinary lease or supply an unlimited
  transmit grant. Its elapsed time does not debit the normal Band 1 cap.
- Backward time is rejected without mutation; repeated timestamps charge nothing.

`EligibleWork` is trusted internal input, not a client/API priority interface.
All flags default false. Before setting them, the caller must validate permission,
capacity-tier eligibility, recipient intent, route usability and Server promotion
where applicable. Necessary route attempts require a separate bounded admission,
progress and backoff policy. Unknown or unvalidated work must remain ineligible.

`Run.max_duration` is an upper bound for the policy turn. An adapter must enforce
safe bounded batches, reserve essential ACK/teardown time, and call again when
work completes or eligibility changes. This module does not interrupt OCP or Mercury,
implement ARQ, inspect payloads, create queues, grant custody, or prove receipt.
It cannot discover an Emergency on another channel. Clock ticks and decisions
are not RF metering evidence.

## Traffic classification (`classify.rs`)

Maps typed traffic — public Grid coordination, ordinary account mail
control/payload, background broadcasts, and already-authorized Emergency —
onto `lease::EligibleWork`. This is the only place Station should construct a
real `EligibleWork`. `WorkKind::Unclassified` and a `ServerPromotedUpdate`
missing its `ServerPromotion` evidence both fail closed to ineligible rather
than defaulting into some band. `AuthorizedEmergency` and `ServerPromotion`
are opaque, non-deserializable marker types: a client-suppliable flag alone
can never confer Band 1 Server promotion or Band 0 Emergency eligibility, and
neither type implements the production authentication/authorization check
itself (there is none yet).

## Bounded route-attempt admission and backoff (`route_admission.rs`)

Tracks, per caller-stable `RouteId`, whether a `NecessaryRouteSetup` attempt
should be admitted at all — separate from `lease.rs`'s per-opportunity time
grant. Consecutive no-progress/false-progress outcomes back off (doubling,
capped, explicit required tuning); real strictly-advancing progress resets
the count; losing a previously-established route grants no amnesty. State is
keyed by `RouteId`, not connection identity, so reconnecting does not reset
allowance. The tracker itself lives in memory; `snapshot`/`restore` and
`scheduler_store.rs` carry it across a process restart (below).

## Band 2 fair selection (`band2_fairness.rs`)

Given an already-admitted/classified candidate list and a `Work::Payload`
turn, selects which items run and in what order, two-level: local-vs-relay
**group** share first (compared by each group's own aggregate decayed
usage, so the number of identities active in a group cannot change its
share), then per-account/per-peer share within whichever group is due
(equal in-group weight, ADR-008's "initial policy"). An idle scope/group
simply never competes, so its capacity is used by whichever scope is
ready, with no separate reallocation step. Usage decays linearly with real
idle time (one nanosecond of accrued weighted usage forgiven per
nanosecond untouched, floored at zero), so a scope that used substantial
airtime long ago and then went idle is not stuck behind smaller,
currently-active competitors forever — real aging, not just "never accrues
more". Within a scope: recipient Available order, with body-before-
attachment enforced even against a misordered `recipient_order`; an
explicit `Measured`/`Estimated` distinction on every item's airtime cost so
a turn's reported `used` total is never reported as fully measured when it
is not. The `FairnessLedger` persists decayed usage across calls (separate
leases), which is what keeps a large backlog or an immediate reconnect from
buying a scope more than its fair share — see the module's own tests for
worked examples, including the exact scenarios an automated PR review
([chatgpt-codex-connector] on
[oceanmail-station#1](https://github.com/OceanMail/oceanmail-station/pull/1))
found broken in an earlier version of this module (flat per-scope
comparison instead of group-then-scope, and usage that never decayed).

## ADR-007 capacity tiers (`capacity_tier.rs`)

Classifies delivered throughput (`ThroughputSample`: bytes actually
delivered over a measured span, not a modem's nominal rate) into ADR-007's
Tiers 0 to 4. The boundaries are an explicit `TierThresholds` input;
`TierThresholds::adr007_initial()` gives the ADR's 0.1/0.3/1/3 kbps.
`TierEstimator` takes the last N samples together (total bytes over total
time). A span with no elapsed time is no evidence: an unmeasured link
classifies to `None`, never to a normal tier.

`TierWeights` turns a tier into scheduler cost: per-tier percentage
multipliers for payload, and a further one for relay work. ADR-007 names no
weighting function, so there is no default; values must be at least 100 %
and must not fall as capacity falls. `tier_allows` defers only background
content, and only in survival mode; everything else stays eligible and is
shaped by cost. ADR-007's survival relay rule needs per-message facts
(reachability, partial transfer, age) this module does not have; the
daemon applies the part it can (below, station #817). Capacity tier never
authorizes transmission or touches Emergency.

## No-radio scheduling harness (`scheduling_harness.rs`)

Explicitly experimental integration/test scaffolding — not referenced from
`main.rs` or the Axum router, and dispatches nothing to a real daemon or
transport. Runs a fixed, fully caller-scripted sequence of ticks against an
injected clock through the real `classify`/`lease`/`route_admission`/
`band2_fairness` APIs (not hand-built shortcuts around them) and produces a
serializable `Trace` (`Trace::to_json`). A scenario may carry a
`capacity_tier_label` string as evidence metadata only; this harness does
not apply `capacity_tier`'s eligibility/cost, so the label records a
scenario author's assumption, not an enforced rule.

Route-setup admission is enforced by the harness itself, not left to a
scenario author to remember: `Tick::route_setup_candidate` names a route,
and `Harness::run` checks `RouteAttemptTracker::admit` for it before
classification; a bare `WorkKind::NecessaryRouteSetup` placed directly in
`Tick::work_kinds` is dropped rather than honored. An earlier version left
this unchecked, so a scenario could show a backed-off route still winning
lease turns — also found by the automated review on
[oceanmail-station#1](https://github.com/OceanMail/oceanmail-station/pull/1),
fixed the same way as the fairness findings above: reproduced first
(`a_backed_off_route_cannot_win_a_lease_turn_either_path`), then corrected.

**Restart through the durable stores (#180, #615).** A scenario can keep
its scheduler and repair state in a SQLite file (`Harness::with_state_store`)
and script a Station restart (`Tick::restart`): a clean stop, or a power cut
that keeps only the last per-change save. Route outcomes and Band 2 charges
go through `DurableScheduler` and repair events through `DurableRepairs`,
and the restart reopens the file the way the daemon does. The restart tests
(`scheduling_harness::tests`) show that no allowance is minted: owed backoff
is still owed after a restart or a power cut, a Band 2 charge survives a
power cut, fairness usage is not forgiven, a repair in backoff resumes in
backoff, and a store that can't be read back is state unknown, never
empty, so nothing is dispatched. This is SIMULATOR evidence on a scripted
clock. The daemon now reads the scheduler store for route admission and
Band 2 selection (#625, #645, below), but not `DurableRepairs` (slice 5,
#16).

## Validation and remaining work

`cargo test --locked` exercises independent durations/caps, setup-to-normal
transition, expiry, unused capacity, zero/full caps, background yielding,
Emergency handoff, early release, monotonic time and overrun accounting
(`lease::tests`); classification fail-closed/evidence-required behavior
(`classify::tests`); repeated failure/expiry/success/false-progress/route-loss/
reconnect backoff (`route_admission::tests`); local-vs-relay and
account/peer fairness, aging, idle-share reuse, body-before-attachment, and
measured-vs-estimated accounting (`band2_fairness::tests`); and end-to-end
composed scenarios covering full-lease route setup with backoff on expiry,
the control cap falling through to a Band 2 selection, early release,
Emergency handoff/return without resetting control accounting, Band 3
yielding, teardown-reserve enforcement, and Server-promotion evidence
(`scheduling_harness::tests`). Tests use a supplied clock; no sleeps or
hardware are required.

STATIC / UNIT is the acceptance class for all five modules. Transport
integration and LIVE / PRODUCT / RF behavior are not established by these
tests; a `scheduling_harness` trace is simulation bookkeeping, not RF
airtime evidence.

Local validation on Rust 1.94.1 (CI pins 1.98.1): `cargo test --locked`
passed all 70 tests. `rustfmt --edition 2021 --check` passed for all five
files; `cargo clippy --all-targets --locked` reported no new warnings from
them. The existing Phase 4J workflow runs the full suite and checks each new
file's format alongside `auth.rs`/`lease.rs`.

## Restart-durable ledgers (`scheduler_store.rs`, `repair_store.rs`)

`RouteAttemptTracker::snapshot`/`restore` and `FairnessLedger::snapshot`/
`restore` detach both trackers from the process's monotonic clock;
`scheduler_store::save`/`load` keep the snapshots in two tables of the
Station's SQLite state database. `save` replaces the whole state in one
transaction (a power cut leaves the old or the new state, never a mix), and
refuses a route or scope listed twice. `load` returns `Corrupt` for any row
it cannot read back exactly; a caller must then treat the state as unknown,
not as empty, since empty history admits every route.

Time the Station spent stopped is credited to no one: owed backoff is owed
again in full from the restore, and fairness usage does not decay while
stopped. A boat's wall clock can be wrong or jump at boot; crediting downtime
from it would end backoff early or forgive usage, which is the fresh
allowance a restart must not mint. Owed backoff is capped at the current
policy's cap on restore. Numbers are stored as decimal text so u64 progress
markers and u128 usage totals round-trip exactly.

**Save on every change (`scheduler_store::DurableScheduler`, #158).** The
wrapper a dispatcher is meant to use. `open` creates the tables if missing,
loads them and restores both trackers; a corrupt store fails with
`Corrupt` instead of starting empty. Every call that changes state saves
before it returns: `record_outcome` after an accepted outcome, and
`select_band2` when a turn selected an item (the only case that charges
usage). `admit` and `used` only read. A call that changes nothing writes
nothing. A failed save is returned as `SchedulerError::Store`, never
dropped: the in-memory state keeps the change (more backoff, more usage
charged, the stricter side), `has_unsaved_changes` reports it, and
`persist` retries. After a failed save `select_band2` returns no selection,
so the caller serves nothing that turn. A refused outcome
(`SchedulerError::Attempt`) changes and saves nothing.

**Delivery-repair store (`repair_store.rs`, #159).** ADR-005 delivery
repair state, one row per logical message: an opaque message identity, a
state name, an epoch, a time and a counter, with no content or addresses.
`DurableRepairs::apply` reads the stored row, applies one `RepairEvent`
and saves the result in one immediate transaction before it returns, so a
restart resumes at the last applied event; an event that changes nothing
writes nothing. Nothing is cached: every read comes from the store. A
failed load or save is returned (`DurableRepairError::Store`) and the store
keeps the previous state, so applying the same event again is safe. A row
that can't be read back exactly is `Corrupt`: that message's state is
unknown, which keeps the source copy and makes no automatic traffic for it,
never a new repair that would re-send. `Delivered` rows are tombstones and
are never deleted; how long they are kept is not decided. The repair policy
is not stored: it comes from the caller at load time.

**At daemon start (`scheduling_state.rs`).** `oceanmail-station` creates
both stores' tables if they are missing and loads each once, then logs one
line: `scheduling_state=readable routes=N fairness_scopes=N repairs=N`, or
`scheduling_state=unknown reason=...` when a load fails. Unknown is never
read as empty. The daemon still starts then, because nothing dispatches
today, and the Postfix observer and status API don't depend on this state.
Failing to create the tables stops the daemon, like any other
state-database error at start. `oceanmail-station` itself acts on none of
the loaded state; the link does, as below.

**Route admission in the link (`ocp_scheduler.rs`, #625, slice 1 of #21).**
`oceanmail-ocp station --state-db PATH` opens a `DurableScheduler` on the
same database (the Station's `OCEANMAIL_STATE_DB`) with the
`OCEANMAIL_ROUTE_BACKOFF_*` settings, keyed by peer name. Before each call
it places, to send or for a due pull, it asks `admit`; a peer backing off
is skipped that pass and logged once with the seconds left. After the call
it records, and saves before going on (Primary's D3 ruling (b): no
`Progress` marker yet): a dial with no session is `NoProgress`; a session
that completed, or in which any item got custody `Stored` either way, is
`RouteEstablished`; any other end is `NoProgress`; a local failure
(`SessionEnd::Io`, a bad queue, no data port) records nothing. A failed
save is logged and retried at the next idle pass, the stricter in-memory
state still in force. If the store can't be read back, the link places no
calls at all and still answers inbound ones (D2); the start-up line says
`route admission: state unknown (...)`. Calls the link answers are not
recorded. Without `--state-db` the link places every due call, as before.
Process tests: `tests/ocp_station_routes.rs`.
`oceanmail-station-doctor` reports a store the link refused, through
`oceanmail-ocp state-check` (#644).

**Lease per call and airtime (`ocp_airtime.rs`, #643, slice 2 of #21).**
With `--state-db`, each call the link places holds one `LeaseController`
on `StationPolicy.lease` (`OCEANMAIL_LEASE_SECS`,
`OCEANMAIL_LEASE_CONTROL_CAP_SECS`), started with the dial and never
rebuilt. Primary's D5 ruling: our calls are metered and enforced, answered
sessions are metered and never refused, and no session is cut
mid-exchange. The dial is `RouteSetup`, bounded overall by the grant
(`StationTnc::dial_within`): each attempt waits at most the smaller of
120 s and the grant left, and no attempt starts once it is spent, so a
dial that runs out of lease never connects. After `CONNECTED` the link
asks for `Payload` on the time since the dial began; `Expired` (a
`CONNECTED` at the very edge of the grant) means no session starts, the link is disconnected, and the
route records `NoProgress` as for a dial with no session. A session that
runs past the lease is logged (`ran Ns past its lease (metered, not
cut)`); the 7200 s after the exchange is the drain bound, not a lease.
Every placed call (dial, session and teardown, failed dials included) and
every answered session (to the end of its teardown) is added to
`ocp_airtime`, one row per UTC day with placed and answered milliseconds,
split at UTC midnight, saved before the next step; a
restart keeps the day's totals and logs them at start. The charge is our
own TX time measured from Mercury's PTT lines (`AirtimeCost::Measured`,
#714), or the wall time (`AirtimeCost::Estimated`) only when the TNC sent
none; each log line says which. The lease itself stays on the wall clock.
Process tests: `tests/ocp_station_routes.rs` and
`tests/ocp_station_ptt_airtime.rs`.

**Band 2 selection (`ocp_scheduler.rs`, #645, slice 3 of #21).** With
`--state-db`, a placed call no longer offers its peer's queue oldest
first: once `CONNECTED`, the lease's `Payload` grant less
`OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS` (30 s) is the budget, and
`DurableScheduler::select_band2` picks and charges the items, saved before
the OFFER. The candidates are the queue's oldest 1000 items, each read once
for its envelope. Each item's scope is its sender's Station account
(Primary's D6 ruling): a sender in a local mail domain is a `Group::Local`
scope per account (lowercase); any other sender is `Group::Relay`, one
scope per sending domain; a null sender or an unreadable envelope goes to
one `Unbound` local scope. An item's cost is its size at the route's
rate, capped at the budget so an item bigger than a whole call still
goes, alone, when its scope is due. The rate is measured (slice 4,
station #805, `src/ocp_throughput.rs`) once a placed call to that peer
has handed items over: item bytes sent over the time from the `items`
phase until the peer's CUSTODY came back, taken together over the last
`OCEANMAIL_TIER_WINDOW_SAMPLES` (5) calls, capped at 10 Mbit/s, saved in
`ocp_route_throughput` before it is used. Until then, or if the samples
can't be read back, it is the estimate, `OCEANMAIL_BAND2_ESTIMATE_BPS`
(1000 bit/s); a lost sample falls back to the estimate, never to a free
cost.
Items not picked stay queued for the next call (no second queue). A failed
save offers nothing that call; the session still pulls. Sessions the link
answers offer their queue oldest first, as before: they hold no lease.
Process tests: `tests/ocp_station_band2.rs` and
`tests/ocp_station_band2_measured.rs`.

**Capacity tiers (station #817, ADR-007).** Each sample is stamped with
the time it was taken (`sampled_at_unix`). A placed call reads its route's
tier from the samples that are fresh (`OCEANMAIL_TIER_SAMPLE_MAX_AGE_SECS`,
6 h) and carry at least `OCEANMAIL_TIER_MIN_SAMPLE_BYTES` (4096) item
bytes, since a small call's span is mostly turnaround, taken together as
`TierEstimator` does, under `OCEANMAIL_TIER_MIN_BPS`. A route with no such
sample, a cleared database or samples that can't be read back give an
unknown tier, which the call applies as survival (Tier 0): an unmeasured
link is never treated as fast, and never as free. The tier then:
- scales each Band 2 item's cost with `OCEANMAIL_TIER_PAYLOAD_PCT`, and
  another Station's mail also with `OCEANMAIL_TIER_RELAY_PCT`, as the
  harness does (`ocp_scheduler::band2_item`);
- in survival, applies ADR-007's survival relay rule
  (`ocp_scheduler::tier_admits`): another Station's mail waits unless it is
  very small (`OCEANMAIL_TIER_SURVIVAL_SMALL_BYTES`, 1024) or stranded,
  queued at least `OCEANMAIL_TIER_SURVIVAL_STRANDED_SECS` (1 day). The
  ADR's other examples (a recipient reachable through this Station, a
  partial transfer, no other route) need facts the daemon doesn't have
  yet, so they don't lift the rule. This Station's own mail, and mail with
  no account binding, always stay eligible; queued mail is ordinary
  payload, which `tier_allows` never defers.
- with an unknown tier, also lets through the oldest items the survival
  rule would hold, until they carry `OCEANMAIL_TIER_MIN_SAMPLE_BYTES` (at
  least one item; `TierGate` in the daemon): only a call that moves that
  much mail makes a sample that counts, so without them a route whose
  queue is relay mail would stay unknown until that mail is stranded,
  after every quiet spell. A measured Tier 0 keeps the rule as written.
- filters before the session's 1000-item limit, so held relay mail at the
  front of a queue never hides the mail behind it.

Mail that waits places no call: the poll calls a peer only when an item
may go under the route's tier (or a pull is due), so held relay mail
alone never keys the radio. The tier applies to placed calls only: on a
call the peer places, this Station answers with what it has queued,
since the peer chose to spend the airtime.

The call's log line names the rate and the tier (`tier 3`, or `tier
unknown, survival applied`) and how many relay items wait. The rate that
costs items still uses every sample in the window. Process test:
`tests/ocp_station_capacity_tier.rs`. Still to come (slice 5 of the
brief): `DurableRepairs`, which needs a receipt recorder first (#16).

Remaining follow-on work, with the open issues. The trackers #7, #19 and
#21 were closed into these on 2026-12-28; the wiring brief (#182) is
[on #21](https://github.com/OceanMail/oceanmail-station/issues/21#issuecomment-7895048985).
- The rest of ADR-007's survival relay rule in the daemon: a recipient
  reachable through this Station, a partial transfer, and no other known
  route. #817 applies the small and stranded examples only.
- Slice 5: repair events (`DurableRepairs`) in the daemon. They need the
  Wharf receipt recorder first (#16).
- What may interrupt a running session, and the cut and resume that
  follow: the write-up #816 (Emergency as the preempt source, ADR-030
  decision 15), which will rewrite the preemption slices #688 and #690.
- Real channel coordination, check-in and bounded single-radio Emergency
  discovery across channels (#20). The harness gates calls on ADR-012
  windows in simulation only (#179, Q25).
- Authorization in `classify.rs`, which still stops short of it (it only
  keeps a client flag from forging Emergency or Server promotion): no
  Station issue. Emergency authorization is superseded, because under
  ADR-030 Emergency is a separate app and never mail. Server-promoted
  control rested on oceanmail-server#3, which is frozen with the old
  Server (#7, closing comment).

Do not recreate any of these trackers'/ledgers' state on reconnect to mint
a fresh allowance. None of the modules do, and their tests assert it.
