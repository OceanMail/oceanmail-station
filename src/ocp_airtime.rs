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
//! - our own calls are metered and enforced: the dial is `RouteSetup`,
//!   bounded overall by the grant ([`CallLease::dial_budget`]: each
//!   attempt waits at most the smaller of [`DIAL_ATTEMPT_LIMIT`] and the
//!   grant left, and no attempt starts once it is spent); after
//!   `CONNECTED` the call asks for `Payload`, and when the lease is gone
//!   (`Expired`, only at the very edge of the budget) no session starts;
//! - answered sessions are metered but never refused;
//! - a session is never cut mid-exchange: an overrun is logged and
//!   metered ([`CallLease::overrun`]), not enforced.
//!
//! The ledger keeps one row per UTC day (`utc_day = unix / 86400`) with the
//! placed and answered milliseconds; every addition is saved before
//! [`AirtimeLedger::add_ending`] returns, so a restart keeps the day's
//! totals. A call that spans UTC midnight is split at it, each day getting
//! its own part.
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
    dial_budget: Duration,
}

impl CallLease {
    /// Start the lease when the dial starts. Returns the lease and the
    /// per-attempt dial limit: the smaller of [`DIAL_ATTEMPT_LIMIT`] and
    /// the `RouteSetup` grant. The whole dial is bounded by
    /// [`Self::dial_budget`].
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
            dial_budget: grant,
        };
        (lease, DIAL_ATTEMPT_LIMIT.min(grant))
    }

    /// The whole dial's bound from [`Self::begin`]: the `RouteSetup` grant.
    pub fn dial_budget(&self) -> Duration {
        self.dial_budget
    }

    /// After `CONNECTED`, `elapsed` since [`Self::begin`]: the payload
    /// time the lease grants the session (`Payload`), or `None` when no
    /// session may start: the dial used up the lease, or the clock went
    /// backwards (fail closed). Band 2 selects within this grant less the
    /// teardown reserve (#645). The session itself is never cut (D5).
    pub fn session_grant(&mut self, elapsed: Duration) -> Option<Duration> {
        let decision = self.controller.decide(
            elapsed,
            EligibleWork {
                payload: true,
                ..EligibleWork::default()
            },
        );
        match decision {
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

/// What [`AirtimeLedger::add_ending`] saved: the totals of the day the
/// time ended in, and, when that addition's prune failed, why (the
/// addition is saved all the same).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Metered {
    pub today: DayAirtime,
    pub prune_error: Option<String>,
}

/// The UTC day number of a Unix time.
pub fn utc_day(unix: i64) -> i64 {
    unix.div_euclid(86_400)
}

const DAY_MS: i64 = 86_400_000;

/// Split `spent`, which ended at `end_unix_ms`, into its parts per UTC
/// day, oldest first. Nothing is lost or added at a midnight; nothing
/// spent gives one zero part on the end's day.
pub fn split_by_utc_day(end_unix_ms: i64, spent: Duration) -> Vec<(i64, Duration)> {
    let end = end_unix_ms;
    let mut at = end.saturating_sub(millis(spent));
    if at == end {
        return vec![(end.div_euclid(DAY_MS), Duration::ZERO)];
    }
    let mut parts = Vec::new();
    while at < end {
        let day = at.div_euclid(DAY_MS);
        let next = day.saturating_add(1).saturating_mul(DAY_MS).min(end);
        parts.push((day, duration(next - at)));
        at = next;
    }
    parts
}

/// The durable per-UTC-day airtime ledger (`ocp_airtime`) in the Station
/// state database.
#[derive(Debug)]
pub struct AirtimeLedger {
    connection: Connection,
    /// The day the ledger was last pruned for ([`Self::prune`]); `None`
    /// before the first prune.
    pruned_for: std::cell::Cell<Option<i64>>,
}

const CREATE: &str = "CREATE TABLE IF NOT EXISTS ocp_airtime (
    utc_day INTEGER PRIMARY KEY,
    placed_ms INTEGER NOT NULL DEFAULT 0,
    answered_ms INTEGER NOT NULL DEFAULT 0
)";

/// UTC days of airtime the ledger keeps before today (station #734): a
/// year plus margin, so a day can be compared with the same day a year
/// earlier. Rows older than that are deleted.
pub const KEEP_DAYS: i64 = 400;

