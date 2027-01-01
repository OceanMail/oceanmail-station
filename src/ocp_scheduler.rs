//! Route admission for `oceanmail-ocp station` (station #21, slice 1:
//! #625): the daemon asks the durable route-backoff store before each call
//! it places and records how the call ended.
//!
//! [`OcpScheduler`] wraps [`DurableScheduler`] on the Station state database
//! (`--state-db PATH`, the same file and tables as the `oceanmail-station`
//! start check in [`crate::scheduling_state`]). Every recorded outcome is
//! saved before [`OcpScheduler::record`] returns, so a restart keeps a
//! peer's backoff; time spent stopped is credited to no one
//! ([`crate::scheduler_store`]).
//!
//! What is recorded (Primary's D3 ruling on #21, option (b): no `Progress`
//! marker in this slice):
//!
//! - a dial that got no session: `NoProgress`;
//! - a session that ran to `Complete`, or in which any item got custody
//!   `Stored` in either direction: `RouteEstablished`;
//! - any other session end: `NoProgress`, except a local I/O failure
//!   (`SessionEnd::Io`) or a scheduler preemption (`SessionEnd::Preempted`,
//!   station #667), which say nothing about the route and record nothing
//!   ([`CallOutcome::Local`]).
//!
//! When the stored state can't be read back, the scheduler is
//! [`OcpScheduler::Unknown`]: the daemon places no calls of its own (sends
//! and pulls), still answers inbound calls, and says so at start (D2). An
//! empty history would admit every peer, so an unreadable one is never
//! treated as empty. A database that can't be opened, or whose tables can't
//! be made, is an error at start instead, as with `--approval-db`.
//!
//! Band 2 selection (#21, slice 3: #645): with `--state-db`, a call offers
//! the items [`OcpScheduler::select_band2`] picks from the peer's queue,
//! within the lease's payload grant less the teardown reserve. Each item's
//! scope is its sender's Station account (Primary's D6 ruling on #21):
//! [`SenderClass`] says how the daemon read the envelope, and
//! [`band2_item`] makes the candidate. Its cost is its size at the route's
//! rate (slice 4, station #805): measured over the route's last calls
//! ([`crate::ocp_throughput`]), or `OCEANMAIL_BAND2_ESTIMATE_BPS` while it
//! has none ([`estimated_airtime`]). Items not selected stay
//! queued for the next call: there is no second queue. Every selection
//! that charges a scope is saved before it returns, so a restart keeps the
//! charges.
//!
//! The clock is the caller's monotonic `now` (time since the process
//! started), as in [`crate::route_admission`].

use crate::band2_fairness::{
    AirtimeCost, Group, Item, ItemKind, Scope, Selection, SelectionPolicy,
};
use crate::capacity_tier::{CapacityTier, TierWeights};
use crate::ocp::session::{CallerReport, SessionEnd};
use crate::ocp::wire::CustodyStatus;
use crate::ocp_throughput::Rate;
use crate::route_admission::{Admission, AttemptOutcome, AttemptPolicy};
use crate::scheduler_store::{self, DurableScheduler};
use crate::station_policy::TierUse;
use rusqlite::Connection;
use std::path::Path;
use std::time::Duration;

/// Route admission for the calls this Station places.
#[derive(Debug)]
pub enum OcpScheduler {
    /// The stored state was read back; calls are admitted per peer.
    Known(Box<DurableScheduler>),
    /// The stored state can't be read back. No automatic calls.
    Unknown { reason: String },
}

/// Whether a call to a peer may start now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallGate {
    Admit,
    /// The peer is backing off; `retry_not_before` is on the caller's clock.
    Deny {
        retry_not_before: Duration,
    },
    /// The stored state is unknown: no automatic calls at all.
    StateUnknown,
}

/// How a call this Station placed ended, for the route's backoff.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallOutcome {
    /// The dial got no session.
    DialFailed,
    /// A session ran; `established` when it completed or any item got
    /// custody `Stored`.
    Session { established: bool },
    /// A local end: a failure (queue, store or data port) or a scheduler
    /// preemption (station #667). Nothing is recorded.
    Local,
}

impl CallOutcome {
    /// Classify a finished caller session (see the module doc).
    pub fn of_session(rep: &CallerReport) -> Self {
        if matches!(
            rep.end,
            SessionEnd::Io { .. } | SessionEnd::Preempted { .. }
        ) {
            return CallOutcome::Local;
        }
        let stored = rep.custody.contains(&Some(CustodyStatus::Stored))
            || rep
                .custody_given
                .iter()
                .any(|c| c.status == CustodyStatus::Stored);
        CallOutcome::Session {
            established: rep.end == SessionEnd::Complete || stored,
        }
    }

