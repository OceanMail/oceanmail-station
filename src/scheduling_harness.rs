//! No-radio scheduling harness (ADR-008 follow-on): a deterministic,
//! fake-clock adapter that ties `classify`, `route_admission`,
//! `band2_fairness` and `lease::LeaseController` together for
//! scenario-driven exercise and machine-readable evidence.
//!
//! **Explicitly experimental.** This module is never referenced from
//! `main.rs` or the Axum router, and nothing here dispatches to a real
//! daemon, transport, or RF adapter. A scenario is a fixed sequence of
//! synthetic ticks against an injected `Duration` clock; every tick's
//! demand is scripted by the caller, never observed from real queues or
//! real time. Selected/measured durations in a produced `Trace` are
//! simulation bookkeeping, not RF airtime evidence — do not describe a
//! run of this harness as transport, throughput, or scheduler field
//! evidence (see AGENTS.md's evidence-truthfulness rules).
//!
//! A scenario carries a `capacity_tier_label` as evidence metadata echoed
//! into the trace. On its own the label is only a scenario author's
//! assumption, not an enforced rule.
//!
//! ## ADR-007 capacity tiers (station #178)
//!
//! A scenario may also configure real tiers with
//! [`Harness::with_capacity_tiers`]: `capacity_tier::TierThresholds`,
//! `TierWeights` and an estimator window. Each tick's scripted
//! [`Tick::throughput`] samples go into the real `TierEstimator`, and the
//! tier it derives is applied that tick:
//! - Eligibility: `capacity_tier::tier_allows` runs on every classified
//!   candidate, so survival defers Background work only. Band 1 control,
//!   route setup, ordinary mail and Emergency stay eligible.
//! - Cost: each Band 2 item's airtime is replaced by
//!   `TierWeights::scaled` (relay items are those in `Group::Relay`)
//!   before `band2_fairness::select_band2` sees it, keeping whether it was
//!   measured or estimated.
//! - Unknown: until a sample with elapsed time arrives, the tier is unknown.
//!   The trace reports it as unknown (`capacity_tier: null`) and the harness
//!   applies the survival tier, the most conservative one, rather than
//!   treating an unmeasured link as normal.
//!
//! The samples are scripted. Derived tiers, scaled costs and selections are
//! SIMULATOR bookkeeping, not throughput, airtime or RF evidence. Not
//! modelled: measuring throughput from OCP (station #19), ADR-007's
//! per-message survival relay rule, and daemon wiring.
//!
//! Each tick's `WorkKind`s are run through the real `classify::classify`,
//! not hand-built `TrafficClass` values, so this harness actually
//! exercises the classification boundary rather than assuming its
//! correctness. Likewise `Work::Payload` turns are handed to the real
//! `band2_fairness::select_band2`, and any tick scripted as concluding a
//! route-setup attempt reports its outcome to the real
//! `route_admission::RouteAttemptTracker`, exactly as
//! `route_admission`'s own module docs require of an adapter.
//!
//! Necessary route setup is admission-checked *by the harness itself*, not
//! left to scenario authors to remember: `Tick::route_setup_candidate`
//! names a `RouteId`, `run` consults `RouteAttemptTracker::admit` for it
//! before classification, and a bare `WorkKind::NecessaryRouteSetup` placed
//! directly in `Tick::work_kinds` is dropped rather than honored — the only
//! way to reach that classification is the checked field. A backed-off
//! route therefore cannot win a lease turn through this harness no matter
//! what a scenario scripts.
//!
//! An adapter is also responsible for safe bounded batches and reserving
//! essential ACK/teardown time out of a granted `Work::Payload` turn
//! (`docs/LEASE_CONTROLLER.md`); this harness does that via
//! `teardown_reserve`, and never hands `band2_fairness` more than
//! `max_duration - teardown_reserve` as spendable budget.
//!
//! ## OCP session interrupt and resume (station #160, a slice of #21)
//!
//! A tick may also script one [`OcpEvent`]: a session start, a link drop,
//! or a resume. The harness keeps an in-memory model of one sender's OCP
//! outbound queue and the receiving peer's durable store, and reports each
//! event as OCP custody outcomes using the real `oceanmail_ocp` types
//! (`wire::WantEntry`, `wire::Range`, `wire::CustodyStatus`,
//! `session::SessionEnd`).
//!
//! What is modelled:
//! - A start or resume only moves bytes when the lease grants
//!   `Work::Payload` that tick; otherwise it is recorded as not granted and
//!   nothing changes.
//! - Each session offers every queued item that has no custody yet. The
//!   receiver wants each item from the bytes it already holds durably
//!   (`Range { start: held, length: 0 }`, spec §3), so a resume continues
//!   from the stored offset and never sends a byte twice.
//! - The scripted byte budget is carried item by item. Items the receiver
//!   already holds complete get `CustodyStatus::Stored` at the start of a
//!   session and are not wanted. Items completed during a session get
//!   `Stored` only when every wanted byte has moved (the sender's END), so
//!   an item that completes while another is still partial stays queued
//!   with no custody, and a drop leaves it for the next session to settle.
//!   An item leaves the queue once it has custody.
//! - A link drop ends the open session with `SessionEnd::LinkClosed`. Items
//!   without custody stay queued (custody `None`, offered again next
//!   session) and the receiver keeps its partial bytes, as
//!   `ocp::session` does.
//! - Enqueueing is idempotent per item id: an item already queued or
//!   already in custody is never queued a second time, so a resume cannot
//!   duplicate a payload in the queue. Re-enqueueing a known id with a
//!   different size is refused (`Enqueue::Refused`) and changes nothing,
//!   as `ocp::session` refuses an entry that differs from the one it holds.
//! - Scripted misuse panics as a scenario bug: `Start` only before the
//!   first session or after one completed, `Resume` only after a drop, and
//!   `LinkDrop` only while a session is open. A drop always ends the
//!   session in phase `"items"`, the phase `ocp::session` reports while
//!   item data moves; the want and custody phases are not modelled.
//!
//! What is **not** modelled: wire framing, fingerprints and their
//! verification (so `Mismatch` and `Refused` never occur here), the real
//! `ocp::store` or spool directories, PROGRESS timing, guard timeouts,
//! ERROR messages, the return direction of a 0.2 two-way call, Mercury or
//! any TNC, daemon wiring, receipts and Band 2 sealing. The byte budget is
//! scripted simulation bookkeeping, not airtime or throughput evidence, and
//! `Stored` here means only that the modelled peer holds every byte, never
//! delivery (ADR-005).

use crate::band2_fairness::{
    self, AirtimeCost, FairnessLedger, Group, Item as Band2Item, Selection, SelectionPolicy,
};
use crate::capacity_tier::{
    self, CapacityTier, ThroughputSample, TierEstimator, TierPolicyError, TierThresholds,
    TierWeights,
};
use crate::classify::{self, AuthorizedEmergency, Candidate, ServerPromotion, WorkKind};
use crate::lease::{Decision, LeaseController, LeasePolicy, Work};
use crate::ocp::session::SessionEnd;
use crate::ocp::wire::{CustodyStatus, Range, WantEntry};
use crate::route_admission::{
    Admission, AttemptOutcome, AttemptPolicy, RouteAttemptTracker, RouteId,
};
use serde::Serialize;
use std::collections::HashMap;
use std::time::Duration;

