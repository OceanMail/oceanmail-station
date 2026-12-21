//! Lease per call and airtime metering for `oceanmail-ocp station`
//! (station #21, slice 2: #643).
//!
//! With `--state-db PATH`, every call this Station places holds one
//! [`CallLease`] on the `StationPolicy` lease (`OCEANMAIL_LEASE_SECS`,
//! `OCEANMAIL_LEASE_CONTROL_CAP_SECS`), and every placed call and answered
//! session is added to an [`AirtimeLedger`] in the same database.
//!
//! Primary's D5 ruling on #21:
//!
//! - our own calls are metered and enforced: the dial is `RouteSetup` and
//!   each attempt waits at most the smaller of [`DIAL_ATTEMPT_LIMIT`] and
//!   the lease grant; after `CONNECTED` the call asks for `Payload`, and
//!   when the dial used up the lease (`Expired`) no session starts;
//! - answered sessions are metered but never refused;
//! - a session is never cut mid-exchange: an overrun is logged and
//!   metered ([`CallLease::overrun`]), not enforced.
//!
//! The ledger keeps one row per UTC day (`utc_day = unix / 86400`) with the
//! placed and answered milliseconds; every addition is saved before
//! [`AirtimeLedger::add`] returns, so a restart keeps the day's totals.
//! The clock is the caller's: elapsed time since the call began for the
//! lease, wall time only to pick the ledger day.

use crate::lease::{Decision, EligibleWork, LeaseController, LeasePolicy, Work};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::time::Duration;

/// The longest one dial attempt waits for `CONNECTED`, as before slice 2.
pub const DIAL_ATTEMPT_LIMIT: Duration = Duration::from_secs(120);

/// The lease for one call this Station places. Never reused for another
/// call, and never rebuilt for the same one.
#[derive(Debug)]
pub struct CallLease {
    controller: LeaseController,
    duration: Duration,
}

impl CallLease {
    /// Start the lease when the dial starts. Returns the lease and the
    /// per-attempt dial limit: the smaller of [`DIAL_ATTEMPT_LIMIT`] and
    /// the `RouteSetup` grant.
    pub fn begin(policy: LeasePolicy) -> (Self, Duration) {
        let mut controller = LeaseController::new(policy);
        let grant = match controller.decide(
            Duration::ZERO,
            EligibleWork {
                necessary_route_setup: true,
                ..EligibleWork::default()
            },
        ) {
            Ok(Decision::Run {
                work: Work::RouteSetup,
                max_duration,
            }) => max_duration,
            // A non-zero lease always grants setup at its start.
            _ => policy.duration(),
        };
        let lease = Self {
            controller,
            duration: policy.duration(),
        };
        (lease, DIAL_ATTEMPT_LIMIT.min(grant))
    }

    /// After `CONNECTED`, `elapsed` since [`Self::begin`]: the time left
    /// for the session, or `None` when the dial used up the lease and no
    /// session may start. A clock that went backwards also gives `None`
    /// (fail closed).
    pub fn session(&mut self, elapsed: Duration) -> Option<Duration> {
        match self.controller.decide(
            elapsed,
            EligibleWork {
                payload: true,
                ..EligibleWork::default()
            },
        ) {
            Ok(Decision::Run {
                work: Work::Payload,
                max_duration,
            }) => Some(max_duration),
            _ => None,
        }
    }

    /// How far the call ran past its lease, `elapsed` since
    /// [`Self::begin`], if it did. Logged and metered, never enforced.
    pub fn overrun(&self, elapsed: Duration) -> Option<Duration> {
        elapsed.checked_sub(self.duration).filter(|d| !d.is_zero())
    }
}

/// Which side of the ledger airtime goes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Airtime {
    /// A call this Station placed: dial, session and teardown, including
    /// dials that got no session.
    Placed,
    /// A session a peer placed and this Station answered.
    Answered,
}

/// One UTC day's totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DayAirtime {
    pub placed: Duration,
    pub answered: Duration,
}

impl DayAirtime {
    /// One line for the journal, in whole seconds.
    pub fn summary(&self) -> String {
        format!(
            "today placed {}s, answered {}s",
            self.placed.as_secs(),
            self.answered.as_secs()
        )
    }
}

/// The UTC day number of a Unix time.
pub fn utc_day(unix: i64) -> i64 {
    unix.div_euclid(86_400)
}

/// The durable per-UTC-day airtime ledger (`ocp_airtime`) in the Station
/// state database.
#[derive(Debug)]
pub struct AirtimeLedger {
    connection: Connection,
}