    fn attempt(self) -> Option<AttemptOutcome> {
        match self {
            CallOutcome::DialFailed => Some(AttemptOutcome::NoProgress),
            CallOutcome::Session { established: true } => Some(AttemptOutcome::RouteEstablished),
            CallOutcome::Session { established: false } => Some(AttemptOutcome::NoProgress),
            CallOutcome::Local => None,
        }
    }
}

impl OcpScheduler {
    /// Open the scheduler store in the Station state database at `path`.
    /// An error means the database can't be opened or its tables can't be
    /// made; a store that can't be read back gives [`OcpScheduler::Unknown`].
    pub fn open(path: &Path, policy: AttemptPolicy, now: Duration) -> Result<Self, String> {
        let connection = Connection::open(path).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        scheduler_store::initialize(&connection).map_err(|e| e.to_string())?;
        Ok(Self::with_connection(connection, policy, now))
    }

    /// [`Self::open`] on a connection whose tables exist.
    pub fn with_connection(connection: Connection, policy: AttemptPolicy, now: Duration) -> Self {
        match DurableScheduler::open(connection, policy, now) {
            Ok(s) => OcpScheduler::Known(Box::new(s)),
            Err(e) => OcpScheduler::Unknown {
                reason: e.to_string(),
            },
        }
    }

    pub fn state_known(&self) -> bool {
        matches!(self, OcpScheduler::Known(_))
    }

    /// One line for the start-up log.
    pub fn summary(&self, now: Duration) -> String {
        match self {
            OcpScheduler::Known(s) => {
                let (routes, _) = s.snapshot(now);
                let backing_off = routes
                    .entries
                    .iter()
                    .filter(|e| !e.backoff_remaining.is_zero())
                    .count();
                format!(
                    "route admission: on, {} peer(s) on record, {backing_off} backing off",
                    routes.entries.len()
                )
            }
            OcpScheduler::Unknown { reason } => format!(
                "route admission: state unknown ({reason}): no automatic calls; inbound calls are still answered"
            ),
        }
    }

    /// Whether a call to `peer` may start at `now`. Reads only.
    pub fn gate(&self, peer: &str, now: Duration) -> CallGate {
        match self {
            OcpScheduler::Unknown { .. } => CallGate::StateUnknown,
            OcpScheduler::Known(s) => match s.admit(peer, now) {
                Admission::Admit => CallGate::Admit,
                Admission::Deny { retry_not_before } => CallGate::Deny { retry_not_before },
            },
        }
    }

    /// Record how a call to `peer` ended and save it. An error is a failed
    /// save (or a refused outcome); the in-memory state keeps the outcome,
    /// which is the stricter one, and [`Self::retry_save`] tries again.
    pub fn record(
        &mut self,
        peer: &str,
        now: Duration,
        outcome: CallOutcome,
    ) -> Result<(), String> {
        let OcpScheduler::Known(s) = self else {
            return Ok(());
        };
        let Some(outcome) = outcome.attempt() else {
            return Ok(());
        };
        s.record_outcome(peer.to_string(), now, outcome)
            .map_err(|e| e.to_string())
    }

    /// Save again after a failed save; nothing to do otherwise.
    pub fn retry_save(&mut self, now: Duration) -> Result<(), String> {
        match self {
            OcpScheduler::Known(s) if s.has_unsaved_changes() => {
                s.persist(now).map_err(|e| e.to_string())
            }
            _ => Ok(()),
        }
    }
}

/// The scope identity of every item with no Station account binding
/// (D6): not an address, so it can't be any account's.
pub const UNBOUND: &str = "(unbound)";

/// How the daemon read a queued item's envelope, for its Band 2 scope
/// (Primary's D6 ruling on #21).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SenderClass {
    /// The sender is an account of this Station (its domain is one of the
    /// local mail domains): local work, one scope per account.
    Local { account: String },
    /// The sender belongs to another Station: relay work, one scope per
    /// sending Station, by its mail domain.
    Relay { domain: String },
    /// No account binding: a null sender (`<>`), an envelope that is not a
    /// mail item or can't be read now. One shared local scope, [`UNBOUND`].
    Unbound,
}