/// Delete the rows older than [`KEEP_DAYS`] before `today`, and say how
/// many went.
fn prune_in(c: &Connection, today: i64) -> Result<usize, String> {
    c.execute(
        "DELETE FROM ocp_airtime WHERE utc_day < ?1",
        params![today.saturating_sub(KEEP_DAYS)],
    )
    .map_err(|e| e.to_string())
}

fn millis(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

fn duration(ms: i64) -> Duration {
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Add `spent` to `day` on the `kind` side.
fn add_in(c: &Connection, day: i64, kind: Airtime, spent: Duration) -> Result<(), String> {
    let ms = millis(spent);
    let (placed, answered) = match kind {
        Airtime::Placed => (ms, 0),
        Airtime::Answered => (0, ms),
    };
    c.execute(
        "INSERT INTO ocp_airtime (utc_day, placed_ms, answered_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(utc_day) DO UPDATE SET
           placed_ms = placed_ms + excluded.placed_ms,
           answered_ms = answered_ms + excluded.answered_ms",
        params![day, placed, answered],
    )
    .map(drop)
    .map_err(|e| e.to_string())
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

    /// [`Self::open`] on an open connection. A table already there must be
    /// one the ledger can use (`ledger_problem`); one that isn't stops the
    /// open, as `CREATE TABLE IF NOT EXISTS` alone would keep it and every
    /// later addition would fail (station #733).
    pub fn with_connection(connection: Connection) -> Result<Self, String> {
        if let Some(reason) = ledger_problem(&connection)? {
            return Err(format!("ocp_airtime: {reason}"));
        }
        connection
            .execute_batch(CREATE)
            .map_err(|e| e.to_string())?;
        Ok(Self {
            connection,
            pruned_for: std::cell::Cell::new(None),
        })
    }

    /// Add `spent` to `day` on the `kind` side, saved before returning,
    /// and give the day's new totals.
    pub fn add(&self, day: i64, kind: Airtime, spent: Duration) -> Result<DayAirtime, String> {
        add_in(&self.connection, day, kind, spent)?;
        self.day(day)
    }

    /// Add `spent`, which ended at `end_unix_ms`, on the `kind` side, split
    /// per UTC day ([`split_by_utc_day`]) in one transaction saved before
    /// returning, and give the totals of the day it ended in.
    ///
    /// The first addition of each new UTC day also prunes (station #734),
    /// inside a savepoint in that transaction (station #757): a failed
    /// prune rolls back only the savepoint, the addition is still saved,
    /// and the next addition tries the prune again. The prune's error comes
    /// back in [`Metered::prune_error`].
    pub fn add_ending(
        &self,
        end_unix_ms: i64,
        kind: Airtime,
        spent: Duration,
    ) -> Result<Metered, String> {
        self.add_parts(end_unix_ms, kind, &split_by_utc_day(end_unix_ms, spent))
    }

    /// Add measured TX already split per UTC day it was keyed on (station
    /// #755): each `(day, part)` on that day, on the `kind` side, in one
    /// transaction saved before returning, and give the totals of the day
    /// the call ended in (`end_unix_ms`).
    pub fn add_days(
        &self,
        end_unix_ms: i64,
        kind: Airtime,
        days: &[(i64, Duration)],
    ) -> Result<Metered, String> {
        self.add_parts(end_unix_ms, kind, days)
    }

    fn add_parts(
        &self,
        end_unix_ms: i64,
        kind: Airtime,
        parts: &[(i64, Duration)],
    ) -> Result<Metered, String> {
        let today = end_unix_ms.div_euclid(DAY_MS);
        let mut tx = self
            .connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        for (day, part) in parts {
            add_in(&tx, *day, kind, *part)?;
        }
        let mut pruned = false;
        let mut prune_error = None;
        if self.pruned_for.get().is_none_or(|d| d < today) {
            let savepoint = tx.savepoint().map_err(|e| e.to_string())?;
            match prune_in(&savepoint, today) {
                Ok(_) => {
                    savepoint.commit().map_err(|e| e.to_string())?;
                    pruned = true;
                }
                // Finishing the savepoint rolls back the prune alone.
                Err(e) => {
                    savepoint.finish().map_err(|e| e.to_string())?;
                    prune_error = Some(e);
                }
            }
        }
        tx.commit().map_err(|e| e.to_string())?;
        if pruned {
            self.pruned_for.set(Some(today));
        }
        Ok(Metered {
            today: self.day(today)?,
            prune_error,
        })
    }

    /// Delete the rows older than [`KEEP_DAYS`] before `today` (station
    /// #734), in its own transaction, and say how many went. The link does
    /// this when it opens the ledger; [`Self::add_ending`] does it again on
    /// the first addition of each new UTC day.
    pub fn prune(&self, today: i64) -> Result<usize, String> {
        let n = prune_in(&self.connection, today)?;
        self.pruned_for.set(Some(today));
        Ok(n)
    }

    /// The totals for `day`; zero when nothing was recorded.
    pub fn day(&self, day: i64) -> Result<DayAirtime, String> {
        day_in(&self.connection, day)
    }
}

/// Why an `ocp_airtime` already in `connection`'s database can't be the
/// ledger, or `None` when there is none or it can: it must be a table with
/// `utc_day` as its only primary key column, `placed_ms` and `answered_ms`,
/// and no other column a row can't leave out. Reads only.
fn ledger_problem(connection: &Connection) -> Result<Option<String>, String> {
    let kind: Option<String> = connection
        .query_row(
            "SELECT type FROM sqlite_master WHERE name = 'ocp_airtime'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    match kind.as_deref() {
        None | Some("table") => {}
        Some(other) => return Ok(Some(format!("a {other}, not a table"))),
    }
    let mut info = connection
        .prepare("PRAGMA table_info(ocp_airtime)")
        .map_err(|e| e.to_string())?;
    let columns = info
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, bool>(3)?,
                r.get::<_, Option<String>>(4)?.is_some(),
                r.get::<_, i64>(5)?,
            ))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .map_err(|e| e.to_string())?;
    if columns.is_empty() {
        return Ok(None);
    }
    let keys: Vec<&str> = columns
        .iter()
        .filter(|c| c.3 > 0)
        .map(|c| c.0.as_str())
        .collect();
    if keys != ["utc_day"] {
        return Ok(Some(format!(
            "primary key is ({}), not (utc_day)",
            keys.join(", ")
        )));
    }
    for want in ["placed_ms", "answered_ms"] {
        if !columns.iter().any(|c| c.0 == want) {
            return Ok(Some(format!("no {want} column")));
        }
    }
    if let Some(c) = columns
        .iter()
        .find(|c| !["utc_day", "placed_ms", "answered_ms"].contains(&c.0.as_str()) && c.1 && !c.2)
    {
        return Ok(Some(format!("column {} is NOT NULL with no default", c.0)));
    }
    Ok(None)
}

