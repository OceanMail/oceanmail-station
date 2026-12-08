//! Restart-durable storage for the ADR-008 scheduler ledgers (follow-on in
//! `docs/LEASE_CONTROLLER.md`): route-attempt backoff
//! ([`crate::route_admission`]) and Band 2 fairness usage
//! ([`crate::band2_fairness`]).
//!
//! Both trackers run on an injected monotonic clock that starts again at
//! every process start, so they are stored as clock-free snapshots
//! ([`RouteAttemptSnapshot`], [`FairnessSnapshot`]) and rebuilt with
//! `restore(.., now)`. Time the Station spent stopped is credited to no one:
//! owed backoff is owed again in full and usage does not decay while
//! stopped. A boat's wall clock can be wrong or jump at boot, and crediting
//! downtime measured by it is the fresh allowance ADR-008 says a restart or
//! reconnect must not mint.
//!
//! [`save`] replaces the whole stored state in one SQLite transaction, so a
//! power cut leaves either the previous state or the new one, never a mix.
//! [`load`] fails with [`StoreError::Corrupt`] on any row it cannot read
//! back exactly. A caller must treat that as "state unknown" and must not
//! continue as if nothing were stored: an empty history admits every route
//! and gives every scope a clean share.
//!
//! Stored values are opaque route identities, opaque scope identities and
//! durations, no message content or addresses (`docs/PHASE4_STORAGE_SECURITY.md`).
//! Numbers are stored as decimal text so u64 markers and u128 nanosecond
//! totals round-trip exactly; SQLite integers are signed 64-bit.
//!
//! The daemon only creates the tables and loads them once at start
//! ([`crate::scheduling_state`]); transport dispatch is not wired to
//! the scheduler (see `docs/LEASE_CONTROLLER.md`).

use crate::band2_fairness::{FairnessSnapshot, FairnessSnapshotEntry, Group, Scope};
use crate::route_admission::{RouteAttemptSnapshot, RouteSnapshotEntry};
use rusqlite::{params, Connection};
use std::fmt;
use std::time::Duration;

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    /// A stored row cannot be read back exactly. The stored state is
    /// unknown; do not treat it as empty.
    Corrupt(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "scheduler store: {e}"),
            StoreError::Corrupt(why) => write!(f, "scheduler store is corrupt: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

/// Create the two scheduler tables if they do not exist. Safe to call on
/// every start, on the Station's existing state database.
pub fn initialize(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS scheduler_route_backoff (\n\
             route TEXT PRIMARY KEY NOT NULL CHECK (length(route) > 0),\n\
             consecutive_failures INTEGER NOT NULL CHECK (consecutive_failures >= 0),\n\
             backoff_remaining_nanos TEXT NOT NULL,\n\
             last_progress_marker TEXT\n\
         );\n\
         CREATE TABLE IF NOT EXISTS scheduler_fairness_usage (\n\
             scope_group TEXT NOT NULL CHECK (scope_group IN ('local', 'relay')),\n\
             scope_identity TEXT NOT NULL,\n\
             usage_nanos TEXT NOT NULL,\n\
             PRIMARY KEY (scope_group, scope_identity)\n\
         );",
    )?;
    Ok(())
}

fn group_name(group: Group) -> &'static str {
    match group {
        Group::Local => "local",
        Group::Relay => "relay",
    }
}