impl SenderClass {
    /// The fairness scope. Identities are compared lowercase, so one
    /// account is one scope however its address is spelt.
    pub fn scope(&self) -> Scope {
        match self {
            SenderClass::Local { account } => Scope {
                group: Group::Local,
                identity: account.to_ascii_lowercase(),
            },
            SenderClass::Relay { domain } => Scope {
                group: Group::Relay,
                identity: domain.to_ascii_lowercase(),
            },
            SenderClass::Unbound => Scope {
                group: Group::Local,
                identity: UNBOUND.to_string(),
            },
        }
    }
}

/// The airtime `bytes` take at `bps` bits per second, rounded up to whole
/// milliseconds: at `OCEANMAIL_BAND2_ESTIMATE_BPS`, or at a route's
/// measured rate ([`crate::ocp_throughput`]). `bps` is never 0 (the policy
/// refuses it, and a measured rate is at least 1); 0 is read as 1.
pub fn estimated_airtime(bytes: u64, bps: u64) -> Duration {
    let bits = u128::from(bytes) * 8 * 1000;
    let ms = bits.div_ceil(u128::from(bps.max(1)));
    Duration::from_millis(u64::try_from(ms).unwrap_or(u64::MAX))
}

/// How a route's capacity tier shapes its Band 2 items (station #817,
/// ADR-007): the tier applied ([`crate::ocp_throughput::RouteTier::applied`])
/// and the policy's per-tier cost multipliers.
#[derive(Clone, Copy, Debug)]
pub struct TierCost<'a> {
    pub tier: CapacityTier,
    pub weights: &'a TierWeights,
}

/// One queued item as a Band 2 candidate. `name` is its queue file name
/// (and id), `order` its place in the queue (oldest first). Each item is a
/// whole message, so it is a `Body` of its own. Its cost is its bytes at
/// the route's `rate` ([`crate::ocp_throughput`], station #805): measured
/// when the route has samples, the estimate otherwise. That airtime is
/// scaled for the route's tier ([`TierWeights::scaled`], station #817),
/// with the relay multiplier on another Station's mail, as the scheduling
/// harness does. Never more than `budget`: an item too big for one call's
/// budget can still go, alone, when its scope is due, instead of waiting
/// for ever.
pub fn band2_item(
    name: &str,
    order: u32,
    class: &SenderClass,
    bytes: u64,
    rate: Rate,
    tier: TierCost<'_>,
    budget: Duration,
) -> Item {
    let relay = matches!(class, SenderClass::Relay { .. });
    let airtime = tier
        .weights
        .scaled(estimated_airtime(bytes, rate.bps()), tier.tier, relay)
        .min(budget);
    Item {
        id: name.to_string(),
        scope: class.scope(),
        message_id: name.to_string(),
        kind: ItemKind::Body,
        cost: match rate {
            Rate::Measured(_) => AirtimeCost::Measured(airtime),
            Rate::Estimated(_) => AirtimeCost::Estimated(airtime),
        },
        recipient_order: order,
        important: false,
        body_already_present: false,
    }
}

/// Whether a queued item is eligible in `tier` (station #817, ADR-007).
/// Queued mail is ordinary payload, which every tier keeps eligible
/// ([`crate::capacity_tier::tier_allows`] defers only background content),
/// except for ADR-007's survival relay rule: in Tier 0 another Station's
/// mail ([`SenderClass::Relay`]) waits unless withholding it would hurt
/// its delivery, which the daemon can tell for two of the ADR's examples:
/// a very small message (at most `rules.survival_small_bytes`), and one
/// stranded in the queue (at least `rules.survival_stranded`; `queued_for`
/// is `None` when the item's age can't be read). The other examples need
/// facts the daemon doesn't have yet (reachability, partial transfer,
/// other routes), so they don't lift the rule. Mail of this Station's own
/// accounts, and mail with no account binding, always stays eligible.
pub fn tier_admits(
    tier: CapacityTier,
    class: &SenderClass,
    bytes: u64,
    queued_for: Option<Duration>,
    rules: &TierUse,
) -> bool {
    if tier != CapacityTier::Survival || !matches!(class, SenderClass::Relay { .. }) {
        return true;
    }
    bytes <= rules.survival_small_bytes
        || queued_for.is_some_and(|age| age >= rules.survival_stranded)
}

