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
//! ## ADR-012 rendezvous windows (station #179)
//!
//! A scenario may also gate call attempts on rendezvous windows with
//! [`Harness::with_rendezvous_windows`]: a real `rendezvous::WindowPolicy`,
//! the Unix time (UTC, ms) that `elapsed` zero stands for, the attended
//! subset (`every`), whether the Station can listen without borrowing the
//! radio, and whether its clock is valid. [`Tick::time_source`] changes the
//! clock's validity from that tick on. Each tick asks the real
//! `rendezvous::radio_plan` what the radio may do at that instant:
//! - Only `ListenAndTransmit` admits a call attempt. The lease then decides
//!   as before, and a granted turn is cut to what is left of the window's
//!   transmit span, so no turn runs past it. The teardown reserve comes out
//!   of that shorter turn.
//! - Any other plan defers every candidate, Emergency included: nothing is
//!   transmitted, and the trace says `Deferred` with the plan, the window
//!   and the `elapsed` time of the next transmit span. Band 0's relation
//!   to windows is undecided (SCH-6), so the harness fails closed.
//! - With an invalid clock `radio_plan` never transmits. The trace records
//!   the wait (`WaitForValidTime` or `ListenContinuously`) with no next
//!   transmit time, since none can be known.
//! - A named route-setup candidate that is not admitted, by route backoff
//!   or by the window, gets `route_setup_not_before_ms`: the first instant
//!   in a transmit span at or after both its backoff and now. The later of
//!   the two wins.
//! - A granted turn ends with its transmit span. At the next tick the
//!   lease's turn is stopped at the span's end, without renewing or
//!   releasing the lease: the radio is not the Station's to use, as in an
//!   Emergency handoff. So control time stops counting where the span
//!   ended, whether or not a tick was scripted in between. A later tick in
//!   the same span drops that end time: its own decision ends the turn
//!   (a `Run` records a new end, and any other decision leaves no turn
//!   running), so nothing is lost (station #629).
//!
//! Window timing comes from a scripted clock. A trace is SIMULATOR
//! bookkeeping, never evidence that a window was heard or transmitted in.
//! Not modelled: reading a real clock or deciding its validity (GNSS, NTP),
//! listening, channel rotation, and daemon wiring.
//!
//! ## Restart through the durable stores (station #180)
//!
//! A scenario may keep its scheduler and repair state in a SQLite file with
//! [`Harness::with_state_store`], and script a Station restart before any
//! tick with [`Tick::restart`]. A restart:
//! - stops the Station at [`Restart::stopped_at`]. With a store, route
//!   outcomes and Band 2 charges go through
//!   `scheduler_store::DurableScheduler`, which saves every change before
//!   returning, as the daemon's does (station #615). A clean stop also
//!   saves as of that instant; a [`Restart::power_cut`] does not, so what
//!   is read back is the last per-change save. Repair state needs no save
//!   at the stop: [`Tick::repair_events`] go through
//!   `repair_store::DurableRepairs`, which saves every transition before
//!   returning it.
//! - drops every connection, runs [`Restart::while_stopped`] on the file
//!   (a test can damage it there), then reopens it at the tick's `elapsed`
//!   the way the daemon does: `scheduling_state::open` first, then
//!   `scheduler_store::DurableScheduler::open` and
//!   `repair_store::DurableRepairs::open`. The trackers are restored from
//!   the stored snapshots anchored at the resume time, so time spent
//!   stopped is credited to no one: owed backoff is owed again in full and
//!   fairness usage does not decay while stopped.
//! - starts a new lease at the resume time (the radio opportunity ended
//!   with the process; lease time counts from the resume) and keeps
//!   the tier estimator, windows and OCP model, which have no store. A
//!   restart while an OCP session is open is a scenario bug: script the
//!   `LinkDrop` first.
//! - is marked in the trace by [`TraceEvent::restart`] on the first tick
//!   after it, with the start-time summary of the stored state.
//!
//! If a store cannot be read back (at the first open or at a restart), the
//! state is **unknown**, never empty: an empty history would admit every
//! route, give every scope a clean share and re-send every message. From
//! then on every tick is decided `StateUnknown`: no lease turn (Emergency
//! included: the harness fails closed), no route outcome, no Band 2
//! selection, no repair event and no repair action. The
//! scenario stays there; nothing here repairs a store.
//!
//! Repair times are Unix seconds: `StateStore::origin_unix_secs` plus the
//! whole seconds of `elapsed`. A power cut happens between two saves, never
//! inside one: a torn write is the store's business (`scheduling_state`),
//! and a test can model one with [`Restart::while_stopped`]. Daemon wiring
//! is not modelled. A trace is SIMULATOR bookkeeping, never evidence that a
//! Station restarted.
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
use crate::delivery_repair::{RepairEvent, RepairPolicy};
use crate::lease::{Decision, EligibleWork, LeaseController, LeasePolicy, Work};
use crate::ocp::session::SessionEnd;
use crate::ocp::wire::{CustodyStatus, Range, WantEntry};
use crate::rendezvous::{radio_plan, RadioPlan, TimeSource, Window, WindowPolicy};
use crate::repair_store::DurableRepairs;
use crate::route_admission::{
    Admission, AttemptOutcome, AttemptPolicy, RouteAttemptTracker, RouteId,
};
use crate::scheduler_store::DurableScheduler;
use crate::scheduling_state::{self, StoredState};
use rusqlite::Connection;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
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
    /// The clock's validity from this tick on (station #179). `None` keeps
    /// the current one. Ignored unless the harness was built
    /// [`Harness::with_rendezvous_windows`].
    pub time_source: Option<TimeSource>,
    /// Restart the Station before this tick (station #180). Needs
    /// [`Harness::with_state_store`].
    pub restart: Option<Restart>,
    /// Delivery repair events for logical messages, applied in order
    /// through the durable repair store this tick. Needs
    /// [`Harness::with_state_store`].
    pub repair_events: Vec<(String, RepairEvent)>,
}

/// Where a scenario keeps its scheduler and repair state (station #180).
#[derive(Debug, Clone)]
pub struct StateStore {
    /// The SQLite file. Created if missing.
    pub path: PathBuf,
    /// Applied to every stored repair when it is read, as the daemon does.
    pub repair_policy: RepairPolicy,
    /// Unix seconds that `Tick::elapsed` zero stands for, for repair times.
    pub origin_unix_secs: u64,
}

/// A scripted Station restart (station #180). See the module docs.
pub struct Restart {
    /// When the Station stopped, in `elapsed` terms: at or after the
    /// previous tick and at or before the tick that carries this restart.
    /// Either order broken is a scenario bug and panics (station #629). On
    /// a clean stop the scheduler state is saved as of this instant.
    pub stopped_at: Duration,
    /// A power cut (station #615): the Station stops with no final save,
    /// so what is read back is the last save made by a change (route
    /// outcome or Band 2 charge) through `DurableScheduler`.
    pub power_cut: bool,
    /// What happens to the state file while the Station is stopped, for
    /// example damage from a power cut.
    #[allow(clippy::type_complexity)]
    pub while_stopped: Option<Box<dyn FnOnce(&Path)>>,
}