/// Replace the stored scheduler state with these snapshots, atomically. A
/// route or scope listed twice is refused (the save fails and the previous
/// state stays); snapshots taken from a tracker never list one twice.
pub fn save(
    connection: &mut Connection,
    routes: &RouteAttemptSnapshot,
    fairness: &FairnessSnapshot,
) -> Result<(), StoreError> {
    let tx = connection.transaction()?;
    tx.execute("DELETE FROM scheduler_route_backoff", [])?;
    tx.execute("DELETE FROM scheduler_fairness_usage", [])?;
    {
        let mut insert = tx.prepare(
            "INSERT INTO scheduler_route_backoff \
             (route, consecutive_failures, backoff_remaining_nanos, last_progress_marker) \
             VALUES (?1, ?2, ?3, ?4)",
        )?;
        for entry in &routes.entries {
            insert.execute(params![
                entry.route,
                i64::from(entry.consecutive_failures),
                entry.backoff_remaining.as_nanos().to_string(),
                entry.last_progress_marker.map(|m| m.to_string()),
            ])?;
        }
        let mut insert = tx.prepare(
            "INSERT INTO scheduler_fairness_usage (scope_group, scope_identity, usage_nanos) \
             VALUES (?1, ?2, ?3)",
        )?;
        for entry in &fairness.entries {
            insert.execute(params![
                group_name(entry.scope.group),
                entry.scope.identity,
                entry.usage_nanos.to_string(),
            ])?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn parse_decimal<T: std::str::FromStr>(what: &str, text: &str) -> Result<T, StoreError> {
    // Plain unsigned decimal only: no sign, spaces or leading zeros, so a
    // value reads back as exactly what was written.
    let canonical = !text.is_empty()
        && text.bytes().all(|b| b.is_ascii_digit())
        && (text == "0" || !text.starts_with('0'));
    if !canonical {
        return Err(StoreError::Corrupt(format!(
            "{what} is not a decimal number"
        )));
    }
    text.parse::<T>()
        .map_err(|_| StoreError::Corrupt(format!("{what} is out of range")))
}

fn duration_from_nanos(nanos: u128) -> Result<Duration, StoreError> {
    let secs = u64::try_from(nanos / 1_000_000_000)
        .map_err(|_| StoreError::Corrupt("backoff is out of range".into()))?;
    Ok(Duration::new(secs, (nanos % 1_000_000_000) as u32))
}

/// Read the stored scheduler state. An empty store (first start) gives
/// empty snapshots; an unreadable row gives [`StoreError::Corrupt`].
pub fn load(
    connection: &Connection,
) -> Result<(RouteAttemptSnapshot, FairnessSnapshot), StoreError> {
    // Both ledgers must come from the same committed scheduler snapshot.
    let tx = connection.unchecked_transaction()?;
    let snapshots = read_snapshots(&tx)?;
    tx.commit()?;
    Ok(snapshots)
}

fn read_snapshots(
    connection: &Connection,
) -> Result<(RouteAttemptSnapshot, FairnessSnapshot), StoreError> {
    let mut routes = RouteAttemptSnapshot::default();
    let mut statement = connection.prepare(
        "SELECT route, consecutive_failures, backoff_remaining_nanos, last_progress_marker \
         FROM scheduler_route_backoff ORDER BY route",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let route: String = row.get(0)?;
        let failures: i64 = row.get(1)?;
        let remaining: String = row.get(2)?;
        let marker: Option<String> = row.get(3)?;
        routes.entries.push(RouteSnapshotEntry {
            consecutive_failures: u32::try_from(failures)
                .map_err(|_| StoreError::Corrupt("failure count is out of range".into()))?,
            backoff_remaining: duration_from_nanos(parse_decimal("backoff", &remaining)?)?,
            last_progress_marker: marker
                .map(|m| parse_decimal("progress marker", &m))
                .transpose()?,
            route,
        });
    }

    let mut fairness = FairnessSnapshot::default();
    let mut statement = connection.prepare(
        "SELECT scope_group, scope_identity, usage_nanos FROM scheduler_fairness_usage \
         ORDER BY scope_group, scope_identity",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let group: String = row.get(0)?;
        let identity: String = row.get(1)?;
        let usage: String = row.get(2)?;
        let group = match group.as_str() {
            "local" => Group::Local,
            "relay" => Group::Relay,
            _ => return Err(StoreError::Corrupt("unknown scope group".into())),
        };
        fairness.entries.push(FairnessSnapshotEntry {
            scope: Scope { group, identity },
            usage_nanos: parse_decimal("usage", &usage)?,
        });
    }
    fairness.entries.sort_by(|a, b| a.scope.cmp(&b.scope));
    Ok((routes, fairness))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::band2_fairness::FairnessLedger;
    use crate::route_admission::{Admission, AttemptOutcome, AttemptPolicy, RouteAttemptTracker};

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn policy() -> AttemptPolicy {
        AttemptPolicy::new(ms(100), ms(10_000)).unwrap()
    }

    fn db() -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        initialize(&connection).unwrap();
        connection
    }

    #[test]
    fn empty_store_loads_empty() {
        let (routes, fairness) = load(&db()).unwrap();
        assert!(routes.entries.is_empty());
        assert!(fairness.entries.is_empty());
    }

    #[test]
    fn round_trip_is_exact_including_extreme_values() {
        let mut connection = db();
        let routes = RouteAttemptSnapshot {
            entries: vec![
                RouteSnapshotEntry {
                    route: "a".into(),
                    consecutive_failures: u32::MAX,
                    backoff_remaining: Duration::new(u64::MAX, 999_999_999),
                    last_progress_marker: Some(u64::MAX),
                },
                RouteSnapshotEntry {
                    route: "b".into(),
                    consecutive_failures: 0,
                    backoff_remaining: Duration::ZERO,
                    last_progress_marker: Some(0),
                },
            ],
        };
        let fairness = FairnessSnapshot {
            entries: vec![
                FairnessSnapshotEntry {
                    scope: Scope {
                        group: Group::Local,
                        identity: "acct".into(),
                    },
                    usage_nanos: u128::MAX,
                },
                FairnessSnapshotEntry {
                    scope: Scope {
                        group: Group::Relay,
                        identity: "acct".into(),
                    },
                    usage_nanos: 1,
                },
            ],
        };
        save(&mut connection, &routes, &fairness).unwrap();
        assert_eq!(load(&connection).unwrap(), (routes, fairness));
    }

    #[test]
    fn save_replaces_the_previous_state() {
        let mut connection = db();
        let one = RouteAttemptSnapshot {
            entries: vec![RouteSnapshotEntry {
                route: "gone".into(),
                consecutive_failures: 3,
                backoff_remaining: ms(5),
                last_progress_marker: None,
            }],
        };
        save(&mut connection, &one, &FairnessSnapshot::default()).unwrap();
        save(
            &mut connection,
            &RouteAttemptSnapshot::default(),
            &FairnessSnapshot::default(),
        )
        .unwrap();
        assert!(load(&connection).unwrap().0.entries.is_empty());
    }

    #[test]
    fn a_failed_save_leaves_the_previous_state() {
        let mut connection = db();
        let good = RouteAttemptSnapshot {
            entries: vec![RouteSnapshotEntry {
                route: "kept".into(),
                consecutive_failures: 2,
                backoff_remaining: ms(400),
                last_progress_marker: None,
            }],
        };
        save(&mut connection, &good, &FairnessSnapshot::default()).unwrap();
        // An empty route violates the table's CHECK and aborts the save.
        let bad = RouteAttemptSnapshot {
            entries: vec![RouteSnapshotEntry {
                route: String::new(),
                consecutive_failures: 1,
                backoff_remaining: ms(1),
                last_progress_marker: None,
            }],
        };
        assert!(save(&mut connection, &bad, &FairnessSnapshot::default()).is_err());
        assert_eq!(load(&connection).unwrap().0, good);
    }

    #[test]
    fn duplicate_entries_are_refused() {
        let mut connection = db();
        let entry = RouteSnapshotEntry {
            route: "r".into(),
            consecutive_failures: 1,
            backoff_remaining: ms(1),
            last_progress_marker: None,
        };
        let dup = RouteAttemptSnapshot {
            entries: vec![entry.clone(), entry],
        };
        assert!(save(&mut connection, &dup, &FairnessSnapshot::default()).is_err());
        assert!(load(&connection).unwrap().0.entries.is_empty());
    }

    #[test]
    fn corrupt_rows_fail_closed() {
        for (sql, what) in [
            (
                "INSERT INTO scheduler_route_backoff VALUES ('r', 1, '-5', NULL)",
                "signed backoff",
            ),
            (
                "INSERT INTO scheduler_route_backoff VALUES ('r', 1, '007', NULL)",
                "leading zeros",
            ),
            (
                "INSERT INTO scheduler_route_backoff VALUES ('r', 1, '10', 'x')",
                "non-numeric marker",
            ),
            (
                "INSERT INTO scheduler_route_backoff VALUES ('r', 1, '10', '18446744073709551616')",
                "marker beyond u64",
            ),
            (
                "INSERT INTO scheduler_fairness_usage VALUES ('local', 'a', '')",
                "empty usage",
            ),
        ] {
            let connection = db();
            connection.execute(sql, []).unwrap();
            assert!(
                matches!(load(&connection), Err(StoreError::Corrupt(_))),
                "{what} was accepted"
            );
        }
    }

    #[test]
    fn restart_through_the_store_mints_no_allowance() {
        // Process 1: a route backs off, a scope uses airtime; state saved.
        let mut tracker = RouteAttemptTracker::new(policy());
        for t in [0, 10, 20] {
            tracker
                .record_outcome("dest".into(), ms(t), AttemptOutcome::NoProgress)
                .unwrap();
        }
        let owed = match tracker.admit("dest", ms(30)) {
            Admission::Deny { retry_not_before } => retry_not_before - ms(30),
            Admission::Admit => panic!("should be backing off"),
        };
        let scope = Scope {
            group: Group::Local,
            identity: "acct".into(),
        };
        let ledger = FairnessLedger::restore(
            &FairnessSnapshot {
                entries: vec![FairnessSnapshotEntry {
                    scope: scope.clone(),
                    usage_nanos: ms(900).as_nanos(),
                }],
            },
            ms(30),
        );
        let fairness_before = ledger.snapshot(ms(30));
        let mut connection = db();
        save(
            &mut connection,
            &tracker.snapshot(ms(30)),
            &ledger.snapshot(ms(30)),
        )
        .unwrap();

        // Process 2: a new monotonic clock that starts near zero.
        let (routes, fairness) = load(&connection).unwrap();
        let tracker = RouteAttemptTracker::restore(policy(), &routes, ms(1));
        let ledger = FairnessLedger::restore(&fairness, ms(1));
        assert_eq!(
            tracker.admit("dest", ms(1)),
            Admission::Deny {
                retry_not_before: ms(1) + owed
            }
        );
        assert_eq!(ledger.snapshot(ms(1)), fairness_before);
        assert_eq!(ledger.used(&scope, ms(1)), ms(900));
    }
}