impl OcpScheduler {
    /// Pick this call's items from `candidates` within `budget`, charge the
    /// scopes, and save the charges before returning. An error is a failed
    /// save, or an unknown state: the caller then offers nothing this call
    /// (the in-memory ledger keeps the charge, which errs toward a smaller
    /// share, and the next save carries it).
    pub fn select_band2(
        &mut self,
        policy: &SelectionPolicy,
        now: Duration,
        candidates: Vec<Item>,
        budget: Duration,
    ) -> Result<Selection, String> {
        match self {
            OcpScheduler::Unknown { reason } => Err(format!("state unknown ({reason})")),
            OcpScheduler::Known(s) => s
                .select_band2(policy, now, candidates, budget)
                .map_err(|e| e.to_string()),
        }
    }

    /// `scope`'s decayed charge as of `now`; zero when the state is
    /// unknown. Reads only.
    pub fn band2_used(&self, scope: &Scope, now: Duration) -> Duration {
        match self {
            OcpScheduler::Known(s) => s.used(scope, now),
            OcpScheduler::Unknown { .. } => Duration::ZERO,
        }
    }
}

/// What a read-only look at the scheduler store found (station #644,
/// `oceanmail-ocp state-check`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreCheck {
    /// The stored state reads back: the link admits calls per peer.
    Readable { routes: usize, backing_off: usize },
    /// No scheduler tables yet: the link has not run with this database.
    /// It starts with an empty history, as on a first start.
    NoState,
    /// The stored state can't be read back: the link places no automatic
    /// calls (it still answers inbound ones) until it is repaired.
    Refused { reason: String },
}

/// Look at the scheduler store in the database at `path` without changing
/// it: opened read-only, nothing created. An error means the database
/// can't be opened or read at all, as when the link fails to start.
pub fn check_store(path: &Path) -> Result<StoreCheck, String> {
    use rusqlite::OpenFlags;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    if stand_in_missing_tables(&connection)? == 0 {
        return Ok(StoreCheck::NoState);
    }
    Ok(match scheduler_store::load(&connection) {
        Ok((routes, _)) => StoreCheck::Readable {
            routes: routes.entries.len(),
            backing_off: routes
                .entries
                .iter()
                .filter(|e| !e.backoff_remaining.is_zero())
                .count(),
        },
        Err(e) => StoreCheck::Refused {
            reason: e.to_string(),
        },
    })
}