/// One synthetic tick's demand. Entirely caller-scripted.
///
/// `WorkKind::NecessaryRouteSetup` placed directly in `work_kinds` is
/// ignored by `Harness::run` — see `route_setup_candidate`, the only
/// admission-checked path to that classification.
#[derive(Default)]
pub struct Tick {
    pub elapsed: Duration,
    pub work_kinds: Vec<(WorkKind, Option<ServerPromotion>)>,
    pub emergency: Option<AuthorizedEmergency>,
    pub band2_items: Vec<Band2Item>,
    /// Name a route here to attempt necessary setup for it this tick.
    /// `Harness::run` checks `RouteAttemptTracker::admit` for this
    /// `RouteId` before classification and only then presents
    /// `WorkKind::NecessaryRouteSetup` as eligible; a backed-off route is
    /// silently not classified, exactly as a real caller must gate it
    /// (`route_admission` module docs) — but enforced here instead of left
    /// to the scenario author to remember.
    pub route_setup_candidate: Option<RouteId>,
    /// If this tick concludes an admitted route-setup attempt (by success,
    /// failure, or the lease expiring while it was active), the scenario
    /// must say what happened so `route_admission` accounting reflects
    /// reality instead of silently assuming success. Keyed by the same
    /// `RouteId` as `route_setup_candidate`/`Harness::admit_route`.
    pub route_outcome: Option<(RouteId, AttemptOutcome)>,
    /// One scripted OCP session event this tick. See [`OcpEvent`].
    pub ocp: Option<OcpEvent>,
    /// Scripted delivered-throughput samples, recorded into the tier
    /// estimator at the start of this tick. Ignored unless the harness was
    /// built [`Harness::with_capacity_tiers`].
    pub throughput: Vec<ThroughputSample>,
}

/// A scripted OCP session event (station #160). Byte budgets are
/// simulation bookkeeping, never airtime evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OcpEvent {
    /// A new session, before any session ran or after one completed:
    /// offer every queued item and carry up to `bytes` bytes of item data
    /// this tick. Moves nothing unless the lease grants `Work::Payload`.
    /// Panics while a session is open or after a drop (use `Resume`).
    Start { bytes: u64 },
    /// The link drops. The open session ends `LinkClosed`; the receiver
    /// keeps the bytes it holds and items without custody stay queued.
    /// Panics if no session is open.
    LinkDrop,
    /// A later session after a drop: offer again, the receiver wants each
    /// item from its stored offset, and carry up to `bytes` bytes. Panics
    /// if no session has dropped yet or one is still open.
    Resume { bytes: u64 },
}

/// Result of [`Harness::enqueue_ocp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Enqueue {
    Queued,
    /// The item is already waiting in the queue; nothing was added.
    AlreadyQueued,
    /// The peer already gave custody for the item; nothing was added.
    AlreadyStored,
    /// The id is known with a different size; nothing was added or
    /// changed. Mirrors `CustodyStatus::Refused` for an entry that differs
    /// from the one already held.
    Refused,
}

/// One item's custody outcome in a session, by item id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OcpItemOutcome {
    pub item: String,
    /// Offset the receiver's WANT started from (bytes already held).
    pub want_from: u64,
    /// Item bytes sent in this tick.
    pub bytes_sent: u64,
    /// Bytes the receiver holds durably after this tick.
    pub held: u64,
    /// `None`: no custody record; the item stays queued.
    pub custody: Option<CustodyStatus>,
}

/// What one scripted OCP event did, as OCP custody outcomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OcpOutcome {
    /// `start`, `link_drop` or `resume`.
    pub event: &'static str,
    /// Whether the lease granted `Work::Payload` for a start or resume.
    /// Always false for a link drop.
    pub granted: bool,
    /// Items offered (start and resume) or left without custody when the
    /// link dropped.
    pub items: Vec<OcpItemOutcome>,
    /// The receiver's WANT for this session, as the real wire type.
    #[serde(skip)]
    pub wants: Vec<WantEntry>,
    /// How the session ended this tick; `None` while it is still open or
    /// when nothing ran.
    pub end: Option<SessionEnd>,
    /// Items left in the sender's queue after this tick.
    pub queued_after: usize,
}

#[derive(Debug, Clone)]
struct QueuedItem {
    id: String,
    size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Never,
    Open,
    Dropped,
    Closed,
}

/// In-memory sender queue plus receiver store. See the module docs for
/// what this does and does not model.
#[derive(Debug)]
struct OcpModel {
    queue: Vec<QueuedItem>,
    /// Bytes the receiver holds durably, per item id.
    held: HashMap<String, u64>,
    stored: Vec<String>,
    /// Size of every id ever enqueued, to refuse a differing re-enqueue.
    sizes: HashMap<String, u64>,
    session: SessionState,
}

impl OcpModel {
    fn new() -> Self {
        Self {
            queue: Vec::new(),
            held: HashMap::new(),
            stored: Vec::new(),
            sizes: HashMap::new(),
            session: SessionState::Never,
        }
    }

    fn enqueue(&mut self, id: &str, size: u64) -> Enqueue {
        match self.sizes.get(id) {
            Some(&known) if known != size => return Enqueue::Refused,
            Some(_) => {}
            None => {
                self.sizes.insert(id.to_string(), size);
            }
        }
        if self.stored.iter().any(|s| s == id) {
            return Enqueue::AlreadyStored;
        }
        if self.queue.iter().any(|q| q.id == id) {
            return Enqueue::AlreadyQueued;
        }
        self.queue.push(QueuedItem {
            id: id.to_string(),
            size,
        });
        Enqueue::Queued
    }

    fn held(&self, id: &str) -> u64 {
        self.held.get(id).copied().unwrap_or(0)
    }

    /// Run (or continue) a session carrying up to `budget` item bytes.
    ///
    /// As in `ocp::session`, the receiver gives CUSTODY for items it already
    /// holds complete before its WANT (and does not want them), but CUSTODY
    /// for items completed in this session only after the sender's END, which
    /// follows the last wanted byte. So an item that completes while another
    /// is still partial gets no custody yet and stays queued; if the link
    /// drops, the next session settles it as already held.
    fn transfer(&mut self, event: &'static str, budget: u64) -> OcpOutcome {
        let mut remaining = budget;
        let mut items = Vec::with_capacity(self.queue.len());
        let mut wants = Vec::with_capacity(self.queue.len());

        for (index, q) in self.queue.iter().enumerate() {
            let want_from = self.held(&q.id).min(q.size);
            if want_from == q.size {
                // Already held complete: CUSTODY before WANT, not wanted.
                items.push(OcpItemOutcome {
                    item: q.id.clone(),
                    want_from,
                    bytes_sent: 0,
                    held: want_from,
                    custody: Some(CustodyStatus::Stored),
                });
                continue;
            }
            wants.push(WantEntry {
                index: index as u64,
                ranges: vec![Range {
                    start: want_from,
                    length: 0,
                }],
            });
            let send = (q.size - want_from).min(remaining);
            remaining -= send;
            let held = want_from + send;
            self.held.insert(q.id.clone(), held);
            items.push(OcpItemOutcome {
                item: q.id.clone(),
                want_from,
                bytes_sent: send,
                held,
                custody: None,
            });
        }

        // END follows the last wanted byte; only then does the receiver send
        // CUSTODY for the items completed in this session.
        let ended = items.iter().all(|o| {
            let size = self.queue.iter().find(|q| q.id == o.item).map(|q| q.size);
            Some(o.held) == size
        });
        if ended {
            for outcome in &mut items {
                outcome.custody = Some(CustodyStatus::Stored);
            }
        }

        for outcome in &items {
            if outcome.custody == Some(CustodyStatus::Stored) {
                self.stored.push(outcome.item.clone());
            }
        }
        self.queue.retain(|q| !self.stored.contains(&q.id));

        let end = if self.queue.is_empty() {
            self.session = SessionState::Closed;
            Some(SessionEnd::Complete)
        } else {
            self.session = SessionState::Open;
            None
        };

        OcpOutcome {
            event,
            granted: true,
            items,
            wants,
            end,
            queued_after: self.queue.len(),
        }
    }

