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
//! [`DurableScheduler`] owns a connection, a route tracker and a fairness
//! ledger, and calls [`save`] after every state transition, so a restart
//! loses nothing. A failed save is returned to the caller as
//! [`SchedulerError::Store`]; it is never dropped.
//!
//! `oceanmail-station` only creates the tables and loads them once at start
//! ([`crate::scheduling_state`]). `oceanmail-ocp station --state-db` uses a
//! [`DurableScheduler`] for the calls it places ([`crate::ocp_scheduler`]):
//! route admission (#625) and Band 2 fair selection of what each call
//! offers ([`DurableScheduler::select_band2`], #645). Item costs there are
//! still size estimates until measured throughput is wired (#805). See
//! `docs/LEASE_CONTROLLER.md`.

use crate::band2_fairness::{
    self, FairnessLedger, FairnessSnapshot, FairnessSnapshotEntry, Group, Item, Scope, Selection,
    SelectionPolicy,
};
use crate::route_admission::{
    Admission, AttemptError, AttemptOutcome, AttemptPolicy, RouteAttemptSnapshot,
    RouteAttemptTracker, RouteId, RouteSnapshotEntry,
};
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

/// The scheduler's two tables. Their DDL lives here and only here:
/// `initialize` creates them in the state database, and the doctor's
/// read-only check (`ocp_scheduler::check_store`) stands in an empty
/// `TEMP` copy for a missing one, so the two cannot disagree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Table {
    RouteBackoff,
    FairnessUsage,
}

impl Table {
    pub const ALL: [Table; 2] = [Table::RouteBackoff, Table::FairnessUsage];

    pub fn name(self) -> &'static str {
        match self {
            Table::RouteBackoff => "scheduler_route_backoff",
            Table::FairnessUsage => "scheduler_fairness_usage",
        }
    }

    fn columns(self) -> &'static str {
        match self {
            Table::RouteBackoff => {
                "route TEXT PRIMARY KEY NOT NULL CHECK (length(route) > 0),\n\
                 consecutive_failures INTEGER NOT NULL CHECK (consecutive_failures >= 0),\n\
                 backoff_remaining_nanos TEXT NOT NULL,\n\
                 last_progress_marker TEXT"
            }
            Table::FairnessUsage => {
                "scope_group TEXT NOT NULL CHECK (scope_group IN ('local', 'relay')),\n\
                 scope_identity TEXT NOT NULL,\n\
                 usage_nanos TEXT NOT NULL,\n\
                 PRIMARY KEY (scope_group, scope_identity)"
            }
        }
    }

    /// `CREATE [TEMP] TABLE IF NOT EXISTS` for this table. `temp` puts it
    /// in the connection's private temp schema, which writes nothing to
    /// the database file.
    pub fn create_sql(self, temp: bool) -> String {
        format!(
            "CREATE {}TABLE IF NOT EXISTS {} (\n{}\n)",
            if temp { "TEMP " } else { "" },
            self.name(),
            self.columns()
        )
    }
}