/// Count the scheduler tables present in `connection`'s database. When at
/// least one is present, stand in an empty `TEMP` table for each missing
/// one, from the same DDL as `scheduler_store::initialize`: the link's
/// start creates a missing table before it loads, so one table without the
/// other is not a refusal. A TEMP table is private to this connection, and
/// the database file is not written.
fn stand_in_missing_tables(connection: &Connection) -> Result<usize, String> {
    let mut missing = Vec::new();
    for table in scheduler_store::Table::ALL {
        let n: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table.name()],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        if n == 0 {
            missing.push(table);
        }
    }
    let present = scheduler_store::Table::ALL.len() - missing.len();
    if present > 0 {
        for table in missing {
            connection
                .execute_batch(&table.create_sql(true))
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(present)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No tier multiplier: the cost is the airtime.
    fn flat() -> TierCost<'static> {
        static FLAT: std::sync::OnceLock<TierWeights> = std::sync::OnceLock::new();
        TierCost {
            tier: CapacityTier::Unrestricted,
            weights: FLAT.get_or_init(|| TierWeights::new([100; 5], [100; 5]).unwrap()),
        }
    }

    fn rules() -> TierUse {
        TierUse {
            sample_max_age: secs(21_600),
            min_sample_bytes: 4096,
            survival_small_bytes: 1024,
            survival_stranded: secs(86_400),
        }
    }

    /// Station #817: the route's tier scales each item's cost, with the
    /// relay multiplier on top for another Station's mail, and the cap at
    /// the budget still holds.
    #[test]
    fn band2_cost_is_scaled_for_the_route_tier() {
        let weights =
            TierWeights::new([400, 200, 150, 120, 100], [200, 150, 120, 100, 100]).unwrap();
        let local = SenderClass::Local {
            account: "a1@a.test".into(),
        };
        let relay = SenderClass::Relay {
            domain: "c.test".into(),
        };
        let cost = |class: &SenderClass, tier| {
            band2_item(
                "n",
                0,
                class,
                1250,
                Rate::Measured(1000),
                TierCost {
                    tier,
                    weights: &weights,
                },
                secs(600),
            )
            .cost
        };
        let m = |ms| AirtimeCost::Measured(Duration::from_millis(ms));
        assert_eq!(cost(&local, CapacityTier::Unrestricted), m(10_000));
        assert_eq!(cost(&relay, CapacityTier::Unrestricted), m(10_000));
        assert_eq!(cost(&local, CapacityTier::Constrained), m(15_000));
        assert_eq!(cost(&relay, CapacityTier::Constrained), m(18_000));
        assert_eq!(cost(&local, CapacityTier::Survival), m(40_000));
        assert_eq!(cost(&relay, CapacityTier::Survival), m(80_000));
        assert_eq!(
            cost(&SenderClass::Unbound, CapacityTier::Survival),
            m(40_000)
        );
        let capped = band2_item(
            "n",
            0,
            &relay,
            1250,
            Rate::Measured(1000),
            TierCost {
                tier: CapacityTier::Survival,
                weights: &weights,
            },
            secs(60),
        );
        assert_eq!(capped.cost, AirtimeCost::Measured(secs(60)));
    }

    /// Station #817, ADR-007's survival relay rule: in Tier 0 another
    /// Station's mail waits unless it is very small or stranded; own mail
    /// and unbound mail stay eligible, and every other tier admits all.
    #[test]
    fn survival_defers_relay_mail_unless_small_or_stranded() {
        let relay = SenderClass::Relay {
            domain: "c.test".into(),
        };
        let local = SenderClass::Local {
            account: "a1@a.test".into(),
        };
        let rules = rules();
        let survival = CapacityTier::Survival;
        let fresh = Some(secs(60));
        assert!(!tier_admits(survival, &relay, 1025, fresh, &rules));
        assert!(!tier_admits(survival, &relay, 1025, None, &rules));
        assert!(tier_admits(survival, &relay, 1024, fresh, &rules), "small");
        assert!(
            tier_admits(survival, &relay, 1_000_000, Some(secs(86_400)), &rules),
            "stranded"
        );
        assert!(!tier_admits(
            survival,
            &relay,
            1_000_000,
            Some(secs(86_399)),
            &rules
        ));
        for class in [local, SenderClass::Unbound] {
            assert!(tier_admits(survival, &class, 1_000_000, None, &rules));
        }
        for tier in [
            CapacityTier::Severe,
            CapacityTier::Constrained,
            CapacityTier::Normal,
            CapacityTier::Unrestricted,
        ] {
            assert!(tier_admits(tier, &relay, 1_000_000, None, &rules));
        }
    }

    /// Station #645: each sender class has its own scope, and one account
    /// is one scope however it is spelt.
    #[test]
    fn band2_scopes_follow_the_sender() {
        let local = SenderClass::Local {
            account: "Crew@A.test".into(),
        };
        assert_eq!(
            local.scope(),
            Scope {
                group: Group::Local,
                identity: "crew@a.test".into()
            }
        );
        assert_eq!(
            SenderClass::Relay {
                domain: "C.test".into()
            }
            .scope(),
            Scope {
                group: Group::Relay,
                identity: "c.test".into()
            }
        );
        let unbound = SenderClass::Unbound.scope();
        assert_eq!(unbound.group, Group::Local);
        assert_eq!(unbound.identity, UNBOUND);
        assert!(!unbound.identity.contains('@'), "no account can be it");
    }

    #[test]
    fn band2_cost_is_an_estimate_capped_at_the_budget() {
        assert_eq!(estimated_airtime(125, 1000), Duration::from_secs(1));
        // Rounded up to the next millisecond.
        assert_eq!(estimated_airtime(1, 3), Duration::from_millis(2667));
        assert_eq!(estimated_airtime(0, 1000), Duration::ZERO);
        assert_eq!(estimated_airtime(1, 0), Duration::from_secs(8));
        let class = SenderClass::Unbound;
        let item = band2_item(
            "n1",
            7,
            &class,
            1250,
            Rate::Estimated(1000),
            flat(),
            Duration::from_secs(60),
        );
        assert_eq!(item.id, "n1");
        assert_eq!(item.recipient_order, 7);
        assert_eq!(item.kind, ItemKind::Body);
        assert_eq!(item.cost, AirtimeCost::Estimated(Duration::from_secs(10)));
        // Too big for the whole budget: it costs the budget, so it can
        // still go on its own.
        let big = band2_item(
            "n2",
            0,
            &class,
            1_000_000,
            Rate::Estimated(1000),
            flat(),
            Duration::from_secs(60),
        );
        assert_eq!(big.cost, AirtimeCost::Estimated(Duration::from_secs(60)));
    }

    /// Station #805: at a route's measured rate the cost is marked
    /// measured, with the same rounding and the same cap at the budget.
    #[test]
    fn band2_cost_at_a_measured_rate_is_marked_measured() {
        let class = SenderClass::Unbound;
        let item = band2_item(
            "n1",
            0,
            &class,
            1250,
            Rate::Measured(4000),
            flat(),
            secs(60),
        );
        assert_eq!(
            item.cost,
            AirtimeCost::Measured(Duration::from_millis(2500))
        );
        let big = band2_item(
            "n2",
            0,
            &class,
            1_000_000,
            Rate::Measured(4000),
            flat(),
            secs(60),
        );
        assert_eq!(big.cost, AirtimeCost::Measured(secs(60)));
    }

    /// The wrapper charges and saves through the durable store; an unknown
    /// state selects nothing.
    #[test]
    fn band2_selection_is_charged_and_saved() {
        let path = db("band2");
        let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        let class = SenderClass::Local {
            account: "a1@a.test".into(),
        };
        let selection = s
            .select_band2(
                &SelectionPolicy::new(1, 1, 4).unwrap(),
                secs(0),
                vec![band2_item(
                    "n1",
                    0,
                    &class,
                    125,
                    Rate::Estimated(1000),
                    flat(),
                    secs(60),
                )],
                secs(60),
            )
            .unwrap();
        assert_eq!(selection.selected, ["n1"]);
        assert!(selection.any_estimated);
        assert_eq!(s.band2_used(&class.scope(), secs(0)), secs(1));
        drop(s);
        let s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        assert_eq!(s.band2_used(&class.scope(), secs(0)), secs(1), "saved");
        let mut unknown = OcpScheduler::Unknown {
            reason: "test".into(),
        };
        assert!(unknown
            .select_band2(
                &SelectionPolicy::new(1, 1, 4).unwrap(),
                secs(0),
                Vec::new(),
                secs(60)
            )
            .is_err());
        assert_eq!(unknown.band2_used(&class.scope(), secs(0)), Duration::ZERO);
        let _ = std::fs::remove_file(&path);
    }
    use crate::ocp::session::CustodyEvent;
    use crate::ocp::session::PeerAuthStatus;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn policy() -> AttemptPolicy {
        AttemptPolicy::new(secs(60), secs(3600)).unwrap()
    }

    fn db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "oceanmail-ocp-scheduler-{}-{tag}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn report(end: SessionEnd) -> CallerReport {
        CallerReport {
            peer_station: Some("peerb".into()),
            version: Some((0, 2)),
            peer_auth: PeerAuthStatus::Unauthenticated,
            custody: vec![],
            item_bytes_sent: 0,
            item_bytes_received: 0,
            item_bytes_sent_by_fp: Default::default(),
            item_bytes_received_by_fp: Default::default(),
            turns: 0,
            peer_progress: vec![],
            peer_offered: 0,
            wanted_from_peer: 0,
            declined: 0,
            custody_given: vec![],
            progress_received: 0,
            progress_sent: 0,
            timeline: vec![],
            tx_ms: None,
            ptt_keydowns: 0,
            end,
        }
    }

    #[test]
    fn session_ends_map_to_the_recorded_outcome() {
        let closed = || SessionEnd::LinkClosed { phase: "offer" };
        assert_eq!(
            CallOutcome::of_session(&report(SessionEnd::Complete)),
            CallOutcome::Session { established: true }
        );
        assert_eq!(
            CallOutcome::of_session(&report(closed())),
            CallOutcome::Session { established: false }
        );
        let peer_error = SessionEnd::PeerError {
            code: 1,
            reason: "x".into(),
        };
        assert_eq!(
            CallOutcome::of_session(&report(peer_error)),
            CallOutcome::Session { established: false }
        );
        assert_eq!(
            CallOutcome::of_session(&report(SessionEnd::Io {
                detail: "disk".into()
            })),
            CallOutcome::Local
        );
        // Station #667: a preemption is not a failed route.
        assert_eq!(
            CallOutcome::of_session(&report(SessionEnd::Preempted { phase: "items" })),
            CallOutcome::Local
        );
        // Custody Stored in either direction establishes the route even
        // when the link then drops.
        let mut ours = report(closed());
        ours.custody = vec![None, Some(CustodyStatus::Stored)];
        assert_eq!(
            CallOutcome::of_session(&ours),
            CallOutcome::Session { established: true }
        );
        let mut theirs = report(closed());
        theirs.custody_given = vec![CustodyEvent {
            index: 0,
            fp: "f".into(),
            size: 1,
            status: CustodyStatus::Stored,
            repeat: false,
        }];
        assert_eq!(
            CallOutcome::of_session(&theirs),
            CallOutcome::Session { established: true }
        );
        // A refusal is not custody.
        let mut refused = report(closed());
        refused.custody = vec![Some(CustodyStatus::Refused)];
        assert_eq!(
            CallOutcome::of_session(&refused),
            CallOutcome::Session { established: false }
        );
    }

    #[test]
    fn a_failed_dial_backs_off_and_survives_a_reopen() {
        let path = db("reopen");
        let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        assert_eq!(s.gate("peerb", secs(0)), CallGate::Admit);
        s.record("peerb", secs(10), CallOutcome::DialFailed)
            .unwrap();
        assert_eq!(
            s.gate("peerb", secs(11)),
            CallGate::Deny {
                retry_not_before: secs(70)
            }
        );
        assert_eq!(s.gate("peerc", secs(11)), CallGate::Admit);
        drop(s);
        // A new process: its clock starts again, and the 59 s still owed
        // are owed in full.
        let s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        assert!(
            s.summary(secs(0)).contains("1 backing off"),
            "{}",
            s.summary(secs(0))
        );
        assert_eq!(
            s.gate("peerb", secs(0)),
            CallGate::Deny {
                retry_not_before: secs(60)
            }
        );
        assert_eq!(s.gate("peerb", secs(60)), CallGate::Admit);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_established_session_clears_the_backoff_and_a_local_failure_records_nothing() {
        let path = db("clear");
        let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        s.record("peerb", secs(0), CallOutcome::Local).unwrap();
        assert_eq!(s.gate("peerb", secs(0)), CallGate::Admit);
        s.record("peerb", secs(0), CallOutcome::DialFailed).unwrap();
        s.record(
            "peerb",
            secs(60),
            CallOutcome::Session { established: false },
        )
        .unwrap();
        // Two failures in a row: 120 s from the second.
        assert_eq!(
            s.gate("peerb", secs(61)),
            CallGate::Deny {
                retry_not_before: secs(180)
            }
        );
        s.record(
            "peerb",
            secs(180),
            CallOutcome::Session { established: true },
        )
        .unwrap();
        assert_eq!(s.gate("peerb", secs(180)), CallGate::Admit);
        drop(s);
        let s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        assert_eq!(s.gate("peerb", secs(0)), CallGate::Admit);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn an_unreadable_store_makes_no_calls() {
        let path = db("corrupt");
        drop(OcpScheduler::open(&path, policy(), secs(0)).unwrap());
        let c = Connection::open(&path).unwrap();
        c.execute(
            "INSERT INTO scheduler_route_backoff VALUES ('peerb', 1, 'soon', NULL)",
            [],
        )
        .unwrap();
        drop(c);
        let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        assert!(!s.state_known());
        assert_eq!(s.gate("peerb", secs(0)), CallGate::StateUnknown);
        assert_eq!(s.gate("peerc", secs(0)), CallGate::StateUnknown);
        assert!(s.summary(secs(0)).contains("no automatic calls"));
        // Nothing is recorded or saved over the unreadable state.
        s.record("peerc", secs(1), CallOutcome::DialFailed).unwrap();
        s.retry_save(secs(1)).unwrap();
        let c = Connection::open(&path).unwrap();
        let n: i64 = c
            .query_row("SELECT count(*) FROM scheduler_route_backoff", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(n, 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_database_that_cannot_be_opened_is_an_error() {
        let dir = std::env::temp_dir().join("oceanmail-ocp-scheduler-no-such-dir");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(OcpScheduler::open(&dir.join("x.db"), policy(), secs(0)).is_err());
    }

    #[test]
    fn the_store_check_reads_without_changing_anything() {
        let path = db("check");
        // No file: can't be opened (read-only opens create nothing).
        assert!(check_store(&path).is_err());
        assert!(!path.exists());
        // A database without the tables: nothing stored yet.
        drop(Connection::open(&path).unwrap());
        assert_eq!(check_store(&path), Ok(StoreCheck::NoState));
        let tables = |p: &Path| -> i64 {
            Connection::open(p)
                .unwrap()
                .query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(tables(&path), 0, "the check made no tables");
        // peerb backing off; peerd failed but its backoff has run out; peerc
        // failed, then established (a clean record is not kept).
        let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
        s.record("peerd", secs(0), CallOutcome::DialFailed).unwrap();
        s.record("peerc", secs(0), CallOutcome::DialFailed).unwrap();
        s.record("peerb", secs(30), CallOutcome::DialFailed)
            .unwrap();
        s.record(
            "peerc",
            secs(60),
            CallOutcome::Session { established: true },
        )
        .unwrap();
        drop(s);
        assert_eq!(
            check_store(&path),
            Ok(StoreCheck::Readable {
                routes: 2,
                backing_off: 1
            })
        );
        // A row that can't be read back: refused, and left as it is.
        let c = Connection::open(&path).unwrap();
        c.execute(
            "UPDATE scheduler_route_backoff SET backoff_remaining_nanos = 'soon' \
             WHERE route = 'peerb'",
            [],
        )
        .unwrap();
        drop(c);
        let StoreCheck::Refused { reason } = check_store(&path).unwrap() else {
            panic!("a damaged store reads as refused");
        };
        assert!(reason.contains("corrupt"), "{reason}");
        assert!(!OcpScheduler::open(&path, policy(), secs(0))
            .unwrap()
            .state_known());
        // A file that is not a database can't be opened at all.
        std::fs::write(&path, b"not a database, just text that is long enough").unwrap();
        assert!(check_store(&path).is_err());
        let _ = std::fs::remove_file(&path);
    }

    /// The check's stand-in tables have the same columns as the tables
    /// `initialize` creates (#682), so a column added or renamed in the
    /// store cannot leave the doctor's check behind.
    #[test]
    fn stand_in_tables_match_the_store_schema() {
        let columns = |connection: &Connection, schema: &str, table: &str| {
            let mut stmt = connection
                .prepare(
                    "SELECT cid, name, type, \"notnull\", dflt_value, pk \
                     FROM pragma_table_info(?1, ?2) ORDER BY cid",
                )
                .unwrap();
            let rows = stmt
                .query_map([table, schema], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                })
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert!(!rows.is_empty(), "{schema}.{table} has columns");
            rows
        };
        let store = Connection::open_in_memory().unwrap();
        scheduler_store::initialize(&store).unwrap();
        for keep in scheduler_store::Table::ALL {
            let check = Connection::open_in_memory().unwrap();
            check.execute_batch(&keep.create_sql(false)).unwrap();
            assert_eq!(stand_in_missing_tables(&check), Ok(1));
            for table in scheduler_store::Table::ALL {
                let schema = if table == keep { "main" } else { "temp" };
                assert_eq!(
                    columns(&check, schema, table.name()),
                    columns(&store, "main", table.name()),
                    "{schema}.{} with {} present",
                    table.name(),
                    keep.name()
                );
            }
        }
        let empty = Connection::open_in_memory().unwrap();
        assert_eq!(stand_in_missing_tables(&empty), Ok(0));
        let made: i64 = empty
            .query_row("SELECT count(*) FROM sqlite_temp_master", [], |r| r.get(0))
            .unwrap();
        assert_eq!(made, 0, "no stand-ins without any scheduler table");
    }

    /// Codex P2 on #678: a store with only one of the two tables loads at
    /// the link's start (it creates the missing one), so the check reads
    /// it as the link would, and still writes nothing.
    #[test]
    fn a_store_missing_one_table_reads_as_the_link_would() {
        for drop_table in ["scheduler_fairness_usage", "scheduler_route_backoff"] {
            let path = db(&format!("one-{drop_table}"));
            let mut s = OcpScheduler::open(&path, policy(), secs(0)).unwrap();
            s.record("peerb", secs(0), CallOutcome::DialFailed).unwrap();
            drop(s);
            Connection::open(&path)
                .unwrap()
                .execute_batch(&format!("DROP TABLE {drop_table}"))
                .unwrap();
            let routes = usize::from(drop_table != "scheduler_route_backoff");
            assert_eq!(
                check_store(&path),
                Ok(StoreCheck::Readable {
                    routes,
                    backing_off: routes
                }),
                "{drop_table} missing"
            );
            let tables: i64 = Connection::open(&path)
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tables, 1, "the check created nothing");
            assert!(OcpScheduler::open(&path, policy(), secs(0))
                .unwrap()
                .state_known());
            let _ = std::fs::remove_file(&path);
        }
    }
}