    fn link_drop(&mut self) -> OcpOutcome {
        assert_eq!(
            self.session,
            SessionState::Open,
            "scenario drops the link with no OCP session open"
        );
        self.session = SessionState::Dropped;
        let end = Some(SessionEnd::LinkClosed { phase: "items" });
        let items = self
            .queue
            .iter()
            .map(|q| {
                let held = self.held(&q.id);
                OcpItemOutcome {
                    item: q.id.clone(),
                    want_from: held,
                    bytes_sent: 0,
                    held,
                    custody: None,
                }
            })
            .collect();
        OcpOutcome {
            event: "link_drop",
            granted: false,
            items,
            wants: Vec::new(),
            end,
            queued_after: self.queue.len(),
        }
    }

    fn not_granted(&self, event: &'static str) -> OcpOutcome {
        OcpOutcome {
            event,
            granted: false,
            items: Vec::new(),
            wants: Vec::new(),
            end: None,
            queued_after: self.queue.len(),
        }
    }

    fn apply(&mut self, event: OcpEvent, payload_granted: bool) -> OcpOutcome {
        match event {
            OcpEvent::Start { bytes } => {
                assert!(
                    matches!(self.session, SessionState::Never | SessionState::Closed),
                    "scenario starts an OCP session while one is open or after a drop \
                     (session {:?}); use Resume after a drop",
                    self.session
                );
                if payload_granted {
                    self.transfer("start", bytes)
                } else {
                    self.not_granted("start")
                }
            }
            OcpEvent::Resume { bytes } => {
                assert_eq!(
                    self.session,
                    SessionState::Dropped,
                    "scenario resumes an OCP session that did not drop"
                );
                if payload_granted {
                    self.transfer("resume", bytes)
                } else {
                    self.not_granted("resume")
                }
            }
            OcpEvent::LinkDrop => self.link_drop(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TraceEvent {
    pub tick: usize,
    pub elapsed_ms: u64,
    pub decision: String,
    pub max_duration_ms: Option<u64>,
    pub teardown_reserved_ms: u64,
    pub band2_selected: Vec<String>,
    pub band2_used_ms: u64,
    pub band2_any_estimated: bool,
    pub control_used_ms: u64,
    pub route_outcome_note: Option<String>,
    pub ocp: Option<OcpOutcome>,
    /// ADR-007 tier number the estimator derived this tick; `None` when no
    /// tiers are configured or no sample has elapsed time yet (unknown).
    pub capacity_tier: Option<u8>,
    /// Tier number actually applied: the derived tier, or 0 (survival) for
    /// an unknown tier. `None` when no tiers are configured.
    pub capacity_tier_applied: Option<u8>,
    /// Delivered bits per second over the estimator window, if known.
    pub delivered_bps: Option<u64>,
    /// Whether `tier_allows` deferred any Background candidate this tick.
    pub background_deferred: bool,
    /// Band 2 cost per item offered to selection, in ms (tier-scaled when
    /// tiers are configured).
    pub band2_costs_ms: Vec<(String, u64)>,
}

#[derive(Debug, Serialize)]
pub struct Trace {
    pub capacity_tier_label: &'static str,
    pub events: Vec<TraceEvent>,
}

impl Trace {
    /// Machine-readable rendering (ADR-008 acceptance: "Produce
    /// machine-readable traces"). Never fails on well-formed `Trace` data;
    /// falls back to an empty array only if serialization itself errors,
    /// which does not happen for this plain-data shape.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "[]".to_string())
    }
}

fn ms(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

/// Experimental no-radio scheduling adapter. See module docs: not wired to
/// any daemon or transport, and produces no production dispatch.
pub struct Harness {
    lease: LeaseController,
    band2_ledger: FairnessLedger,
    band2_policy: SelectionPolicy,
    routes: RouteAttemptTracker,
    teardown_reserve: Duration,
    ocp: OcpModel,
    tiers: Option<(TierEstimator, TierWeights)>,
}

impl Harness {
    pub fn new(
        lease_policy: LeasePolicy,
        band2_policy: SelectionPolicy,
        route_policy: AttemptPolicy,
        teardown_reserve: Duration,
    ) -> Self {
        Self {
            lease: LeaseController::new(lease_policy),
            band2_ledger: FairnessLedger::new(),
            band2_policy,
            routes: RouteAttemptTracker::new(route_policy),
            teardown_reserve,
            ocp: OcpModel::new(),
            tiers: None,
        }
    }

    /// Apply ADR-007 capacity tiers from scripted throughput (station #178).
    /// `window` is the estimator's sample window.
    pub fn with_capacity_tiers(
        mut self,
        thresholds: TierThresholds,
        weights: TierWeights,
        window: usize,
    ) -> Result<Self, TierPolicyError> {
        self.tiers = Some((TierEstimator::new(thresholds, window)?, weights));
        Ok(self)
    }

    /// Put one OCP mail item in the modelled outbound queue. Idempotent per
    /// `id`: an item already queued or already in custody is not added
    /// again, so no payload is ever queued twice. A known id with a
    /// different size is refused and nothing changes.
    pub fn enqueue_ocp(&mut self, id: &str, size: u64) -> Enqueue {
        self.ocp.enqueue(id, size)
    }

    /// Item ids waiting in the modelled OCP queue, in order.
    pub fn ocp_queued(&self) -> Vec<String> {
        self.ocp.queue.iter().map(|q| q.id.clone()).collect()
    }

    /// Whether a necessary-route-setup attempt for `route` may be presented
    /// as eligible this tick. A scenario should gate its own
    /// `WorkKind::NecessaryRouteSetup` entries on this, exactly as a real
    /// caller must (see `route_admission` module docs).
    pub fn admit_route(&self, route: &str, now: Duration) -> Admission {
        self.routes.admit(route, now)
    }

    pub fn control_used(&self) -> Duration {
        self.lease.control_used()
    }

    /// Run a fixed, caller-scripted scenario to completion and return its
    /// machine-readable trace. Nothing here reads real time or real state.
    pub fn run(&mut self, capacity_tier_label: &'static str, ticks: Vec<Tick>) -> Trace {
        let mut events = Vec::with_capacity(ticks.len());

        for (index, tick) in ticks.into_iter().enumerate() {
            let elapsed = tick.elapsed;

            // ADR-007: derive this tick's tier from the scripted samples.
            // An unknown tier is reported as unknown and applied as
            // survival, never as a normal link.
            let mut derived: Option<CapacityTier> = None;
            let mut delivered_bps = None;
            if let Some((estimator, _)) = self.tiers.as_mut() {
                for sample in &tick.throughput {
                    estimator.record(*sample);
                }
                derived = estimator.tier();
                delivered_bps = estimator.delivered_bps();
            }
            let applied = self
                .tiers
                .as_ref()
                .map(|_| derived.unwrap_or(CapacityTier::Survival));
            let mut background_deferred = false;

            let mut candidates: Vec<Candidate> = tick
                .work_kinds
                .iter()
                // A bare NecessaryRouteSetup here is never honored — see
                // `Tick::route_setup_candidate`, the only checked path.
                .filter(|(kind, _)| !matches!(kind, WorkKind::NecessaryRouteSetup))
                .filter_map(|(kind, promotion)| classify::classify(kind, promotion.as_ref()).ok())
                .filter(|class| {
                    let allowed = applied.is_none_or(|t| capacity_tier::tier_allows(t, *class));
                    background_deferred |= !allowed;
                    allowed
                })
                .map(Candidate::Classified)
                .collect();
            if let Some(route) = &tick.route_setup_candidate {
                if matches!(self.admit_route(route, elapsed), Admission::Admit) {
                    if let Ok(class) = classify::classify(&WorkKind::NecessaryRouteSetup, None) {
                        // tier_allows never defers route setup; checked
                        // anyway so the rule lives in one place.
                        if applied.is_none_or(|t| capacity_tier::tier_allows(t, class)) {
                            candidates.push(Candidate::Classified(class));
                        }
                    }
                }
            }
            if let Some(evidence) = tick.emergency {
                candidates.push(Candidate::Emergency(evidence));
            }
            let eligible = classify::eligible_work(&candidates);

            let decision = self.lease.decide(elapsed, eligible);

            let mut event = TraceEvent {
                tick: index,
                elapsed_ms: ms(elapsed),
                decision: String::new(),
                max_duration_ms: None,
                teardown_reserved_ms: 0,
                band2_selected: Vec::new(),
                band2_used_ms: 0,
                band2_any_estimated: false,
                control_used_ms: ms(self.lease.control_used()),
                route_outcome_note: None,
                ocp: None,
                capacity_tier: derived.map(CapacityTier::number),
                capacity_tier_applied: applied.map(CapacityTier::number),
                delivered_bps,
                background_deferred,
                band2_costs_ms: Vec::new(),
            };
            let payload_granted = matches!(
                decision,
                Ok(Decision::Run {
                    work: Work::Payload,
                    ..
                })
            );

            match decision {
                Ok(Decision::Run { work, max_duration }) => {
                    event.decision = format!("{work:?}");
                    event.max_duration_ms = Some(ms(max_duration));

                    if work == Work::Payload && !tick.band2_items.is_empty() {
                        let reserve = self.teardown_reserve.min(max_duration);
                        let usable = max_duration - reserve;
                        event.teardown_reserved_ms = ms(reserve);

                        let mut items = tick.band2_items;
                        if let (Some((_, weights)), Some(tier)) = (self.tiers.as_ref(), applied) {
                            for item in &mut items {
                                let relay = item.scope.group == Group::Relay;
                                item.cost = match item.cost {
                                    AirtimeCost::Measured(d) => {
                                        AirtimeCost::Measured(weights.scaled(d, tier, relay))
                                    }
                                    AirtimeCost::Estimated(d) => {
                                        AirtimeCost::Estimated(weights.scaled(d, tier, relay))
                                    }
                                };
                            }
                        }
                        event.band2_costs_ms = items
                            .iter()
                            .map(|i| (i.id.clone(), ms(i.cost.duration())))
                            .collect();

                        let Selection {
                            selected,
                            used,
                            any_estimated,
                        } = band2_fairness::select_band2(
                            &mut self.band2_ledger,
                            &self.band2_policy,
                            elapsed,
                            items,
                            usable,
                        );
                        event.band2_selected = selected;
                        event.band2_used_ms = ms(used);
                        event.band2_any_estimated = any_estimated;
                    }
                }
                Ok(Decision::Emergency) => event.decision = "Emergency".to_string(),
                Ok(Decision::Release) => event.decision = "Release".to_string(),
                Ok(Decision::Expired) => event.decision = "Expired".to_string(),
                Err(err) => event.decision = format!("Error({err:?})"),
            }

            if let Some((route, outcome)) = tick.route_outcome {
                event.route_outcome_note = Some(format!("{route}:{outcome:?}"));
                // A tick that scripts a route outcome without the lease
                // actually having run RouteSetup this tick is a scenario
                // authoring bug; recording is unconditional so the trace
                // still shows exactly what was asserted, and the result is
                // still checked here so a broken scenario fails loudly.
                self.routes
                    .record_outcome(route, elapsed, outcome)
                    .expect("scenario route outcome must be chronologically valid");
            }

            if let Some(ocp_event) = tick.ocp {
                event.ocp = Some(self.ocp.apply(ocp_event, payload_granted));
            }

            events.push(event);
        }

        Trace {
            capacity_tier_label,
            events,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::band2_fairness::{AirtimeCost, Group, Item, ItemKind, Scope};

    fn harness(lease_ms: u64, cap_ms: u64, teardown_ms: u64) -> Harness {
        Harness::new(
            LeasePolicy::new(
                Duration::from_millis(lease_ms),
                Duration::from_millis(cap_ms),
            )
            .unwrap(),
            SelectionPolicy::new(1, 1, 10).unwrap(),
            AttemptPolicy::new(Duration::from_millis(50), Duration::from_millis(500)).unwrap(),
            Duration::from_millis(teardown_ms),
        )
    }

    fn tick(elapsed_ms: u64) -> Tick {
        Tick {
            elapsed: Duration::from_millis(elapsed_ms),
            ..Default::default()
        }
    }

    fn body_item(id: &str, cost_ms: u64) -> Item {
        Item {
            id: id.to_string(),
            scope: Scope {
                group: Group::Local,
                identity: "acct-a".to_string(),
            },
            message_id: id.to_string(),
            kind: ItemKind::Body,
            cost: AirtimeCost::Measured(Duration::from_millis(cost_ms)),
            recipient_order: 0,
            important: false,
            body_already_present: false,
        }
    }

    #[test]
    fn full_lease_necessary_route_setup_then_backoff_on_expiry() {
        let mut h = harness(1_000, 400, 50);
        let route: RouteId = "dest-a".to_string();
        assert_eq!(h.admit_route(&route, Duration::ZERO), Admission::Admit);

        let mut t0 = tick(0);
        t0.route_setup_candidate = Some(route.clone());
        let mut t1 = tick(1_000);
        t1.route_setup_candidate = Some(route.clone());
        t1.route_outcome = Some((route.clone(), AttemptOutcome::NoProgress));

        let trace = h.run("normal-tier3", vec![t0, t1]);
        assert_eq!(trace.events[0].decision, "RouteSetup");
        assert_eq!(trace.events[0].max_duration_ms, Some(1_000));
        assert_eq!(trace.events[1].decision, "Expired");

        assert!(matches!(
            h.admit_route(&route, Duration::from_millis(1_000)),
            Admission::Deny { .. }
        ));
    }

    // Codex review finding on this PR: a tick could set
    // `WorkKind::NecessaryRouteSetup` directly in `work_kinds`, which
    // `classify::classify` accepts unconditionally — `run` never consulted
    // `RouteAttemptTracker` for it, so a route already backed off by a
    // prior `NoProgress` outcome could still win another full `RouteSetup`
    // lease turn. This reproduces exactly that attempted bypass (both via
    // the raw `work_kinds` entry and via the checked
    // `route_setup_candidate` field) within one still-active lease (a very
    // long lease duration keeps `LeaseController` itself out of the way, so
    // only the route-admission enforcement under test decides the outcome)
    // and confirms both are refused.
    #[test]
    fn a_backed_off_route_cannot_win_a_lease_turn_either_path() {
        // Every tick also carries a harmless GridDiscovery candidate so the
        // lease never hits "nothing eligible" (which releases permanently
        // for the rest of the lease, per `lease::LeaseController`). That
        // keeps the assertions below driven purely by whether
        // NecessaryRouteSetup was (correctly) filtered out: if the bypass
        // this test targets were still open, `decide` would see
        // `necessary_route_setup: true` and grant `RouteSetup` ahead of
        // `Control` regardless of GridDiscovery also being eligible —
        // lease.rs checks route setup first.
        let mut h = harness(1_000_000, 400_000, 0);
        let route: RouteId = "dest-a".to_string();

        let mut setup = tick(0);
        setup.route_setup_candidate = Some(route.clone());
        let mut fail = tick(100);
        fail.work_kinds.push((WorkKind::GridDiscovery, None));
        fail.route_outcome = Some((route.clone(), AttemptOutcome::NoProgress));

        let mut bypass_attempt = tick(120);
        bypass_attempt
            .work_kinds
            .push((WorkKind::GridDiscovery, None));
        bypass_attempt
            .work_kinds
            .push((WorkKind::NecessaryRouteSetup, None));
        let mut checked_attempt = tick(120);
        checked_attempt
            .work_kinds
            .push((WorkKind::GridDiscovery, None));
        checked_attempt.route_setup_candidate = Some(route.clone());

        let trace = h.run(
            "normal-tier3",
            vec![setup, fail, bypass_attempt, checked_attempt],
        );
        assert_eq!(trace.events[0].decision, "RouteSetup");
        assert!(matches!(
            h.admit_route(&route, Duration::from_millis(120)),
            Admission::Deny { .. }
        ));
        assert_eq!(
            trace.events[2].decision, "Control",
            "a bare WorkKind::NecessaryRouteSetup in work_kinds must never be honored \
             (a fixed harness falls through to the other eligible work, GridDiscovery, \
             instead of granting RouteSetup)"
        );
        assert_eq!(
            trace.events[3].decision, "Control",
            "the checked path must also refuse a still-backed-off route"
        );
    }

    #[test]
    fn control_cap_then_falls_through_to_payload_with_band2_selection() {
        let mut h = harness(100, 40, 5);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::GridDiscovery, None));
        t0.work_kinds.push((WorkKind::AccountMailControl, None));
        t0.band2_items = vec![body_item("m1", 10)];

        let mut t1 = tick(40);
        t1.work_kinds.push((WorkKind::GridDiscovery, None));
        t1.work_kinds.push((WorkKind::AccountMailControl, None));
        t1.band2_items = vec![body_item("m2", 10)];

        let trace = h.run("normal-tier3", vec![t0, t1]);
        assert_eq!(trace.events[0].decision, "Control");
        assert_eq!(trace.events[0].max_duration_ms, Some(40));
        assert!(trace.events[0].band2_selected.is_empty());

        assert_eq!(trace.events[1].decision, "Payload");
        assert_eq!(trace.events[1].max_duration_ms, Some(60));
        assert_eq!(trace.events[1].teardown_reserved_ms, 5);
        assert_eq!(trace.events[1].band2_selected, vec!["m2"]);
    }

    #[test]
    fn nothing_eligible_releases_before_lease_duration() {
        let mut h = harness(1_000, 400, 0);
        let trace = h.run("normal-tier3", vec![tick(0)]);
        assert_eq!(trace.events[0].decision, "Release");
        assert!(trace.events[0].elapsed_ms < 1_000);
    }

    #[test]
    fn emergency_handoff_and_return_preserves_control_accounting() {
        let mut h = harness(1_000, 400, 0);

        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut t1 = tick(30);
        t1.emergency = Some(AuthorizedEmergency::already_authorized_elsewhere());
        let mut t2 = tick(200);
        t2.emergency = Some(AuthorizedEmergency::already_authorized_elsewhere());
        let mut t3 = tick(250);
        t3.work_kinds.push((WorkKind::GridDiscovery, None));

        let trace = h.run("normal-tier3", vec![t0, t1, t2, t3]);
        assert_eq!(trace.events[0].decision, "Control");
        assert_eq!(trace.events[1].decision, "Emergency");
        assert_eq!(trace.events[2].decision, "Emergency");
        assert_eq!(trace.events[3].decision, "Control");

        // Only the real Band 1 occupancy (0..30ms) counts; the Emergency
        // detour (30..250ms) neither resets nor inflates control_used, and
        // the ordinary lease deadline (1000ms) is unaffected by it either:
        // remaining lease (1000-250=750ms) is still capped by what's left
        // of the 400ms control cap after the genuine 30ms already spent
        // (400-30=370ms), not reset to a fresh 400ms by the detour.
        assert_eq!(h.control_used(), Duration::from_millis(30));
        assert_eq!(trace.events[3].max_duration_ms, Some(370));
    }

    #[test]
    fn band3_yields_the_instant_higher_bands_become_eligible() {
        let mut h = harness(1_000, 400, 0);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::BackgroundBroadcast, None));
        let mut t1 = tick(10);
        t1.work_kinds.push((WorkKind::BackgroundBroadcast, None));
        t1.work_kinds.push((WorkKind::AccountMailPayload, None));

        let trace = h.run("normal-tier3", vec![t0, t1]);
        assert_eq!(trace.events[0].decision, "Background");
        assert_eq!(trace.events[1].decision, "Payload");
    }

    #[test]
    fn teardown_reserve_is_never_handed_to_band2_selection() {
        let mut h = harness(1_000, 0, 20);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::AccountMailPayload, None));
        t0.band2_items = vec![body_item("big", 995)];

        let trace = h.run("normal-tier3", vec![t0]);
        assert_eq!(trace.events[0].decision, "Payload");
        assert_eq!(trace.events[0].teardown_reserved_ms, 20);
        // The 995ms item cannot fit in the 980ms usable budget, so nothing
        // is selected — proving the reserve was actually withheld rather
        // than merely reported.
        assert!(trace.events[0].band2_selected.is_empty());
    }