/// The restart point, as the trace marks it.
#[derive(Debug, Clone, Serialize)]
pub struct RestartMark {
    pub stopped_at_ms: u64,
    pub resumed_at_ms: u64,
    /// The stop had no final save (station #615).
    pub power_cut: bool,
    /// Whether the stored state was read back exactly.
    pub state_known: bool,
    /// `scheduling_state::StoredState::summary` at the reopen.
    pub stored_state: String,
}

/// ADR-012 rendezvous windows for a scenario (station #179).
#[derive(Debug, Clone, Copy)]
pub struct RendezvousWindows {
    pub policy: WindowPolicy,
    /// Unix time (UTC, ms) that `Tick::elapsed` zero stands for.
    pub origin_unix_ms: i64,
    /// Attended subset: every `every`-th window (`WindowPolicy::next_attended`).
    pub every: u32,
    /// The Station hears without borrowing the radio (R2, R3, R4).
    pub can_listen_continuously: bool,
    /// The clock's validity at the start; `Tick::time_source` changes it.
    pub time: TimeSource,
}

impl RendezvousWindows {
    fn unix_ms(&self, elapsed: Duration) -> i64 {
        self.origin_unix_ms
            .saturating_add(i64::try_from(ms(elapsed)).unwrap_or(i64::MAX))
    }

    fn elapsed_ms(&self, unix_ms: i64) -> u64 {
        u64::try_from(unix_ms.saturating_sub(self.origin_unix_ms)).unwrap_or(0)
    }

    fn plan(&self, at_ms: i64) -> RadioPlan {
        radio_plan(
            &self.policy,
            at_ms,
            self.every,
            self.time,
            self.can_listen_continuously,
        )
    }

    /// The first instant at or after `at_ms` inside an attended window's
    /// transmit span. Meaningful only with a valid clock.
    fn earliest_transmit_ms(&self, at_ms: i64) -> i64 {
        let w = self.policy.next_attended(at_ms, self.every);
        if at_ms < w.transmit_start_ms() {
            w.transmit_start_ms()
        } else if at_ms < w.transmit_end_ms() {
            at_ms
        } else {
            // In the window's trailing guard: its transmit span is over.
            self.policy
                .next_attended(w.listen_end_ms(), self.every)
                .transmit_start_ms()
        }
    }
}

/// `RadioPlan` as the trace names it, with the window it refers to.
fn plan_parts(plan: RadioPlan) -> (&'static str, Option<Window>) {
    match plan {
        RadioPlan::ListenAndTransmit(w) => ("ListenAndTransmit", Some(w)),
        RadioPlan::Listen(w) => ("Listen", Some(w)),
        RadioPlan::WaitFor(w) => ("WaitFor", Some(w)),
        RadioPlan::ListenContinuously => ("ListenContinuously", None),
        RadioPlan::WaitForValidTime => ("WaitForValidTime", None),
    }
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
    /// ADR-012 radio plan this tick (station #179); `None` without windows.
    pub radio_plan: Option<&'static str>,
    /// The window the plan refers to, by number; `None` without windows or
    /// without a valid clock.
    pub window_index: Option<i64>,
    /// Whether the window rules deferred every call attempt this tick.
    pub transmit_deferred: bool,
    /// When deferred with a valid clock: the `elapsed` ms at which the next
    /// attended transmit span starts. `None` while the clock is invalid.
    pub next_transmit_at_ms: Option<u64>,
    /// A named route-setup candidate not admitted this tick: the first
    /// `elapsed` ms in a transmit span at or after its backoff. With no
    /// windows, the backoff alone; `None` while the clock is invalid.
    pub route_setup_not_before_ms: Option<u64>,
    /// Set on the first tick after a restart (station #180).
    pub restart: Option<RestartMark>,
    /// After this tick's repair events: every stored repair's next action
    /// at this tick, by message. Empty without a store or while the state
    /// is unknown.
    pub repairs: Vec<(String, String)>,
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
    lease_policy: LeasePolicy,
    band2_ledger: FairnessLedger,
    band2_policy: SelectionPolicy,
    routes: RouteAttemptTracker,
    route_policy: AttemptPolicy,
    teardown_reserve: Duration,
    ocp: OcpModel,
    tiers: Option<(TierEstimator, TierWeights)>,
    windows: Option<RendezvousWindows>,
    /// Under windows: the `elapsed` time the granted turn's transmit span
    /// ends, where the lease's turn is stopped (see `hand_off`).
    turn_ends_at: Option<Duration>,
    store: Option<OpenStore>,
    /// The `elapsed` time the current lease started: zero, or the last
    /// restart. The lease counts its own time from there.
    lease_started_at: Duration,
    /// The `elapsed` time of the last tick run, if any: a restart may not
    /// stop before it (station #629).
    last_tick_at: Option<Duration>,
}

/// A configured state store and what the last open found.
struct OpenStore {
    config: StateStore,
    /// Route backoff and Band 2 fairness, saved on every change as the
    /// daemon's are (station #615); `None` while the state is unknown. With
    /// a store this replaces the harness's in-memory trackers.
    scheduler: Option<DurableScheduler>,
    /// `None` while the state is unknown.
    repairs: Option<DurableRepairs>,
    summary: String,
}

impl OpenStore {
    fn known(&self) -> bool {
        self.scheduler.is_some() && self.repairs.is_some()
    }
}

/// The state file could not be opened or its tables created.
#[derive(Debug)]
pub struct StateStoreError(pub String);

impl Harness {
    pub fn new(
        lease_policy: LeasePolicy,
        band2_policy: SelectionPolicy,
        route_policy: AttemptPolicy,
        teardown_reserve: Duration,
    ) -> Self {
        Self {
            lease: LeaseController::new(lease_policy),
            lease_policy,
            band2_ledger: FairnessLedger::new(),
            band2_policy,
            routes: RouteAttemptTracker::new(route_policy),
            route_policy,
            teardown_reserve,
            ocp: OcpModel::new(),
            tiers: None,
            windows: None,
            turn_ends_at: None,
            store: None,
            lease_started_at: Duration::ZERO,
            last_tick_at: None,
        }
    }

    /// Keep scheduler and repair state in a SQLite file (station #180). The
    /// stored state is loaded now and restored at `elapsed` zero, as a
    /// restart would. A store that cannot be read back leaves the scenario
    /// in "state unknown" (see the module docs); one that cannot be opened
    /// at all is an error.
    pub fn with_state_store(mut self, config: StateStore) -> Result<Self, StateStoreError> {
        self.reopen(config, Duration::ZERO)?;
        Ok(self)
    }