/// What a read-only look at the airtime ledger found (station #733,
/// `oceanmail-ocp state-check`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LedgerCheck {
    /// The ledger reads: the given day's totals.
    Readable(DayAirtime),
    /// No `ocp_airtime` yet: the link makes it at start.
    NoTable,
    /// The link would not start on it: [`AirtimeLedger::open`] refuses it.
    Refused { reason: String },
    /// The link starts on it, but the day's row doesn't read back: the
    /// start-up line says `today unknown`, as here (Codex P2 on #743).
    DayUnreadable { reason: String },
}

/// Look at the airtime ledger in the database at `path` without changing
/// it: opened read-only, nothing created. `day` is the UTC day to report.
/// An error means the database can't be opened or read at all.
pub fn check_ledger(path: &Path, day: i64) -> Result<LedgerCheck, String> {
    use rusqlite::OpenFlags;
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let present: bool = connection
        .query_row(
            "SELECT count(*) > 0 FROM sqlite_master WHERE name = 'ocp_airtime'",
            [],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !present {
        return Ok(LedgerCheck::NoTable);
    }
    if let Some(reason) = ledger_problem(&connection)? {
        return Ok(LedgerCheck::Refused { reason });
    }
    Ok(match day_in(&connection, day) {
        Ok(d) => LedgerCheck::Readable(d),
        Err(reason) => LedgerCheck::DayUnreadable { reason },
    })
}

/// The totals for `day` in the ledger on `c`; zero when nothing was
/// recorded that day.
fn day_in(c: &Connection, day: i64) -> Result<DayAirtime, String> {
    let row = c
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

/// Read `day`'s totals from the database at `path` without changing it
/// (station #681, the status API): opened read-only, nothing created.
/// `Ok(None)` when there is no `ocp_airtime` table, as when the link runs
/// without `--state-db` or with another database: nothing is metered here,
/// which is not the same as zero. An error means the ledger can't be read.
pub fn read_day(path: &Path, day: i64) -> Result<Option<DayAirtime>, String> {
    match open_read_only(path)? {
        Some(c) => day_in(&c, day).map(Some),
        None => Ok(None),
    }
}

/// The totals of `count` UTC days from `last` back, newest first, read
/// from the database at `path` without changing it (station #750, the
/// status API). A day with no row is zero. `Ok(None)` and errors as in
/// [`read_day`]: no `ocp_airtime` table is not zero.
pub fn read_days(
    path: &Path,
    last: i64,
    count: u32,
) -> Result<Option<Vec<(i64, DayAirtime)>>, String> {
    let Some(c) = open_read_only(path)? else {
        return Ok(None);
    };
    let first = last - i64::from(count) + 1;
    let mut statement = c
        .prepare(
            "SELECT utc_day, placed_ms, answered_ms FROM ocp_airtime
             WHERE utc_day BETWEEN ?1 AND ?2",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map(params![first, last], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                DayAirtime {
                    placed: duration(r.get(1)?),
                    answered: duration(r.get(2)?),
                },
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<std::collections::HashMap<_, _>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(Some(
        (0..i64::from(count))
            .map(|back| {
                let day = last - back;
                (day, rows.get(&day).copied().unwrap_or_default())
            })
            .collect(),
    ))
}

/// Open the database at `path` read-only; `None` when it has no
/// `ocp_airtime` table. Nothing is created or written.
fn open_read_only(path: &Path) -> Result<Option<Connection>, String> {
    use rusqlite::OpenFlags;
    let c = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| e.to_string())?;
    c.busy_timeout(Duration::from_secs(5))
        .map_err(|e| e.to_string())?;
    let present = c
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'ocp_airtime'",
            [],
            |_| Ok(()),
        )
        .optional()
        .map_err(|e| e.to_string())?
        .is_some();
    Ok(present.then_some(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Station #750: several days at once, newest first, zeros for days
    /// with no row, and the database left as it was.
    #[test]
    fn read_days_gives_each_day_newest_first_and_changes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-airtime-days-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("station.db");

        assert!(read_days(&path, 20_000, 7).is_err());
        assert!(!path.exists());
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        assert_eq!(read_days(&path, 20_000, 7), Ok(None));

        let ledger = AirtimeLedger::open(&path).unwrap();
        ledger.add(20_000, Airtime::Placed, secs(5)).unwrap();
        ledger.add(19_998, Airtime::Answered, secs(3)).unwrap();
        // Outside the window on both sides: not read.
        ledger.add(20_001, Airtime::Placed, secs(100)).unwrap();
        ledger.add(19_997, Airtime::Placed, secs(100)).unwrap();
        drop(ledger);
        let before = std::fs::read(&path).unwrap();
        let got = read_days(&path, 20_000, 3).unwrap().unwrap();
        let day = |placed, answered| DayAirtime {
            placed: secs(placed),
            answered: secs(answered),
        };
        assert_eq!(
            got,
            vec![
                (20_000, day(5, 0)),
                (19_999, day(0, 0)),
                (19_998, day(0, 3))
            ]
        );
        assert_eq!(read_days(&path, 20_000, 1).unwrap().unwrap().len(), 1);
        assert_eq!(read_days(&path, 20_000, 400).unwrap().unwrap().len(), 400);
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing written");

        // A table it can't read is an error, not zeros.
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "DROP TABLE ocp_airtime; CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY)",
            )
            .unwrap();
        assert!(read_days(&path, 20_000, 7).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Station #681: the status API's read-only view of the ledger.
    #[test]
    fn read_day_tells_absent_from_zero_and_changes_nothing() {
        let dir = std::env::temp_dir().join(format!(
            "oceanmail-airtime-read-{}-{}",
            std::process::id(),
            line!()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("station.db");

        // No database file: an error, and none is made.
        assert!(read_day(&path, 20_000).is_err());
        assert!(!path.exists());

        // A database without the table: not metered here.
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(read_day(&path, 20_000), Ok(None));
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing written");

        // The ledger: a day with no row is zero, another has its totals.
        let ledger = AirtimeLedger::open(&path).unwrap();
        ledger
            .add(20_000, Airtime::Placed, Duration::from_millis(61_500))
            .unwrap();
        ledger.add(20_000, Airtime::Answered, secs(7)).unwrap();
        drop(ledger);
        assert_eq!(
            read_day(&path, 20_000),
            Ok(Some(DayAirtime {
                placed: Duration::from_millis(61_500),
                answered: secs(7),
            }))
        );
        assert_eq!(read_day(&path, 20_001), Ok(Some(DayAirtime::default())));

        // A table it can't read: an error, never zero.
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "DROP TABLE ocp_airtime; CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY)",
        )
        .unwrap();
        drop(c);
        assert!(read_day(&path, 20_000).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    /// Station #734: rows older than KEEP_DAYS before today are pruned at
    /// open and on the first addition of each new day; the rest stay,
    /// across a restart.
    #[test]
    fn old_days_are_pruned_and_the_rest_kept() {
        let path = db("prune");
        let today: i64 = 20_500;
        let days = |l: &AirtimeLedger| -> Vec<i64> {
            let mut st = l
                .connection
                .prepare("SELECT utc_day FROM ocp_airtime ORDER BY utc_day")
                .unwrap();
            st.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let l = AirtimeLedger::open(&path).unwrap();
        for d in [today - 401, today - 400, today - 399, today] {
            add_in(&l.connection, d, Airtime::Placed, secs(5)).unwrap();
        }
        // At open: -401 goes; -400 and today stay.
        assert_eq!(l.prune(today).unwrap(), 1);
        assert_eq!(days(&l), [today - 400, today - 399, today]);
        // Nothing old: a no-op.
        assert_eq!(l.prune(today).unwrap(), 0);
        // Later the same day: no prune with the addition.
        add_in(&l.connection, today - 500, Airtime::Placed, secs(1)).unwrap();
        l.add_ending(today * DAY_MS + 1000, Airtime::Answered, secs(1))
            .unwrap();
        assert!(days(&l).contains(&(today - 500)), "same day: no prune");
        // The first addition of the next day prunes, in its transaction.
        let next = (today + 1) * DAY_MS + 5000;
        let d = l.add_ending(next, Airtime::Placed, secs(2)).unwrap();
        assert_eq!(d.today.placed, secs(2));
        assert_eq!(d.prune_error, None);
        // -400 is now 401 days before the new day: it goes too.
        assert_eq!(days(&l), [today - 399, today, today + 1]);
        drop(l);
        // A restart keeps what was kept.
        let l = AirtimeLedger::open(&path).unwrap();
        assert_eq!(l.prune(today + 1).unwrap(), 0);
        assert_eq!(days(&l), [today - 399, today, today + 1]);
        assert_eq!(l.day(today).unwrap().placed, secs(5));
        drop(l);
        let _ = std::fs::remove_file(&path);
    }

    /// Station #757: a prune that fails on the first addition of a new
    /// day rolls back alone. The call's time is saved, nothing is pruned,
    /// the error comes back, and the next addition prunes once the cause
    /// is gone.
    #[test]
    fn a_failed_prune_keeps_the_calls_time_and_is_tried_again() {
        let path = db("prune-fails");
        let today: i64 = 20_500;
        let l = AirtimeLedger::open(&path).unwrap();
        add_in(&l.connection, today - 401, Airtime::Placed, secs(5)).unwrap();
        // Only the DELETE fails: the addition's INSERT/UPDATE still works.
        l.connection
            .execute_batch(
                "CREATE TRIGGER no_prune BEFORE DELETE ON ocp_airtime
                 BEGIN SELECT RAISE(ABORT, 'prune blocked'); END",
            )
            .unwrap();
        let first = l
            .add_ending(today * DAY_MS + 60_000, Airtime::Placed, secs(7))
            .unwrap();
        assert_eq!(first.today.placed, secs(7));
        let reason = first.prune_error.expect("the prune failed");
        assert!(reason.contains("prune blocked"), "{reason}");
        assert_eq!(l.day(today).unwrap().placed, secs(7), "the call is saved");
        assert_eq!(
            l.day(today - 401).unwrap().placed,
            secs(5),
            "nothing pruned"
        );
        assert_eq!(l.pruned_for.get(), None, "the prune is still due");
        // Still blocked: the next addition is saved and tries again.
        let again = l
            .add_ending(today * DAY_MS + 70_000, Airtime::Answered, secs(3))
            .unwrap();
        assert!(again.prune_error.is_some());
        assert_eq!(l.day(today).unwrap().answered, secs(3));
        // The cause gone, the next addition prunes.
        l.connection.execute_batch("DROP TRIGGER no_prune").unwrap();
        let later = l
            .add_ending(today * DAY_MS + 80_000, Airtime::Placed, secs(1))
            .unwrap();
        assert_eq!(later.prune_error, None);
        assert_eq!(later.today.placed, secs(8));
        assert_eq!(l.day(today - 401).unwrap(), DayAirtime::default(), "pruned");
        assert_eq!(l.pruned_for.get(), Some(today));
        drop(l);
        // Everything above was committed, across a reopen.
        let l = AirtimeLedger::open(&path).unwrap();
        assert_eq!(l.day(today).unwrap().placed, secs(8));
        assert_eq!(l.day(today).unwrap().answered, secs(3));
        drop(l);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_dial_limit_is_the_smaller_of_120_s_and_the_lease() {
        assert_eq!(CallLease::begin(lease(600, 120)).1, secs(120));
        assert_eq!(CallLease::begin(lease(45, 10)).1, secs(45));
    }

    #[test]
    fn a_dial_inside_the_lease_leaves_the_rest_for_the_session() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.dial_budget(), secs(600));
        assert_eq!(l.session_grant(secs(90)), Some(secs(510)));
    }

    #[test]
    fn a_dial_that_used_up_the_lease_starts_no_session() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.session_grant(secs(600)), None);
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert_eq!(l.session_grant(secs(700)), None);
    }

    #[test]
    fn an_overrun_is_reported_not_hidden() {
        let (mut l, _) = CallLease::begin(lease(600, 120));
        assert!(l.session_grant(secs(30)).is_some());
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
    fn a_call_across_utc_midnight_is_split_at_it() {
        let midnight = 20_000 * DAY_MS;
        assert_eq!(
            split_by_utc_day(midnight + 300_000, secs(600)),
            vec![(19_999, secs(300)), (20_000, secs(300))]
        );
        // Ending exactly at midnight: all of it is the old day's.
        assert_eq!(
            split_by_utc_day(midnight, secs(600)),
            vec![(19_999, secs(600))]
        );
        assert_eq!(
            split_by_utc_day(midnight + 5, Duration::ZERO),
            vec![(20_000, Duration::ZERO)]
        );
        // Longer than a day: whole middle day, nothing lost.
        let parts = split_by_utc_day(midnight + 1000, Duration::from_millis(DAY_MS as u64 + 2000));
        assert_eq!(
            parts,
            vec![
                (19_998, Duration::from_millis(1000)),
                (19_999, Duration::from_millis(DAY_MS as u64)),
                (20_000, Duration::from_millis(1000)),
            ]
        );
    }

    /// Station #755: measured TX goes on the day it was keyed on, not
    /// back from the call's end. A call that ended 5 minutes after
    /// midnight, with 120 s keyed before it and 30 s after: `add_ending`
    /// would put all 150 s on the new day.
    #[test]
    fn add_days_charges_each_day_what_was_keyed_on_it() {
        let l = AirtimeLedger::with_connection(Connection::open_in_memory().unwrap()).unwrap();
        let midnight = 20_000 * DAY_MS;
        let t = l
            .add_days(
                midnight + 300_000,
                Airtime::Placed,
                &[(19_999, secs(120)), (20_000, secs(30))],
            )
            .unwrap();
        assert_eq!(
            t.today.placed,
            secs(30),
            "the totals of the day it ended in"
        );
        assert_eq!(l.day(19_999).unwrap().placed, secs(120));
        assert_eq!(l.day(19_999).unwrap().answered, Duration::ZERO);
        // Nothing keyed: the day it ended in still gets its totals back.
        let t = l
            .add_days(midnight + 400_000, Airtime::Answered, &[])
            .unwrap();
        assert_eq!(
            (t.today.placed, t.today.answered),
            (secs(30), Duration::ZERO)
        );
    }

    /// `add_days` prunes on a new day's first addition, as `add_ending`.
    #[test]
    fn add_days_prunes_on_a_new_day() {
        let l = AirtimeLedger::with_connection(Connection::open_in_memory().unwrap()).unwrap();
        let today: i64 = 20_500;
        add_in(&l.connection, today - 401, Airtime::Placed, secs(5)).unwrap();
        l.add_days(today * DAY_MS + 10, Airtime::Placed, &[(today, secs(1))])
            .unwrap();
        assert_eq!(l.day(today - 401).unwrap().placed, Duration::ZERO, "pruned");
        assert_eq!(l.day(today).unwrap().placed, secs(1));
    }

    #[test]
    fn add_ending_charges_each_day_its_part() {
        let l = AirtimeLedger::with_connection(Connection::open_in_memory().unwrap()).unwrap();
        let midnight = 20_000 * DAY_MS;
        let t = l
            .add_ending(midnight + 300_000, Airtime::Answered, secs(600))
            .unwrap();
        assert_eq!(t.today.answered, secs(300));
        assert_eq!(l.day(19_999).unwrap().answered, secs(300));
        assert_eq!(l.day(19_999).unwrap().placed, Duration::ZERO);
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

    /// Station #733: the read-only check reads the day, reports a missing
    /// table, refuses what the link's start refuses, and writes nothing.
    #[test]
    fn the_ledger_check_matches_the_start_and_writes_nothing() {
        let path = db("check");
        Connection::open(&path)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        assert_eq!(check_ledger(&path, 7), Ok(LedgerCheck::NoTable));
        AirtimeLedger::open(&path)
            .unwrap()
            .add(7, Airtime::Answered, secs(5))
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        assert_eq!(
            check_ledger(&path, 7),
            Ok(LedgerCheck::Readable(DayAirtime {
                placed: Duration::ZERO,
                answered: secs(5),
            }))
        );
        assert_eq!(
            check_ledger(&path, 8),
            Ok(LedgerCheck::Readable(DayAirtime::default()))
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let _ = std::fs::remove_file(&path);
        assert!(check_ledger(&path, 7).is_err(), "no database");
        assert!(!path.exists(), "the check made a database");
    }

    #[test]
    fn a_foreign_table_is_refused_by_the_check_and_the_start() {
        let cases = [
            (
                "CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY, placed_ms INTEGER)",
                "no answered_ms column",
            ),
            (
                "CREATE TABLE ocp_airtime (day INTEGER PRIMARY KEY, placed_ms, answered_ms)",
                "primary key is (day), not (utc_day)",
            ),
            (
                "CREATE TABLE ocp_airtime (utc_day, placed_ms, answered_ms)",
                "primary key is (), not (utc_day)",
            ),
            (
                "CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY, placed_ms, \
                 answered_ms, peer TEXT NOT NULL)",
                "column peer is NOT NULL with no default",
            ),
            (
                "CREATE TABLE t (x); CREATE VIEW ocp_airtime AS SELECT x FROM t",
                "a view, not a table",
            ),
        ];
        for (ddl, why) in cases {
            let path = db("foreign");
            Connection::open(&path).unwrap().execute_batch(ddl).unwrap();
            let before = std::fs::read(&path).unwrap();
            assert_eq!(
                check_ledger(&path, 7),
                Ok(LedgerCheck::Refused { reason: why.into() }),
                "{ddl}"
            );
            assert_eq!(std::fs::read(&path).unwrap(), before, "{ddl}");
            assert_eq!(
                AirtimeLedger::open(&path).unwrap_err(),
                format!("ocp_airtime: {why}")
            );
            let _ = std::fs::remove_file(&path);
        }
        // Extra columns a row can leave out are fine.
        let path = db("extra");
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY, \
                 placed_ms INTEGER NOT NULL DEFAULT 0, answered_ms INTEGER NOT NULL DEFAULT 0, \
                 note TEXT, kept INTEGER NOT NULL DEFAULT 1)",
            )
            .unwrap();
        AirtimeLedger::open(&path)
            .unwrap()
            .add(7, Airtime::Placed, secs(1))
            .unwrap();
        assert!(matches!(
            check_ledger(&path, 7),
            Ok(LedgerCheck::Readable(_))
        ));
        // A row that doesn't read back.
        Connection::open(&path)
            .unwrap()
            .execute_batch("UPDATE ocp_airtime SET placed_ms = 'x'")
            .unwrap();
        assert!(matches!(
            check_ledger(&path, 7),
            Ok(LedgerCheck::DayUnreadable { .. })
        ));
        // The link still opens it, as the check says; only the day is
        // unknown.
        assert!(AirtimeLedger::open(&path).unwrap().day(7).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