const CREATE: &str = "CREATE TABLE IF NOT EXISTS ocp_airtime (
    utc_day INTEGER PRIMARY KEY,
    placed_ms INTEGER NOT NULL DEFAULT 0,
    answered_ms INTEGER NOT NULL DEFAULT 0
)";

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn duration(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

impl AirtimeLedger {
    /// Open (and make, if needed) the ledger in the database at `path`.
    pub fn open(path: &Path) -> Result<Self, String> {
        let connection = Connection::open(path).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        Self::with_connection(connection)
    }

    /// [`Self::open`] on an open connection.
    pub fn with_connection(connection: Connection) -> Result<Self, String> {
        connection
            .execute_batch(CREATE)
            .map_err(|e| e.to_string())?;
        Ok(Self { connection })
    }

    /// Add `spent` to `day` on the `kind` side, saved before returning,
    /// and give the day's new totals.
    pub fn add(&self, day: i64, kind: Airtime, spent: Duration) -> Result<DayAirtime, String> {
        let ms = millis(spent);
        let (placed, answered) = match kind {
            Airtime::Placed => (ms, 0),
            Airtime::Answered => (0, ms),
        };
        self.connection
            .execute(
                "INSERT INTO ocp_airtime (utc_day, placed_ms, answered_ms) VALUES (?1, ?2, ?3)
                 ON CONFLICT(utc_day) DO UPDATE SET
                   placed_ms = placed_ms + excluded.placed_ms,
                   answered_ms = answered_ms + excluded.answered_ms",
                params![day, placed, answered],
            )
            .map_err(|e| e.to_string())?;
        self.day(day)
    }

    /// The totals for `day`; zero when nothing was recorded.
    pub fn day(&self, day: i64) -> Result<DayAirtime, String> {
        let row = self
            .connection
            .query_row(
                "SELECT placed_ms, answered_ms FROM ocp_airtime WHERE utc_day = ?1",
                params![day],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        Ok(row.map_or_else(DayAirtime::default, |(p, a)| DayAirtime {
            placed: duration(p),
            answered: duration(a),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    fn lease(total: u64, cap: u64) -> LeasePolicy {
        LeasePolicy::new(secs(total), secs(cap)).unwrap()
    }

    fn db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "oceanmail-ocp-airtime-{}-{tag}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn the_dial_limit_is_the_smaller_of_120_s_and_the_lease() {
        assert_eq!(CallLease::begin(lease(600, 120)).1, secs(120));
        assert_eq!(CallLease::begin(lease(45, 10)).1, secs(45));
    }

    #[test]
    fn a_dial_inside_the_lease_leaves_the_rest_for_the_session() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.session(secs(90)), Some(secs(510)));
    }

    #[test]
    fn a_dial_that_used_up_the_lease_starts_no_session() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.session(secs(600)), None);
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.session(secs(700)), None);
    }

    #[test]
    fn an_overrun_is_reported_not_hidden() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert!(l.session(secs(30)).is_some());
        assert_eq!(l.overrun(secs(599)), None);
        assert_eq!(l.overrun(secs(600)), None);
        assert_eq!(l.overrun(secs(650)), Some(secs(50)));
    }

    #[test]
    fn utc_days_split_at_midnight() {
        assert_eq!(utc_day(0), 0);
        assert_eq!(utc_day(86_399), 0);
        assert_eq!(utc_day(86_400), 1);
        assert_eq!(utc_day(-1), -1);
    }

    #[test]
    fn the_ledger_adds_per_day_and_side() {
        let l = AirtimeLedger::with_connection(Connection::open_in_memory().unwrap()).unwrap();
        assert_eq!(l.day(7).unwrap(), DayAirtime::default());
        l.add(7, Airtime::Placed, Duration::from_millis(1500))
            .unwrap();
        l.add(7, Airtime::Answered, secs(2)).unwrap();
        let t = l.add(7, Airtime::Placed, secs(3)).unwrap();
        assert_eq!(
            t,
            DayAirtime {
                placed: Duration::from_millis(4500),
                answered: secs(2),
            }
        );
        assert_eq!(l.day(8).unwrap(), DayAirtime::default());
        assert_eq!(t.summary(), "today placed 4s, answered 2s");
    }

    #[test]
    fn a_reopened_ledger_keeps_the_totals() {
        let path = db("reopen");
        {
            let l = AirtimeLedger::open(&path).unwrap();
            l.add(20_000, Airtime::Placed, secs(40)).unwrap();
            l.add(20_000, Airtime::Answered, secs(5)).unwrap();
        }
        let l = AirtimeLedger::open(&path).unwrap();
        assert_eq!(
            l.day(20_000).unwrap(),
            DayAirtime {
                placed: secs(40),
                answered: secs(5),
            }
        );
        let _ = std::fs::remove_file(&path);
    }
}