    /// Whether the stored state was read back exactly. `None` without a
    /// store.
    pub fn state_known(&self) -> Option<bool> {
        self.store.as_ref().map(OpenStore::known)
    }

    /// Open the state file the way the daemon does at start and restore the
    /// trackers from it, anchored at `now`.
    fn reopen(&mut self, config: StateStore, now: Duration) -> Result<(), StateStoreError> {
        let err = |e: &dyn std::fmt::Display| StateStoreError(e.to_string());
        let stored =
            scheduling_state::open(&config.path, config.repair_policy).map_err(|e| err(&e))?;
        let mut summary = stored.summary();
        let mut scheduler = None;
        let mut repairs = None;
        // A fresh process: nothing in memory survives the restart. With a
        // store the in-memory trackers are not used (station #615).
        self.routes = RouteAttemptTracker::new(self.route_policy);
        self.band2_ledger = FairnessLedger::new();
        if let StoredState::Readable { .. } = stored {
            let open = || Connection::open(&config.path).map_err(|e| err(&e));
            match DurableScheduler::open(open()?, self.route_policy, now) {
                Ok(durable) => {
                    scheduler = Some(durable);
                    repairs = Some(
                        DurableRepairs::open(open()?, config.repair_policy).map_err(|e| err(&e))?,
                    );
                }
                // Changed between the check and the open: still unknown.
                Err(e) => {
                    summary = StoredState::Unknown {
                        reason: e.to_string(),
                    }
                    .summary()
                }
            }
        }
        self.store = Some(OpenStore {
            config,
            scheduler,
            repairs,
            summary,
        });
        Ok(())
    }

    /// Stop the Station at `stopped_at`, save, let `while_stopped` touch
    /// the file, and reopen at `resumed_at`.
    fn restart(&mut self, restart: Restart, resumed_at: Duration) -> RestartMark {
        assert!(
            restart.stopped_at <= resumed_at,
            "scenario restart must stop at or before the tick it resumes on"
        );
        // Stopping before work already recorded would save state from
        // before it, and the trace would still read as a valid restart.
        if let Some(previous) = self.last_tick_at {
            assert!(
                restart.stopped_at >= previous,
                "scenario restart must stop at or after the previous tick ({previous:?})"
            );
        }
        assert!(
            !matches!(self.ocp.session, SessionState::Open),
            "scenario restart while an OCP session is open: script a LinkDrop first"
        );
        let store = self
            .store
            .take()
            .expect("scenario restart needs Harness::with_state_store");
        if let Some(mut durable) = store.scheduler {
            // A clean stop saves as of the stop; a power cut leaves the
            // last per-change save.
            if !restart.power_cut {
                durable
                    .persist(restart.stopped_at)
                    .expect("harness state store must accept the save at a stop");
            }
        }
        // Every connection closes with the process.
        drop(store.repairs);
        if let Some(while_stopped) = restart.while_stopped {
            while_stopped(&store.config.path);
        }
        self.lease = LeaseController::new(self.lease_policy);
        self.lease_started_at = resumed_at;
        self.turn_ends_at = None;
        self.reopen(store.config, resumed_at)
            .expect("harness state store must reopen after a restart");
        let store = self.store.as_ref().expect("reopened above");
        RestartMark {
            stopped_at_ms: ms(restart.stopped_at),
            resumed_at_ms: ms(resumed_at),
            power_cut: restart.power_cut,
            state_known: store.known(),
            stored_state: store.summary.clone(),
        }
    }

    /// Apply this tick's repair events through the durable store, then
    /// report every stored repair's next action at `elapsed`.
    fn repairs(
        &mut self,
        events: Vec<(String, RepairEvent)>,
        elapsed: Duration,
    ) -> Vec<(String, String)> {
        let Some(store) = self.store.as_mut() else {
            assert!(
                events.is_empty(),
                "scenario repair events need Harness::with_state_store"
            );
            return Vec::new();
        };
        let Some(repairs) = store.repairs.as_mut() else {
            return Vec::new();
        };
        for (message, event) in events {
            repairs
                .apply(&message, event)
                .expect("scenario repair event must fit the stored state");
        }
        let now = store
            .config
            .origin_unix_secs
            .saturating_add(elapsed.as_secs());
        repairs
            .all()
            .expect("harness repair store must read back what it saved")
            .into_iter()
            .map(|(message, repair)| {
                let action = format!("{:?}", repair.next_action(now));
                (message, action)
            })
            .collect()
    }