    #[test]
    fn server_promotion_without_evidence_is_ineligible_end_to_end() {
        let mut h = harness(100, 40, 0);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::ServerPromotedUpdate, None));
        let trace = h.run("normal-tier3", vec![t0]);
        assert_eq!(trace.events[0].decision, "Release");
    }

    #[test]
    fn server_promotion_with_evidence_reaches_band1() {
        let mut h = harness(100, 40, 0);
        let promotion = ServerPromotion::already_authenticated_elsewhere();
        let mut t0 = tick(0);
        t0.work_kinds
            .push((WorkKind::ServerPromotedUpdate, Some(promotion)));
        let trace = h.run("normal-tier3", vec![t0]);
        assert_eq!(trace.events[0].decision, "Control");
    }

    fn payload_tick(elapsed_ms: u64, ocp: OcpEvent) -> Tick {
        let mut t = tick(elapsed_ms);
        t.work_kinds.push((WorkKind::AccountMailPayload, None));
        t.ocp = Some(ocp);
        t
    }

    fn ocp_of(trace: &Trace, index: usize) -> &OcpOutcome {
        trace.events[index]
            .ocp
            .as_ref()
            .expect("tick scripted an OCP event")
    }

    #[test]
    fn ocp_start_drop_resume_maps_to_custody_outcomes() {
        let mut h = harness(1_000_000, 0, 0);
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::Queued);

        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 400 }),
                payload_tick(10, OcpEvent::LinkDrop),
                payload_tick(20, OcpEvent::Resume { bytes: 10_000 }),
            ],
        );

        // Start: a session opens, the receiver wants from 0, 400 bytes move,
        // no custody yet and the session is still open.
        let start = ocp_of(&trace, 0);
        assert_eq!(trace.events[0].decision, "Payload");
        assert!(start.granted);
        assert_eq!(
            start.wants[0].ranges,
            vec![Range {
                start: 0,
                length: 0
            }]
        );
        assert_eq!(start.items[0].bytes_sent, 400);
        assert_eq!(start.items[0].custody, None);
        assert_eq!(start.end, None);

        // Link drop with partial custody: LinkClosed, item still queued,
        // receiver keeps its 400 durable bytes.
        let drop = ocp_of(&trace, 1);
        assert_eq!(drop.end, Some(SessionEnd::LinkClosed { phase: "items" }));
        assert_eq!(drop.items[0].held, 400);
        assert_eq!(drop.items[0].custody, None);
        assert_eq!(drop.queued_after, 1);

        // Resume: WANT from the stored offset, only the remaining 600 bytes
        // move, custody Stored and the session completes.
        let resume = ocp_of(&trace, 2);
        assert!(resume.granted);
        assert_eq!(
            resume.wants[0].ranges,
            vec![Range {
                start: 400,
                length: 0
            }]
        );
        assert_eq!(resume.items[0].want_from, 400);
        assert_eq!(resume.items[0].bytes_sent, 600);
        assert_eq!(resume.items[0].custody, Some(CustodyStatus::Stored));
        assert_eq!(resume.end, Some(SessionEnd::Complete));
        assert_eq!(resume.queued_after, 0);
    }

    #[test]
    fn resume_queues_no_duplicate_payload() {
        let mut h = harness(1_000_000, 0, 0);
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::Queued);
        assert_eq!(h.enqueue_ocp("m2", 300), Enqueue::Queued);

        let first = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 250 }),
                payload_tick(10, OcpEvent::LinkDrop),
            ],
        );
        assert_eq!(ocp_of(&first, 1).queued_after, 2);

        // The sender's spool re-presenting the same items after the drop
        // must not queue a second copy of either.
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::AlreadyQueued);
        assert_eq!(h.enqueue_ocp("m2", 300), Enqueue::AlreadyQueued);
        assert_eq!(h.ocp_queued(), vec!["m1", "m2"]);

        let second = h.run(
            "normal-tier3",
            vec![payload_tick(20, OcpEvent::Resume { bytes: 10_000 })],
        );
        let resume = ocp_of(&second, 0);
        // Each item is offered once, wanted from where it stopped, and no
        // byte is sent twice across the two sessions.
        assert_eq!(resume.items.len(), 2);
        assert_eq!(resume.items[0].want_from, 250);
        assert_eq!(resume.items[1].want_from, 0);
        let m1_total = ocp_of(&first, 0).items[0].bytes_sent + resume.items[0].bytes_sent;
        assert_eq!(m1_total, 1_000);
        assert_eq!(resume.items[1].bytes_sent, 300);
        assert!(resume
            .items
            .iter()
            .all(|i| i.custody == Some(CustodyStatus::Stored)));
        assert!(h.ocp_queued().is_empty());

        // Once in custody, the item can never be queued again.
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::AlreadyStored);
        assert!(h.ocp_queued().is_empty());
    }

    #[test]
    fn completed_item_gets_no_custody_until_the_session_ends() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 300);
        h.enqueue_ocp("m2", 1_000);

        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 500 }),
                payload_tick(10, OcpEvent::LinkDrop),
                payload_tick(20, OcpEvent::Resume { bytes: 10_000 }),
            ],
        );

        // m1 completes and m2 is partial: no END yet, so no CUSTODY for
        // either, both stay queued and the session stays open.
        let start = ocp_of(&trace, 0);
        assert_eq!(start.items[0].held, 300);
        assert_eq!(start.items[0].custody, None);
        assert_eq!(start.items[1].held, 200);
        assert_eq!(start.items[1].custody, None);
        assert_eq!(start.end, None);
        assert_eq!(start.queued_after, 2);

        // The drop leaves both without sender custody.
        let drop = ocp_of(&trace, 1);
        assert_eq!(drop.end, Some(SessionEnd::LinkClosed { phase: "items" }));
        assert!(drop.items.iter().all(|i| i.custody.is_none()));
        assert_eq!(drop.queued_after, 2);

        // Resume: m1 is already held, so it gets CUSTODY up front and is not
        // wanted; m2 is wanted from 200 and settles after END.
        let resume = ocp_of(&trace, 2);
        assert_eq!(resume.wants.len(), 1);
        assert_eq!(resume.wants[0].index, 1);
        assert_eq!(
            resume.wants[0].ranges,
            vec![Range {
                start: 200,
                length: 0
            }]
        );
        assert_eq!(resume.items[0].bytes_sent, 0);
        assert_eq!(resume.items[0].custody, Some(CustodyStatus::Stored));
        assert_eq!(resume.items[1].bytes_sent, 800);
        assert_eq!(resume.items[1].custody, Some(CustodyStatus::Stored));
        assert_eq!(resume.end, Some(SessionEnd::Complete));
        assert_eq!(h.enqueue_ocp("m1", 300), Enqueue::AlreadyStored);
    }

    #[test]
    fn ocp_resume_without_a_payload_turn_moves_nothing() {
        // A control cap leaves room for the GridDiscovery turn below.
        let mut h = harness(1_000_000, 400_000, 0);
        h.enqueue_ocp("m1", 500);
        let mut no_payload = tick(20);
        no_payload.work_kinds.push((WorkKind::GridDiscovery, None));
        no_payload.ocp = Some(OcpEvent::Resume { bytes: 10_000 });

        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 100 }),
                payload_tick(10, OcpEvent::LinkDrop),
                no_payload,
                payload_tick(30, OcpEvent::Resume { bytes: 10_000 }),
            ],
        );
        assert_eq!(trace.events[2].decision, "Control");
        let held_back = ocp_of(&trace, 2);
        assert!(!held_back.granted);
        assert!(held_back.items.is_empty());
        assert_eq!(held_back.queued_after, 1);

        let resume = ocp_of(&trace, 3);
        assert_eq!(resume.items[0].want_from, 100);
        assert_eq!(resume.items[0].bytes_sent, 400);
        assert_eq!(resume.end, Some(SessionEnd::Complete));
    }

    #[test]
    fn re_enqueue_with_a_different_size_is_refused() {
        let mut h = harness(1_000_000, 0, 0);
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::Queued);
        assert_eq!(h.enqueue_ocp("m1", 2_000), Enqueue::Refused);
        assert_eq!(h.ocp_queued(), vec!["m1"]);

        // The original size still governs: 1,000 bytes complete the item.
        let trace = h.run(
            "normal-tier3",
            vec![payload_tick(0, OcpEvent::Start { bytes: 10_000 })],
        );
        let start = ocp_of(&trace, 0);
        assert_eq!(start.items[0].bytes_sent, 1_000);
        assert_eq!(start.items[0].custody, Some(CustodyStatus::Stored));

        // Refused after custody too, and the stored item is untouched.
        assert_eq!(h.enqueue_ocp("m1", 999), Enqueue::Refused);
        assert_eq!(h.enqueue_ocp("m1", 1_000), Enqueue::AlreadyStored);
        assert!(h.ocp_queued().is_empty());
    }

    #[test]
    #[should_panic(expected = "no OCP session open")]
    fn link_drop_before_any_session_is_a_scenario_bug() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        h.run("normal-tier3", vec![payload_tick(0, OcpEvent::LinkDrop)]);
    }

    #[test]
    #[should_panic(expected = "no OCP session open")]
    fn link_drop_after_a_completed_session_is_a_scenario_bug() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 10_000 }),
                payload_tick(10, OcpEvent::LinkDrop),
            ],
        );
    }

    #[test]
    #[should_panic(expected = "while one is open or after a drop")]
    fn start_while_a_session_is_open_is_a_scenario_bug() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 100 }),
                payload_tick(10, OcpEvent::Start { bytes: 100 }),
            ],
        );
    }

    #[test]
    #[should_panic(expected = "while one is open or after a drop")]
    fn start_after_a_drop_is_a_scenario_bug() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 100 }),
                payload_tick(10, OcpEvent::LinkDrop),
                payload_tick(20, OcpEvent::Start { bytes: 100 }),
            ],
        );
    }

    #[test]
    fn two_drop_resume_cycles_continue_from_each_stored_offset() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 100 }),
                payload_tick(10, OcpEvent::LinkDrop),
                payload_tick(20, OcpEvent::Resume { bytes: 100 }),
                payload_tick(30, OcpEvent::LinkDrop),
                payload_tick(40, OcpEvent::Resume { bytes: 10_000 }),
            ],
        );
        let first = ocp_of(&trace, 2);
        assert_eq!(first.items[0].want_from, 100);
        assert_eq!(first.items[0].bytes_sent, 100);
        assert_eq!(first.end, None);
        assert_eq!(
            ocp_of(&trace, 3).end,
            Some(SessionEnd::LinkClosed { phase: "items" })
        );
        let second = ocp_of(&trace, 4);
        assert_eq!(
            second.wants[0].ranges,
            vec![Range {
                start: 200,
                length: 0
            }]
        );
        assert_eq!(second.items[0].bytes_sent, 300);
        assert_eq!(second.items[0].custody, Some(CustodyStatus::Stored));
        assert_eq!(second.end, Some(SessionEnd::Complete));
    }

    #[test]
    fn budget_ending_at_an_item_boundary_leaves_the_next_item_wanted() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 300);
        h.enqueue_ocp("m2", 500);
        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 300 }),
                payload_tick(10, OcpEvent::LinkDrop),
                payload_tick(20, OcpEvent::Resume { bytes: 10_000 }),
            ],
        );
        // m1 is complete but m2 still wanted from 0 with nothing sent, so
        // no END: no custody for either and the session stays open.
        let start = ocp_of(&trace, 0);
        assert_eq!(start.wants.len(), 2);
        assert_eq!(
            start.wants[1].ranges,
            vec![Range {
                start: 0,
                length: 0
            }]
        );
        assert_eq!(start.items[0].held, 300);
        assert_eq!(start.items[1].bytes_sent, 0);
        assert!(start.items.iter().all(|i| i.custody.is_none()));
        assert_eq!(start.end, None);

        let resume = ocp_of(&trace, 2);
        assert_eq!(resume.items[0].custody, Some(CustodyStatus::Stored));
        assert_eq!(resume.items[0].bytes_sent, 0);
        assert_eq!(resume.items[1].want_from, 0);
        assert_eq!(resume.items[1].bytes_sent, 500);
        assert_eq!(resume.end, Some(SessionEnd::Complete));
    }

    #[test]
    fn a_new_session_after_completion_offers_only_new_items() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 100);
        let trace = h.run(
            "normal-tier3",
            vec![payload_tick(0, OcpEvent::Start { bytes: 10_000 })],
        );
        assert_eq!(ocp_of(&trace, 0).end, Some(SessionEnd::Complete));

        assert_eq!(h.enqueue_ocp("m2", 50), Enqueue::Queued);
        let trace = h.run(
            "normal-tier3",
            vec![payload_tick(10, OcpEvent::Start { bytes: 10_000 })],
        );
        let second = ocp_of(&trace, 0);
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].item, "m2");
        assert_eq!(second.items[0].want_from, 0);
        assert_eq!(second.items[0].custody, Some(CustodyStatus::Stored));
        assert_eq!(second.end, Some(SessionEnd::Complete));
    }

    #[test]
    #[should_panic(expected = "did not drop")]
    fn resume_without_a_drop_is_a_scenario_bug() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 500);
        h.run(
            "normal-tier3",
            vec![payload_tick(0, OcpEvent::Resume { bytes: 100 })],
        );
    }

    #[test]
    fn ocp_outcomes_serialize_into_the_trace() {
        let mut h = harness(1_000_000, 0, 0);
        h.enqueue_ocp("m1", 100);
        let trace = h.run(
            "normal-tier3",
            vec![
                payload_tick(0, OcpEvent::Start { bytes: 40 }),
                payload_tick(10, OcpEvent::LinkDrop),
            ],
        );
        let value: serde_json::Value = serde_json::from_str(&trace.to_json()).expect("valid JSON");
        assert_eq!(value["events"][0]["ocp"]["event"], "start");
        assert_eq!(value["events"][0]["ocp"]["items"][0]["held"], 40);
        assert_eq!(value["events"][1]["ocp"]["end"]["kind"], "link_closed");
        assert!(value["events"][1]["ocp"]["items"][0]["custody"].is_null());
    }

    #[test]
    fn trace_serializes_to_machine_readable_json() {
        let mut h = harness(100, 40, 0);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::AccountMailControl, None));
        t0.band2_items = vec![body_item("m1", 5)];
        let trace = h.run("survival-tier0-label-only", vec![t0]);

        let json = trace.to_json();
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["capacity_tier_label"], "survival-tier0-label-only");
        assert_eq!(value["events"][0]["decision"], "Payload");
        assert_eq!(value["events"][0]["band2_selected"][0], "m1");
    }

    // --- ADR-007 capacity tiers (station #178) -------------------------------

    /// Payload 800/400/200/120/100 %, relay on top 1000/400/200/100/100 %.
    fn tiered(lease_ms: u64) -> Harness {
        harness(lease_ms, lease_ms.min(40), 0)
            .with_capacity_tiers(
                TierThresholds::adr007_initial(),
                TierWeights::new([800, 400, 200, 120, 100], [1_000, 400, 200, 100, 100]).unwrap(),
                1,
            )
            .unwrap()
    }

    /// `bps` delivered over one second.
    fn rate(bps: u64) -> ThroughputSample {
        ThroughputSample {
            delivered_bytes: bps / 8,
            elapsed: Duration::from_secs(1),
        }
    }

    fn relay_item(id: &str, cost_ms: u64) -> Item {
        let mut item = body_item(id, cost_ms);
        item.scope = Scope {
            group: Group::Relay,
            identity: "peer-b".to_string(),
        };
        item
    }

    #[test]
    fn survival_defers_background_but_not_band1_control() {
        let mut h = tiered(100);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(80)]; // < 0.1 kbps: Tier 0
        t0.work_kinds = vec![
            (WorkKind::BackgroundBroadcast, None),
            (WorkKind::GridDiscovery, None),
        ];
        let mut t1 = tick(10);
        t1.work_kinds = vec![(WorkKind::BackgroundBroadcast, None)];
        let trace = h.run("survival-tier0", vec![t0, t1]);
        assert_eq!(trace.events[0].capacity_tier, Some(0));
        assert_eq!(trace.events[0].delivered_bps, Some(80));
        assert!(trace.events[0].background_deferred);
        assert_eq!(trace.events[0].decision, "Control");
        // Background alone in survival: nothing eligible, the lease releases.
        assert!(trace.events[1].background_deferred);
        assert_eq!(trace.events[1].decision, "Release");
    }

    #[test]
    fn background_runs_once_the_tier_recovers() {
        let mut h = tiered(100);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(500)]; // Tier 2
        t0.work_kinds = vec![(WorkKind::BackgroundBroadcast, None)];
        let trace = h.run("constrained-tier2", vec![t0]);
        assert_eq!(trace.events[0].capacity_tier, Some(2));
        assert!(!trace.events[0].background_deferred);
        assert_eq!(trace.events[0].decision, "Background");
    }

    #[test]
    fn survival_keeps_route_setup_and_mail_eligible() {
        let mut h = tiered(100);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(10)];
        t0.route_setup_candidate = Some("route-a".into());
        let trace = h.run("survival-tier0", vec![t0]);
        assert_eq!(trace.events[0].decision, "RouteSetup");

        let mut h = tiered(100);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(10)];
        t0.work_kinds = vec![(WorkKind::AccountMailPayload, None)];
        t0.band2_items = vec![body_item("m1", 5)];
        let trace = h.run("survival-tier0", vec![t0]);
        assert_eq!(trace.events[0].capacity_tier, Some(0));
        assert_eq!(trace.events[0].decision, "Payload");
        assert_eq!(trace.events[0].band2_selected, vec!["m1"]);
    }

    #[test]
    fn relay_cost_rises_faster_than_payload_cost_as_the_tier_falls() {
        let costs = |bps: u64| {
            let mut h = tiered(1_000);
            let mut t0 = tick(0);
            t0.throughput = vec![rate(bps)];
            t0.work_kinds = vec![(WorkKind::AccountMailPayload, None)];
            t0.band2_items = vec![body_item("local", 10), relay_item("relay", 10)];
            let trace = h.run("tier-costs", vec![t0]);
            let c: HashMap<String, u64> = trace.events[0].band2_costs_ms.iter().cloned().collect();
            (c["local"], c["relay"])
        };
        let tiers = [5_000, 2_000, 500, 200, 50]; // Tier 4 down to Tier 0
        let seen: Vec<(u64, u64)> = tiers.iter().map(|&b| costs(b)).collect();
        assert_eq!(
            seen,
            vec![(10, 10), (12, 12), (20, 40), (40, 160), (80, 800)]
        );
        for w in seen.windows(2) {
            let (pay_up, relay_up) = (w[1].0 * w[0].1, w[1].1 * w[0].0);
            assert!(
                relay_up >= pay_up,
                "relay ratio must rise at least as fast: {w:?}"
            );
        }
        assert!(seen[4].1 / seen[0].1 > seen[4].0 / seen[0].0);
    }

    #[test]
    fn scaled_cost_changes_what_fits_a_turn() {
        // 30 ms usable. At Tier 4 both 10 ms items fit (20 ms); at Tier 2
        // the local item costs 20 ms and fits, the relay item 40 ms does not.
        let run = |bps: u64| {
            let mut h = tiered(30);
            let mut t0 = tick(0);
            t0.throughput = vec![rate(bps)];
            t0.work_kinds = vec![(WorkKind::AccountMailPayload, None)];
            t0.band2_items = vec![body_item("local", 10), relay_item("relay", 10)];
            let mut sel = h.run("fit", vec![t0]).events.remove(0).band2_selected;
            sel.sort();
            sel
        };
        assert_eq!(run(5_000), vec!["local", "relay"]);
        assert_eq!(run(500), vec!["local"]);
    }

    #[test]
    fn unknown_tier_is_reported_unknown_and_applied_as_survival() {
        let mut h = tiered(1_000);
        let mut t0 = tick(0);
        // A zero-length span is no evidence.
        t0.throughput = vec![ThroughputSample {
            delivered_bytes: 1_000,
            elapsed: Duration::ZERO,
        }];
        t0.work_kinds = vec![
            (WorkKind::BackgroundBroadcast, None),
            (WorkKind::AccountMailPayload, None),
        ];
        t0.band2_items = vec![body_item("m1", 10)];
        let trace = h.run("unmeasured", vec![t0]);
        let e = &trace.events[0];
        assert_eq!(e.capacity_tier, None);
        assert_eq!(e.delivered_bps, None);
        assert_eq!(e.capacity_tier_applied, Some(0));
        assert!(e.background_deferred);
        assert_eq!(e.band2_costs_ms, vec![("m1".to_string(), 80)]);
    }

    #[test]
    fn estimated_costs_stay_estimated_when_scaled() {
        let mut h = tiered(1_000);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(500)];
        t0.work_kinds = vec![(WorkKind::AccountMailPayload, None)];
        let mut item = body_item("m1", 10);
        item.cost = AirtimeCost::Estimated(Duration::from_millis(10));
        t0.band2_items = vec![item];
        let trace = h.run("estimated", vec![t0]);
        assert!(trace.events[0].band2_any_estimated);
        assert_eq!(trace.events[0].band2_costs_ms, vec![("m1".to_string(), 20)]);
    }

    #[test]
    fn without_tiers_nothing_is_gated_or_scaled() {
        let mut h = harness(100, 40, 0);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(10)]; // ignored: no tiers configured
        t0.work_kinds = vec![(WorkKind::BackgroundBroadcast, None)];
        let trace = h.run("survival-tier0-label-only", vec![t0]);
        let e = &trace.events[0];
        assert_eq!(e.decision, "Background");
        assert_eq!((e.capacity_tier, e.capacity_tier_applied), (None, None));
        assert!(!e.background_deferred);
    }

    #[test]
    fn invalid_tier_policy_is_refused() {
        assert_eq!(
            harness(100, 40, 0)
                .with_capacity_tiers(
                    TierThresholds::adr007_initial(),
                    TierWeights::new([100; 5], [100; 5]).unwrap(),
                    0
                )
                .err(),
            Some(TierPolicyError::ZeroWindow)
        );
    }

    #[test]
    fn tier_fields_serialize_into_the_trace() {
        let mut h = tiered(100);
        let mut t0 = tick(0);
        t0.throughput = vec![rate(200)];
        t0.work_kinds = vec![(WorkKind::AccountMailPayload, None)];
        t0.band2_items = vec![relay_item("r1", 10)];
        let value: serde_json::Value =
            serde_json::from_str(&h.run("severe-tier1", vec![t0]).to_json()).unwrap();
        let e = &value["events"][0];
        assert_eq!(e["capacity_tier"], 1);
        assert_eq!(e["capacity_tier_applied"], 1);
        assert_eq!(e["delivered_bps"], 200);
        assert_eq!(e["band2_costs_ms"][0], serde_json::json!(["r1", 160]));
    }
}