/// Create the two scheduler tables if they do not exist. Safe to call on
/// every start, on the Station's existing state database.
pub fn initialize(connection: &Connection) -> Result<(), StoreError> {
    for table in Table::ALL {
        connection.execute_batch(&table.create_sql(false))?;
    }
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

/// A failed [`DurableScheduler`] call.
#[derive(Debug)]
pub enum SchedulerError {
    /// The tracker refused the transition; nothing changed and nothing
    /// was saved.
    Attempt(AttemptError),
    /// The state could not be loaded or saved. After a failed save the
    /// in-memory state holds the transition but the store still holds the
    /// previous state. The in-memory state is kept because it is the
    /// stricter one (more backoff, more usage charged). Retry with
    /// [`DurableScheduler::persist`]; the transition is not durable until a
    /// save succeeds.
    Store(StoreError),
}

impl fmt::Display for SchedulerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SchedulerError::Attempt(e) => write!(f, "route attempt refused: {e:?}"),
            SchedulerError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for SchedulerError {}

impl From<StoreError> for SchedulerError {
    fn from(e: StoreError) -> Self {
        SchedulerError::Store(e)
    }
}

/// Route backoff and Band 2 fairness state that is saved to the scheduler
/// store after every change.
///
/// Every method that changes state calls [`save`] before it returns, in
/// the same call, so the store never lags the trackers by more than the
/// call in progress. A call that changes nothing (a refused outcome, or a
/// Band 2 turn that selected no item) does not write.
#[derive(Debug)]
pub struct DurableScheduler {
    connection: Connection,
    routes: RouteAttemptTracker,
    fairness: FairnessLedger,
    unsaved: bool,
}

impl DurableScheduler {
    /// Create the tables if missing, load the stored state and restore both
    /// trackers anchored at `now`. A corrupt store fails with
    /// [`StoreError::Corrupt`] instead of starting empty, because an empty
    /// history admits every route and gives every scope a clean share.
    pub fn open(
        connection: Connection,
        policy: AttemptPolicy,
        now: Duration,
    ) -> Result<Self, SchedulerError> {
        initialize(&connection)?;
        let (routes, fairness) = load(&connection)?;
        Ok(Self {
            connection,
            routes: RouteAttemptTracker::restore(policy, &routes, now),
            fairness: FairnessLedger::restore(&fairness, now),
            unsaved: false,
        })
    }

    /// See [`RouteAttemptTracker::admit`]. Reads only; nothing is saved.
    pub fn admit(&self, route: &str, now: Duration) -> Admission {
        self.routes.admit(route, now)
    }

    /// See [`FairnessLedger::used`]. Reads only; nothing is saved.
    pub fn used(&self, scope: &Scope, now: Duration) -> Duration {
        self.fairness.used(scope, now)
    }

    /// Record an attempt outcome, then save. A refused outcome
    /// ([`SchedulerError::Attempt`]) changes nothing and saves nothing.
    pub fn record_outcome(
        &mut self,
        route: RouteId,
        now: Duration,
        outcome: AttemptOutcome,
    ) -> Result<(), SchedulerError> {
        self.routes
            .record_outcome(route, now, outcome)
            .map_err(SchedulerError::Attempt)?;
        self.unsaved = true;
        self.persist(now)
    }

    /// Run [`band2_fairness::select_band2`] against the stored ledger, then
    /// save if any item was selected (the only case that changes usage).
    /// On a failed save no selection is returned and the caller must serve
    /// nothing this turn. The in-memory ledger keeps the charge, which errs
    /// toward a smaller share, never a larger one; [`Self::persist`] retries.
    pub fn select_band2(
        &mut self,
        policy: &SelectionPolicy,
        now: Duration,
        candidates: Vec<Item>,
        remaining_budget: Duration,
    ) -> Result<Selection, SchedulerError> {
        let selection = band2_fairness::select_band2(
            &mut self.fairness,
            policy,
            now,
            candidates,
            remaining_budget,
        );
        if !selection.selected.is_empty() {
            self.unsaved = true;
        }
        if self.unsaved {
            self.persist(now)?;
        }
        Ok(selection)
    }

    /// Save the current state as of `now`. Called by every changing method;
    /// call it directly to retry after a failed save.
    pub fn persist(&mut self, now: Duration) -> Result<(), SchedulerError> {
        save(
            &mut self.connection,
            &self.routes.snapshot(now),
            &self.fairness.snapshot(now),
        )?;
        self.unsaved = false;
        Ok(())
    }

    /// Whether a change has not reached the store because a save failed.
    pub fn has_unsaved_changes(&self) -> bool {
        self.unsaved
    }

    /// Both trackers' state as of `now`, in stored form.
    pub fn snapshot(&self, now: Duration) -> (RouteAttemptSnapshot, FairnessSnapshot) {
        (self.routes.snapshot(now), self.fairness.snapshot(now))
    }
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

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "oceanmail-scheduler-store-{tag}-{}.sqlite",
            uuid::Uuid::new_v4()
        ))
    }

    fn band2_policy() -> SelectionPolicy {
        SelectionPolicy::new(1, 1, 4).unwrap()
    }

    fn band2_item(id: &str, scope: &Scope, cost_ms: u64) -> Item {
        Item {
            id: id.into(),
            scope: scope.clone(),
            message_id: id.into(),
            kind: crate::band2_fairness::ItemKind::Body,
            cost: crate::band2_fairness::AirtimeCost::Measured(ms(cost_ms)),
            recipient_order: 0,
            important: false,
            body_already_present: false,
        }
    }

    fn scope(group: Group, identity: &str) -> Scope {
        Scope {
            group,
            identity: identity.into(),
        }
    }

    /// Makes every later save fail, as a full disk or a locked database
    /// would, without touching the scheduler's own connection.
    fn break_saves(path: &std::path::Path) {
        Connection::open(path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_save BEFORE INSERT ON scheduler_fairness_usage \
                 BEGIN SELECT RAISE(ABORT, 'save refused'); END;\n\
                 CREATE TRIGGER fail_save_routes BEFORE INSERT ON scheduler_route_backoff \
                 BEGIN SELECT RAISE(ABORT, 'save refused'); END;",
            )
            .unwrap();
    }

    fn mend_saves(path: &std::path::Path) {
        Connection::open(path)
            .unwrap()
            .execute_batch("DROP TRIGGER fail_save; DROP TRIGGER fail_save_routes;")
            .unwrap();
    }

    #[test]
    fn every_transition_is_saved_and_survives_reopening_the_database() {
        let path = temp_db_path("restart");
        let local = scope(Group::Local, "acct-a");
        let relay = scope(Group::Relay, "peer-b");
        let mut scheduler =
            DurableScheduler::open(Connection::open(&path).unwrap(), policy(), ms(0)).unwrap();

        // Each change is in the store as soon as the call returns.
        let transitions: Vec<(u64, AttemptOutcome)> = vec![
            (10, AttemptOutcome::NoProgress),
            (20, AttemptOutcome::Progress { marker: 7 }),
            (30, AttemptOutcome::NoProgress),
            (40, AttemptOutcome::NoProgress),
        ];
        for (t, outcome) in transitions {
            scheduler
                .record_outcome("dest".into(), ms(t), outcome)
                .unwrap();
            assert_eq!(
                load(&Connection::open(&path).unwrap()).unwrap(),
                scheduler.snapshot(ms(t))
            );
        }
        scheduler
            .record_outcome("other".into(), ms(45), AttemptOutcome::NoProgress)
            .unwrap();
        let selection = scheduler
            .select_band2(
                &band2_policy(),
                ms(50),
                vec![
                    band2_item("l1", &local, 300),
                    band2_item("r1", &relay, 200),
                    band2_item("l2", &local, 100),
                ],
                ms(10_000),
            )
            .unwrap();
        assert_eq!(selection.selected.len(), 3);
        assert!(!scheduler.has_unsaved_changes());
        let before = scheduler.snapshot(ms(50));
        assert_eq!(load(&Connection::open(&path).unwrap()).unwrap(), before);
        assert_eq!(before.0.entries.len(), 2);
        assert_eq!(before.1.entries.len(), 2);
        drop(scheduler);

        // Restart: a fresh process clock near zero, a fresh connection.
        let reopened =
            DurableScheduler::open(Connection::open(&path).unwrap(), policy(), ms(1)).unwrap();
        assert_eq!(reopened.snapshot(ms(1)), before);
        let owed = before.0.entries[0].backoff_remaining;
        assert_eq!(
            reopened.admit("dest", ms(1)),
            Admission::Deny {
                retry_not_before: ms(1) + owed
            }
        );
        assert_eq!(reopened.used(&local, ms(1)), ms(400));
        assert_eq!(reopened.used(&relay, ms(1)), ms(200));
        drop(reopened);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_failed_save_is_returned_and_can_be_retried() {
        let path = temp_db_path("failed-save");
        let local = scope(Group::Local, "acct");
        let mut scheduler =
            DurableScheduler::open(Connection::open(&path).unwrap(), policy(), ms(0)).unwrap();
        scheduler
            .record_outcome("dest".into(), ms(1), AttemptOutcome::NoProgress)
            .unwrap();
        let saved = load(&Connection::open(&path).unwrap()).unwrap();

        break_saves(&path);
        assert!(matches!(
            scheduler.record_outcome("dest".into(), ms(2), AttemptOutcome::NoProgress),
            Err(SchedulerError::Store(StoreError::Sqlite(_)))
        ));
        assert!(scheduler.has_unsaved_changes());
        assert!(matches!(
            scheduler.select_band2(
                &band2_policy(),
                ms(3),
                vec![band2_item("i", &local, 50)],
                ms(1_000),
            ),
            Err(SchedulerError::Store(_))
        ));
        // The store still holds the last good state, never a mix.
        assert_eq!(load(&Connection::open(&path).unwrap()).unwrap(), saved);

        // The stricter in-memory state reaches the store on retry.
        mend_saves(&path);
        scheduler.persist(ms(4)).unwrap();
        assert!(!scheduler.has_unsaved_changes());
        let stored = load(&Connection::open(&path).unwrap()).unwrap();
        assert_eq!(stored, scheduler.snapshot(ms(4)));
        assert_eq!(stored.0.entries[0].consecutive_failures, 2);
        assert_eq!(stored.1.entries.len(), 1);
        drop(scheduler);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn calls_that_change_nothing_do_not_write() {
        let path = temp_db_path("no-write");
        let mut scheduler =
            DurableScheduler::open(Connection::open(&path).unwrap(), policy(), ms(0)).unwrap();
        scheduler
            .record_outcome("dest".into(), ms(10), AttemptOutcome::NoProgress)
            .unwrap();
        break_saves(&path);

        // Reads and an empty Band 2 turn succeed with saves broken.
        assert!(matches!(
            scheduler.admit("dest", ms(11)),
            Admission::Deny { .. }
        ));
        let empty = scheduler
            .select_band2(&band2_policy(), ms(11), Vec::new(), ms(1_000))
            .unwrap();
        assert!(empty.selected.is_empty());
        // A refused outcome changes nothing and saves nothing.
        assert!(matches!(
            scheduler.record_outcome("dest".into(), ms(5), AttemptOutcome::NoProgress),
            Err(SchedulerError::Attempt(AttemptError::ClockWentBackwards))
        ));
        assert!(!scheduler.has_unsaved_changes());
        drop(scheduler);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_corrupt_store_refuses_to_open() {
        let connection = db();
        connection
            .execute(
                "INSERT INTO scheduler_route_backoff VALUES ('r', 1, 'x', NULL)",
                [],
            )
            .unwrap();
        assert!(matches!(
            DurableScheduler::open(connection, policy(), ms(0)),
            Err(SchedulerError::Store(StoreError::Corrupt(_)))
        ));
    }
}