    /// Gate call attempts on ADR-012 rendezvous windows (station #179).
    pub fn with_rendezvous_windows(mut self, windows: RendezvousWindows) -> Self {
        self.windows = Some(windows);
        self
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
    /// caller must (see `route_admission` module docs). While the stored
    /// state is unknown (station #180) this answers from an empty history
    /// and means nothing: `run` admits no route then; check
    /// [`Self::state_known`] first.
    pub fn admit_route(&self, route: &str, now: Duration) -> Admission {
        match self.store.as_ref().and_then(|s| s.scheduler.as_ref()) {
            Some(durable) => durable.admit(route, now),
            None => self.routes.admit(route, now),
        }
    }

    pub fn control_used(&self) -> Duration {
        self.lease.control_used()
    }

    /// Outside a transmit span the radio is not the Station's to use. The
    /// lease treats that like an Emergency handoff: the active turn stops
    /// at `at` and control time stops counting, and the lease is neither
    /// renewed nor released. Nothing runs.
    fn hand_off(&mut self, at: Duration) {
        let _ = self.lease.decide(
            at.saturating_sub(self.lease_started_at),
            EligibleWork {
                emergency: true,
                ..Default::default()
            },
        );
    }

    /// A tick with the stored state unknown: nothing is decided, admitted,
    /// recorded or selected, and the radio is not used.
    fn state_unknown_event(
        &mut self,
        index: usize,
        elapsed: Duration,
        restart: Option<RestartMark>,
    ) -> TraceEvent {
        self.hand_off(elapsed);
        TraceEvent {
            tick: index,
            elapsed_ms: ms(elapsed),
            decision: "StateUnknown".to_string(),
            max_duration_ms: None,
            teardown_reserved_ms: 0,
            band2_selected: Vec::new(),
            band2_used_ms: 0,
            band2_any_estimated: false,
            control_used_ms: ms(self.lease.control_used()),
            route_outcome_note: None,
            ocp: None,
            capacity_tier: None,
            capacity_tier_applied: None,
            delivered_bps: None,
            background_deferred: false,
            band2_costs_ms: Vec::new(),
            radio_plan: None,
            window_index: None,
            transmit_deferred: false,
            next_transmit_at_ms: None,
            route_setup_not_before_ms: None,
            restart,
            repairs: Vec::new(),
        }
    }

    /// Run a fixed, caller-scripted scenario to completion and return its
    /// machine-readable trace. Nothing here reads real time or real state.
    pub fn run(&mut self, capacity_tier_label: &'static str, ticks: Vec<Tick>) -> Trace {
        let mut events = Vec::with_capacity(ticks.len());

        for (index, mut tick) in ticks.into_iter().enumerate() {
            let elapsed = tick.elapsed;
            let restart = tick.restart.take().map(|r| self.restart(r, elapsed));
            self.last_tick_at = Some(elapsed);
            // Unknown stored state: no automatic traffic of any kind.
            if self.state_known() == Some(false) {
                events.push(self.state_unknown_event(index, elapsed, restart));
                continue;
            }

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

            // ADR-012: only a transmit span admits a call attempt.
            if let (Some(w), Some(time)) = (self.windows.as_mut(), tick.time_source) {
                w.time = time;
            }
            let now_ms = self.windows.as_ref().map(|w| w.unix_ms(elapsed));
            let plan = self.windows.as_ref().zip(now_ms).map(|(w, at)| w.plan(at));
            let transmit_deferred =
                plan.is_some_and(|p| !matches!(p, RadioPlan::ListenAndTransmit(_)));
            // What is left of the transmit span, if windows gate this tick.
            // Taken from the span's end in `elapsed` terms, not from `now_ms`,
            // so a sub-millisecond `elapsed` cannot stretch the turn past it
            // (Codex P2 on #572).
            let transmit_left = match (plan, self.windows.as_ref()) {
                (Some(RadioPlan::ListenAndTransmit(w)), Some(windows)) => Some(
                    Duration::from_millis(windows.elapsed_ms(w.transmit_end_ms()))
                        .saturating_sub(elapsed),
                ),
                _ => None,
            };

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
            let mut route_setup_not_before_ms = None;
            if let Some(route) = &tick.route_setup_candidate {
                let admission = self.admit_route(route, elapsed);
                if admission != Admission::Admit || transmit_deferred {
                    // The later of the backoff and the next transmit span.
                    let backoff = match admission {
                        Admission::Deny { retry_not_before } => retry_not_before.max(elapsed),
                        Admission::Admit => elapsed,
                    };
                    route_setup_not_before_ms = match self.windows.as_ref() {
                        None => Some(ms(backoff)),
                        Some(w) if w.time == TimeSource::Valid => {
                            Some(w.elapsed_ms(w.earliest_transmit_ms(w.unix_ms(backoff))))
                        }
                        Some(_) => None,
                    };
                }
                if matches!(admission, Admission::Admit) {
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

            // A turn granted in an earlier transmit span ended with it, even
            // when no tick was scripted then (Codex P2 on #572).
            if let Some(end) = self.turn_ends_at.take() {
                if end < elapsed {
                    self.hand_off(end);
                }
            }
            let decision = if transmit_deferred {
                self.hand_off(elapsed);
                None
            } else {
                let decision = self
                    .lease
                    .decide(elapsed.saturating_sub(self.lease_started_at), eligible)
                    .map(|d| match d {
                        // No turn runs past the transmit span.
                        Decision::Run { work, max_duration } => Decision::Run {
                            work,
                            max_duration: transmit_left
                                .map_or(max_duration, |t| max_duration.min(t)),
                        },
                        other => other,
                    });
                // The turn ends where the grant ends: the span's end or
                // sooner (Adama's N1 on #572).
                if let (Ok(Decision::Run { max_duration, .. }), Some(_)) =
                    (&decision, transmit_left)
                {
                    self.turn_ends_at = Some(elapsed + *max_duration);
                }
                Some(decision)
            };
            let (plan_name, plan_window) = plan.map(plan_parts).unzip();
            let next_transmit_at_ms = match (self.windows.as_ref(), now_ms) {
                (Some(w), Some(at)) if transmit_deferred && w.time == TimeSource::Valid => {
                    Some(w.elapsed_ms(w.earliest_transmit_ms(at)))
                }
                _ => None,
            };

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
                radio_plan: plan_name,
                window_index: plan_window.flatten().map(|w| w.index),
                transmit_deferred,
                next_transmit_at_ms,
                route_setup_not_before_ms,
                restart,
                repairs: Vec::new(),
            };
            let payload_granted = matches!(
                decision,
                Some(Ok(Decision::Run {
                    work: Work::Payload,
                    ..
                }))
            );

            match decision {
                None => event.decision = "Deferred".to_string(),
                Some(Ok(Decision::Run { work, max_duration })) => {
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
                        } = match self.store.as_mut().and_then(|s| s.scheduler.as_mut()) {
                            // Saved before it returns (station #615).
                            Some(durable) => durable
                                .select_band2(&self.band2_policy, elapsed, items, usable)
                                .expect("harness state store must accept a Band 2 save"),
                            None => band2_fairness::select_band2(
                                &mut self.band2_ledger,
                                &self.band2_policy,
                                elapsed,
                                items,
                                usable,
                            ),
                        };
                        event.band2_selected = selected;
                        event.band2_used_ms = ms(used);
                        event.band2_any_estimated = any_estimated;
                    }
                }
                Some(Ok(Decision::Emergency)) => event.decision = "Emergency".to_string(),
                Some(Ok(Decision::Release)) => event.decision = "Release".to_string(),
                Some(Ok(Decision::Expired)) => event.decision = "Expired".to_string(),
                Some(Err(err)) => event.decision = format!("Error({err:?})"),
            }

            if let Some((route, outcome)) = tick.route_outcome {
                event.route_outcome_note = Some(format!("{route}:{outcome:?}"));
                // A tick that scripts a route outcome without the lease
                // actually having run RouteSetup this tick is a scenario
                // authoring bug; recording is unconditional so the trace
                // still shows exactly what was asserted, and the result is
                // still checked here so a broken scenario fails loudly.
                match self.store.as_mut().and_then(|s| s.scheduler.as_mut()) {
                    // Saved before it returns (station #615).
                    Some(durable) => durable
                        .record_outcome(route, elapsed, outcome)
                        .expect("scenario route outcome must be chronologically valid"),
                    None => self
                        .routes
                        .record_outcome(route, elapsed, outcome)
                        .expect("scenario route outcome must be chronologically valid"),
                }
            }

            if let Some(ocp_event) = tick.ocp {
                event.ocp = Some(self.ocp.apply(ocp_event, payload_granted));
            }

            event.repairs = self.repairs(tick.repair_events, elapsed);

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

    // ---------------------------------------- rendezvous windows (#179)

    // Windows every 1000 ms, 400 ms long, 50 ms guard, window 0 starting at
    // `elapsed` zero: listen [i*1000-50, i*1000+450), transmit
    // [i*1000+50, i*1000+350). Illustration only; ADR-012 sets no values.
    const EPOCH: i64 = 1_767_225_600_000;

    fn windowed(every: u32, time: TimeSource, listen: bool) -> Harness {
        harness(100_000, 50_000, 10).with_rendezvous_windows(RendezvousWindows {
            policy: WindowPolicy::new(EPOCH, 1_000, 400, 50).unwrap(),
            origin_unix_ms: EPOCH,
            every,
            can_listen_continuously: listen,
            time,
        })
    }

    fn control_tick(elapsed_ms: u64) -> Tick {
        let mut t = tick(elapsed_ms);
        t.work_kinds.push((WorkKind::GridDiscovery, None));
        t
    }

    #[test]
    fn attempts_outside_windows_are_deferred_to_the_next_attended_window() {
        let mut h = windowed(2, TimeSource::Valid, false);
        let mut payload = tick(2_100);
        payload
            .work_kinds
            .push((WorkKind::AccountMailPayload, None));
        payload.band2_items.push(body_item("m1", 100));
        payload.band2_items.push(body_item("m2", 200));
        let trace = h.run(
            "windows",
            vec![
                control_tick(0),     // window 0, leading guard: listen only
                control_tick(100),   // window 0 transmit span
                control_tick(400),   // window 0 trailing guard
                control_tick(1_100), // window 1: not attended (every 2)
                payload,             // window 2 transmit span
            ],
        );
        let e = &trace.events;

        assert_eq!(e[0].decision, "Deferred");
        assert_eq!(e[0].radio_plan, Some("Listen"));
        assert_eq!(e[0].window_index, Some(0));
        assert!(e[0].transmit_deferred);
        assert_eq!(e[0].next_transmit_at_ms, Some(50));

        assert_eq!(e[1].decision, "Control");
        assert_eq!(e[1].radio_plan, Some("ListenAndTransmit"));
        assert!(!e[1].transmit_deferred);
        assert_eq!(e[1].next_transmit_at_ms, None);
        // Cut to what is left of the transmit span (350 - 100).
        assert_eq!(e[1].max_duration_ms, Some(250));

        // In the trailing guard the next span is window 2's, not window 1's.
        assert_eq!(e[2].decision, "Deferred");
        assert_eq!(e[2].radio_plan, Some("Listen"));
        assert_eq!(e[2].next_transmit_at_ms, Some(2_050));
        assert_eq!(e[3].decision, "Deferred");
        assert_eq!(e[3].radio_plan, Some("WaitFor"));
        assert_eq!(e[3].window_index, Some(2));
        assert_eq!(e[3].next_transmit_at_ms, Some(2_050));

        // Deferrals neither released nor expired the lease.
        assert_eq!(e[4].decision, "Payload");
        assert_eq!(e[4].window_index, Some(2));
        assert_eq!(e[4].max_duration_ms, Some(250));
        // The teardown reserve comes out of the cut turn: 240 ms usable.
        assert_eq!(e[4].teardown_reserved_ms, 10);
        assert_eq!(e[4].band2_used_ms, 100);
        assert_eq!(e[4].band2_selected, vec!["m1".to_string()]);
    }

    #[test]
    fn a_deferral_stops_control_time_without_ending_the_lease() {
        let mut h = windowed(1, TimeSource::Valid, false);
        let trace = h.run(
            "windows",
            vec![control_tick(100), control_tick(400), control_tick(1_100)],
        );
        assert_eq!(trace.events[0].decision, "Control");
        assert_eq!(trace.events[1].decision, "Deferred");
        assert_eq!(trace.events[2].decision, "Control");
        // 100..350, the end of the transmit span, counts; the rest does not.
        assert_eq!(h.control_used(), Duration::from_millis(250));
    }

    // Codex P2 on #572: a sub-millisecond `elapsed` must not stretch a turn
    // past the span (it ends at 350 ms here).
    #[test]
    fn a_fractional_elapsed_never_grants_past_the_span() {
        let mut h = windowed(1, TimeSource::Valid, false);
        let mut t = control_tick(0);
        t.elapsed = Duration::from_micros(349_500);
        let trace = h.run("windows", vec![t, control_tick(1_100)]);
        assert_eq!(trace.events[0].decision, "Control");
        // 0.5 ms left, which the trace shows rounded down to 0 ms.
        assert_eq!(trace.events[0].max_duration_ms, Some(0));
        assert_eq!(h.control_used(), Duration::from_micros(500));
    }

    // Adama's N1 on #572: a grant shorter than the span ends where the
    // grant ends, so control time never passes the cap.
    #[test]
    fn a_turn_shorter_than_the_span_ends_with_its_grant() {
        let mut h = harness(100_000, 100, 10).with_rendezvous_windows(RendezvousWindows {
            policy: WindowPolicy::new(EPOCH, 1_000, 400, 50).unwrap(),
            origin_unix_ms: EPOCH,
            every: 1,
            can_listen_continuously: false,
            time: TimeSource::Valid,
        });
        let trace = h.run("windows", vec![control_tick(100), control_tick(1_100)]);
        assert_eq!(trace.events[0].max_duration_ms, Some(100));
        assert_eq!(h.control_used(), Duration::from_millis(100));
    }

    // Codex P2 on #572: with no tick between two windows, the first turn
    // still ends with its span, so the wait is not charged as control time.
    #[test]
    fn a_turn_ends_with_its_span_when_no_tick_falls_between_windows() {
        let mut h = harness(100_000, 500, 10).with_rendezvous_windows(RendezvousWindows {
            policy: WindowPolicy::new(EPOCH, 1_000, 400, 50).unwrap(),
            origin_unix_ms: EPOCH,
            every: 1,
            can_listen_continuously: false,
            time: TimeSource::Valid,
        });
        let mixed = |at| {
            let mut t = control_tick(at);
            t.work_kinds.push((WorkKind::AccountMailPayload, None));
            t
        };
        let trace = h.run("windows", vec![mixed(100), mixed(1_100)]);
        assert_eq!(trace.events[0].decision, "Control");
        assert_eq!(trace.events[0].max_duration_ms, Some(250));
        // 250 ms used of 500: Control again, capped by the window.
        assert_eq!(trace.events[1].decision, "Control");
        assert_eq!(trace.events[1].control_used_ms, 250);
        assert_eq!(trace.events[1].max_duration_ms, Some(250));
        assert_eq!(h.control_used(), Duration::from_millis(250));
    }

    #[test]
    fn invalid_clock_never_admits_a_transmit_and_records_the_wait() {
        let mut h = windowed(1, TimeSource::Invalid, false);
        let mut emergency = control_tick(1_100);
        emergency.emergency = Some(AuthorizedEmergency::already_authorized_elsewhere());
        let mut valid = control_tick(2_100);
        valid.time_source = Some(TimeSource::Valid);
        let mut invalid = control_tick(3_100);
        invalid.time_source = Some(TimeSource::Invalid);
        let trace = h.run(
            "windows",
            vec![control_tick(100), emergency, valid, invalid],
        );
        let e = &trace.events;
        for i in [0, 1, 3] {
            assert_eq!(e[i].decision, "Deferred", "tick {i}");
            assert_eq!(e[i].radio_plan, Some("WaitForValidTime"), "tick {i}");
            assert_eq!(e[i].window_index, None);
            assert_eq!(e[i].next_transmit_at_ms, None, "no time can be known");
            assert!(e[i].transmit_deferred);
        }
        // A valid clock from tick 2 on, then invalid again from tick 3.
        assert_eq!(e[2].decision, "Control");
        assert_eq!(e[2].radio_plan, Some("ListenAndTransmit"));

        let mut listening = windowed(1, TimeSource::Invalid, true);
        let trace = listening.run("windows", vec![control_tick(100)]);
        assert_eq!(trace.events[0].decision, "Deferred");
        assert_eq!(trace.events[0].radio_plan, Some("ListenContinuously"));
    }

    /// Fails a route at `fail_ms`, then names it again at `retry_ms`.
    fn route_retry(h: &mut Harness, fail_ms: u64, retry_ms: u64) -> (TraceEvent, Duration) {
        let route: RouteId = "dest-a".to_string();
        let mut setup = tick(fail_ms.saturating_sub(20));
        setup.route_setup_candidate = Some(route.clone());
        let mut fail = tick(fail_ms);
        fail.route_outcome = Some((route.clone(), AttemptOutcome::NoProgress));
        fail.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut retry = control_tick(retry_ms);
        retry.route_setup_candidate = Some(route.clone());
        let mut trace = h.run("windows", vec![setup, fail, retry]);
        assert_eq!(trace.events[0].decision, "RouteSetup");
        let Admission::Deny { retry_not_before } =
            h.admit_route(&route, Duration::from_millis(retry_ms))
        else {
            panic!("the route should be backed off");
        };
        (trace.events.pop().unwrap(), retry_not_before)
    }

    #[test]
    fn route_backoff_and_window_gating_combine_and_the_later_wins() {
        // Backoff ends inside the transmit span: the backoff wins.
        let (e, backoff) = route_retry(&mut windowed(1, TimeSource::Valid, false), 120, 130);
        assert_eq!(e.decision, "Control", "the route is not classified");
        assert!(ms(backoff) > 130 && ms(backoff) < 350, "{backoff:?}");
        assert_eq!(e.route_setup_not_before_ms, Some(ms(backoff)));

        // Backoff ends after the transmit span: the next window wins.
        let (e, backoff) = route_retry(&mut windowed(1, TimeSource::Valid, false), 330, 340);
        assert!(ms(backoff) > 350, "{backoff:?}");
        assert_eq!(e.route_setup_not_before_ms, Some(1_050));

        // Backoff over but the window closed: the window alone defers it.
        let mut h = windowed(1, TimeSource::Valid, false);
        let mut t = tick(500);
        t.route_setup_candidate = Some("dest-b".to_string());
        let trace = h.run("windows", vec![t]);
        assert_eq!(trace.events[0].decision, "Deferred");
        assert_eq!(trace.events[0].route_setup_not_before_ms, Some(1_050));

        // Without windows the backoff alone is reported.
        let (e, backoff) = route_retry(&mut harness(100_000, 50_000, 10), 120, 130);
        assert_eq!(e.route_setup_not_before_ms, Some(ms(backoff)));
        assert_eq!(e.radio_plan, None);
        assert!(!e.transmit_deferred);
    }

    #[test]
    fn window_fields_serialize_into_the_trace() {
        let mut h = windowed(1, TimeSource::Valid, false);
        let json = h.run("windows", vec![control_tick(0)]).to_json();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let e = &v["events"][0];
        assert_eq!(e["decision"], "Deferred");
        assert_eq!(e["radio_plan"], "Listen");
        assert_eq!(e["window_index"], 0);
        assert_eq!(e["transmit_deferred"], true);
        assert_eq!(e["next_transmit_at_ms"], 50);

        let json = harness(1_000, 400, 0)
            .run("plain", vec![control_tick(0)])
            .to_json();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        let e = &v["events"][0];
        assert_eq!(e["decision"], "Control");
        assert!(e["radio_plan"].is_null());
        assert_eq!(e["transmit_deferred"], false);
    }

    // Station #629 (Gaeta on #572): a tick inside the span of a granted
    // turn drops that turn's recorded end. A non-Run decision there ends
    // the turn itself, so control time stops at that tick and the later
    // span end changes nothing.
    #[test]
    fn a_non_run_decision_inside_the_span_ends_the_turn_itself() {
        let mut h = windowed(1, TimeSource::Valid, false);
        let mut emergency = control_tick(200);
        emergency.emergency = Some(AuthorizedEmergency::already_authorized_elsewhere());
        let trace = h.run(
            "windows",
            vec![control_tick(100), emergency, control_tick(1_100)],
        );
        let e = &trace.events;
        assert_eq!(e[0].decision, "Control");
        assert_eq!(e[0].max_duration_ms, Some(250));
        // Inside window 0's span (ends at 350), before the turn's end.
        assert_eq!(e[1].decision, "Emergency");
        assert_eq!(e[1].radio_plan, Some("ListenAndTransmit"));
        // 100..200 counted; the handoff at 200 ended the turn, not 350.
        assert_eq!(e[2].decision, "Control");
        assert_eq!(e[2].control_used_ms, 100);
        assert_eq!(e[2].max_duration_ms, Some(250));
        assert_eq!(h.control_used(), Duration::from_millis(100));
    }

    // ---- Restart through the durable stores (station #180) ----

    const ORIGIN_SECS: u64 = 1_800_000_000;

    /// Removes a test's state file (and SQLite's side files) when dropped,
    /// also when the test panics (station #615).
    struct TempFile(PathBuf);

    impl Drop for TempFile {
        fn drop(&mut self) {
            for suffix in ["", "-journal", "-wal", "-shm"] {
                let mut name = self.0.clone().into_os_string();
                name.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(name));
            }
        }
    }

    fn temp_store() -> (StateStore, TempFile) {
        let path = std::env::temp_dir().join(format!(
            "oceanmail-harness-restart-{}.sqlite",
            uuid::Uuid::new_v4()
        ));
        let config = StateStore {
            path: path.clone(),
            repair_policy: RepairPolicy::new(3_600, 600, 7_200, 3, 2).unwrap(),
            origin_unix_secs: ORIGIN_SECS,
        };
        (config, TempFile(path))
    }

    fn stored(lease_ms: u64, cap_ms: u64) -> (Harness, TempFile) {
        let (config, file) = temp_store();
        let h = harness(lease_ms, cap_ms, 0)
            .with_state_store(config)
            .unwrap();
        assert_eq!(h.state_known(), Some(true));
        (h, file)
    }

    fn restart_at(stopped_ms: u64, resumed_ms: u64) -> Tick {
        Tick {
            restart: Some(Restart {
                stopped_at: Duration::from_millis(stopped_ms),
                power_cut: false,
                while_stopped: None,
            }),
            ..tick(resumed_ms)
        }
    }

    fn damaged_at(stopped_ms: u64, resumed_ms: u64, sql: &'static str) -> Tick {
        Tick {
            restart: Some(Restart {
                stopped_at: Duration::from_millis(stopped_ms),
                power_cut: false,
                while_stopped: Some(Box::new(move |path: &Path| {
                    Connection::open(path).unwrap().execute_batch(sql).unwrap();
                })),
            }),
            ..tick(resumed_ms)
        }
    }

    fn failed_route_setup(route: &str) -> Tick {
        let mut t = tick(0);
        t.route_setup_candidate = Some(route.to_string());
        t.route_outcome = Some((route.to_string(), AttemptOutcome::NoProgress));
        t
    }

    #[test]
    fn owed_backoff_is_still_owed_after_restart() {
        let (mut h, _file) = stored(1_000, 400);
        // NoProgress at 0: 50 ms of backoff owed. Stopped at 20 (30 owed),
        // down for ten seconds. Downtime is credited to no one.
        // Control work keeps the new lease from releasing meanwhile.
        let mut resumed = restart_at(20, 10_000);
        resumed.route_setup_candidate = Some("dest-a".to_string());
        resumed.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut still_owed = tick(10_029);
        still_owed.route_setup_candidate = Some("dest-a".to_string());
        still_owed.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut paid = tick(10_030);
        paid.route_setup_candidate = Some("dest-a".to_string());

        let trace = h.run(
            "normal-tier3",
            vec![failed_route_setup("dest-a"), resumed, still_owed, paid],
        );
        assert_eq!(trace.events[0].decision, "RouteSetup");
        assert_eq!(trace.events[1].decision, "Control");
        assert_eq!(trace.events[1].route_setup_not_before_ms, Some(10_030));
        assert_eq!(trace.events[2].decision, "Control");
        assert_eq!(trace.events[3].decision, "RouteSetup");
        let mark = trace.events[1].restart.as_ref().unwrap();
        assert!(mark.state_known);
        assert!(
            mark.stored_state.contains("routes=1"),
            "{}",
            mark.stored_state
        );
    }

    /// Station #615: route outcomes are saved through `DurableScheduler`
    /// when they happen. A power cut at 20 ms saves nothing more, so the
    /// store holds the state as of the outcome at 0: the full 50 ms of
    /// backoff, owed again from the resume. (A clean stop at 20 leaves 30.)
    #[test]
    fn a_power_cut_reads_back_the_last_per_change_save() {
        let (mut h, _file) = stored(1_000, 400);
        let mut resumed = restart_at(20, 10_000);
        if let Some(r) = resumed.restart.as_mut() {
            r.power_cut = true;
        }
        resumed.route_setup_candidate = Some("dest-a".to_string());
        resumed.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut still_owed = tick(10_049);
        still_owed.route_setup_candidate = Some("dest-a".to_string());
        still_owed.work_kinds.push((WorkKind::GridDiscovery, None));
        let mut paid = tick(10_050);
        paid.route_setup_candidate = Some("dest-a".to_string());

        let trace = h.run(
            "normal-tier3",
            vec![failed_route_setup("dest-a"), resumed, still_owed, paid],
        );
        let mark = trace.events[1].restart.as_ref().unwrap();
        assert!(mark.power_cut && mark.state_known);
        assert!(
            mark.stored_state.contains("routes=1"),
            "{}",
            mark.stored_state
        );
        assert_eq!(trace.events[1].route_setup_not_before_ms, Some(10_050));
        assert_eq!(trace.events[2].decision, "Control");
        assert_eq!(trace.events[3].decision, "RouteSetup");
    }

    /// Station #615: a Band 2 charge is saved when it is made. With a power
    /// cut and no outcome recorded, the usage read back is the charge, not
    /// an empty ledger.
    #[test]
    fn a_band2_charge_survives_a_power_cut() {
        let (mut h, file) = stored(1_000, 400);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::AccountMailPayload, None));
        t0.band2_items = vec![body_item("m1", 300)];
        let mut cut = restart_at(5, 50);
        if let Some(r) = cut.restart.as_mut() {
            r.power_cut = true;
        }
        let trace = h.run("normal-tier3", vec![t0, cut]);
        assert_eq!(trace.events[0].band2_selected, vec!["m1".to_string()]);
        let mark = trace.events[1].restart.as_ref().unwrap();
        assert!(mark.power_cut && mark.state_known);
        assert!(
            mark.stored_state.contains("fairness_scopes=1"),
            "{}",
            mark.stored_state
        );
        drop(h);
        let connection = Connection::open(&file.0).unwrap();
        let (_, fairness) = crate::scheduler_store::load(&connection).unwrap();
        assert_eq!(fairness.entries.len(), 1);
        assert!(fairness.entries[0].usage_nanos > 0);
    }

    /// Station #615: the temp file guard removes a test's state file, also
    /// after the test panicked while holding it.
    #[test]
    fn the_test_state_file_is_removed_after_a_panic() {
        let (config, file) = temp_store();
        let path = config.path.clone();
        let h = harness(1_000, 400, 0).with_state_store(config).unwrap();
        assert!(path.exists());
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _keep = (h, file);
            panic!("scenario bug");
        }));
        assert!(panicked.is_err());
        assert!(!path.exists());
    }

    #[test]
    fn fairness_usage_is_not_forgiven_by_a_restart() {
        let scoped = |id: &str, account: &str| {
            let mut item = body_item(id, 600);
            item.scope.identity = account.to_string();
            item
        };
        let payload = |elapsed_ms: u64, items: Vec<Item>| {
            let mut t = tick(elapsed_ms);
            t.work_kinds.push((WorkKind::AccountMailPayload, None));
            t.band2_items = items;
            t
        };
        // Usage decays one ms per ms. Stopped at 100 with 500 ms still
        // charged to acct-a, down for about 17 minutes: the restart restores
        // the 500 ms in full, so acct-b is served first. Forgiven usage (a
        // fresh ledger, or decay while stopped) would tie, and the tie goes
        // to acct-a.
        let (mut h, _file) = stored(1_000, 400);
        let mut resumed = payload(
            1_000_000,
            vec![scoped("a2", "acct-a"), scoped("b1", "acct-b")],
        );
        resumed.restart = restart_at(100, 1_000_000).restart;
        let trace = h.run(
            "normal-tier3",
            vec![payload(0, vec![scoped("a1", "acct-a")]), resumed],
        );
        assert_eq!(trace.events[0].band2_selected, vec!["a1"]);
        assert_eq!(trace.events[1].decision, "Payload");
        assert_eq!(trace.events[1].band2_selected, vec!["b1"]);
        let mark = trace.events[1].restart.as_ref().unwrap();
        assert!(
            mark.stored_state.contains("fairness_scopes=1"),
            "{}",
            mark.stored_state
        );
    }

    #[test]
    fn a_repair_in_backoff_resumes_in_backoff() {
        let (mut h, _file) = stored(1_000, 400);
        let message = "msg-1".to_string();
        let at = |secs: u64| ORIGIN_SECS + secs;
        // Handed off at 0, stale after 3_600 s, probe unanswered at 4_200 s:
        // backing off until 4_800 s.
        let mut t0 = tick(0);
        t0.repair_events = vec![
            (
                message.clone(),
                RepairEvent::HandedOff {
                    epoch: 1,
                    at: at(0),
                },
            ),
            (message.clone(), RepairEvent::ProbeSent { at: at(3_600) }),
            (
                message.clone(),
                RepairEvent::ProbeUnanswered { at: at(4_200) },
            ),
        ];
        let secs = |s: u64| s * 1_000;
        let resumed = restart_at(secs(4_300), secs(4_500));
        let due = tick(secs(4_800));

        let trace = h.run("normal-tier3", vec![t0, resumed, due]);
        let waiting = vec![(
            message.clone(),
            format!("WaitUntil {{ until: {} }}", at(4_800)),
        )];
        assert_eq!(trace.events[0].repairs, waiting);
        assert_eq!(trace.events[1].repairs, waiting);
        assert!(trace.events[1]
            .restart
            .as_ref()
            .unwrap()
            .stored_state
            .contains("repairs=1"));
        assert_eq!(
            trace.events[2].repairs,
            vec![(message, "Probe { epoch: 1 }".to_string())]
        );
    }

    fn assert_unknown_from(trace: &Trace, from: usize) {
        let mark = trace.events[from].restart.as_ref().unwrap();
        assert!(!mark.state_known);
        assert!(
            mark.stored_state.starts_with("scheduling_state=unknown"),
            "{}",
            mark.stored_state
        );
        for event in &trace.events[from..] {
            assert_eq!(event.decision, "StateUnknown");
            assert_eq!(event.max_duration_ms, None);
            assert!(event.band2_selected.is_empty());
            assert!(event.repairs.is_empty());
            assert_eq!(event.route_outcome_note, None);
        }
    }

    fn after_damage(t: Tick) -> Vec<Tick> {
        let mut resumed = t;
        resumed.route_setup_candidate = Some("dest-a".to_string());
        resumed
            .work_kinds
            .push((WorkKind::AccountMailPayload, None));
        resumed.band2_items = vec![body_item("m1", 10)];
        resumed.emergency = Some(AuthorizedEmergency::already_authorized_elsewhere());
        let mut later = tick(20_000);
        later.route_setup_candidate = Some("dest-a".to_string());
        later.route_outcome = Some(("dest-a".to_string(), AttemptOutcome::RouteEstablished));
        later.repair_events = vec![("msg-1".to_string(), RepairEvent::UserCancel)];
        vec![resumed, later]
    }

    #[test]
    fn a_corrupt_scheduler_store_is_state_unknown_never_empty() {
        let (mut h, _file) = stored(1_000, 400);
        let mut ticks = vec![failed_route_setup("dest-a")];
        ticks.extend(after_damage(damaged_at(
            10,
            10_000,
            "UPDATE scheduler_route_backoff SET backoff_remaining_nanos = '-1';",
        )));
        let trace = h.run("normal-tier3", ticks);
        assert_unknown_from(&trace, 1);
        assert_eq!(h.state_known(), Some(false));
    }

    #[test]
    fn a_corrupt_repair_store_is_state_unknown_never_empty() {
        let (mut h, _file) = stored(1_000, 400);
        let mut t0 = tick(0);
        t0.repair_events = vec![(
            "msg-1".to_string(),
            RepairEvent::HandedOff {
                epoch: 1,
                at: ORIGIN_SECS,
            },
        )];
        let mut ticks = vec![t0];
        ticks.extend(after_damage(damaged_at(
            10,
            10_000,
            "UPDATE delivery_repair SET at = 'soon';",
        )));
        let trace = h.run("normal-tier3", ticks);
        assert_unknown_from(&trace, 1);
    }

    #[test]
    fn a_store_corrupt_at_the_first_open_is_state_unknown() {
        let (config, _file) = temp_store();
        let connection = Connection::open(&config.path).unwrap();
        crate::scheduler_store::initialize(&connection).unwrap();
        connection
            .execute_batch("INSERT INTO scheduler_fairness_usage VALUES ('local', 'acct-a', '01');")
            .unwrap();
        drop(connection);
        let mut h = harness(1_000, 400, 0).with_state_store(config).unwrap();
        assert_eq!(h.state_known(), Some(false));
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::AccountMailPayload, None));
        t0.band2_items = vec![body_item("m1", 10)];
        let trace = h.run("normal-tier3", vec![t0]);
        assert_eq!(trace.events[0].decision, "StateUnknown");
        assert!(trace.events[0].restart.is_none());
    }

    #[test]
    fn the_trace_marks_the_restart_point() {
        let (mut h, _file) = stored(1_000, 400);
        let trace = h.run("normal-tier3", vec![tick(0), restart_at(5, 50), tick(60)]);
        let json: serde_json::Value = serde_json::from_str(&trace.to_json()).unwrap();
        let events = json["events"].as_array().unwrap();
        assert!(events[0]["restart"].is_null());
        assert!(events[2]["restart"].is_null());
        let mark = &events[1]["restart"];
        assert_eq!(mark["stopped_at_ms"], 5);
        assert_eq!(mark["resumed_at_ms"], 50);
        assert_eq!(mark["state_known"], true);
        assert_eq!(
            mark["stored_state"],
            "scheduling_state=readable routes=0 fairness_scopes=0 repairs=0"
        );
    }

    #[test]
    #[should_panic(expected = "needs Harness::with_state_store")]
    fn a_restart_without_a_store_is_a_scenario_bug() {
        harness(1_000, 400, 0).run("normal-tier3", vec![restart_at(0, 10)]);
    }

    #[test]
    #[should_panic(expected = "must stop at or after the previous tick")]
    fn a_restart_that_stops_before_the_previous_tick_is_a_scenario_bug() {
        let (mut h, _file) = stored(1_000, 400);
        h.run("normal-tier3", vec![tick(0), tick(30), restart_at(20, 50)]);
    }

    #[test]
    fn a_restart_may_stop_at_the_previous_tick() {
        let (mut h, _file) = stored(1_000, 400);
        let trace = h.run("normal-tier3", vec![tick(0), tick(30), restart_at(30, 50)]);
        assert_eq!(trace.events[2].restart.as_ref().unwrap().stopped_at_ms, 30);
    }

    #[test]
    #[should_panic(expected = "script a LinkDrop first")]
    fn a_restart_during_an_ocp_session_is_a_scenario_bug() {
        let (mut h, _file) = stored(1_000, 400);
        h.enqueue_ocp("m1", 100);
        let mut t0 = tick(0);
        t0.work_kinds.push((WorkKind::AccountMailPayload, None));
        t0.ocp = Some(OcpEvent::Start { bytes: 10 });
        h.run("normal-tier3", vec![t0, restart_at(5, 10)]);
    }
}
