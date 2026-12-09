//! Restart-durable storage for ADR-005 delivery repair
//! ([`crate::delivery_repair`]): one row per logical message.
//!
//! A power cut must not turn "unknown" into "failed" or into a fresh
//! allowance of re-injections, so every repair state change is written
//! before the Station acts on it. [`save`] writes one message's state in a
//! single statement (a power cut leaves the previous row or the new one);
//! [`load`] and [`load_all`] fail with [`StoreError::Corrupt`] on any row
//! they cannot read back exactly. A caller must treat that as "state
//! unknown", which keeps the source copy and makes no automatic traffic for
//! that message: an empty or default state would re-send.
//!
//! `Delivered` rows are tombstones that suppress later stale re-injections,
//! so nothing here deletes rows. How long tombstones are kept is not
//! decided.
//!
//! Stored values are an opaque message identity, a state name, an epoch, a
//! time and a counter, no message content or addresses
//! (`docs/PHASE4_STORAGE_SECURITY.md`). Numbers are stored as decimal text
//! so u64 times round-trip exactly; SQLite integers are signed 64-bit. The
//! repair policy is not stored: it comes from the caller at load time.
//!
//! [`DurableRepairs`] is the way to change repair state: it loads a
//! message's row, applies one [`RepairEvent`] and calls [`save`] before it
//! returns, in one transaction, so a restart resumes at the last applied
//! event. A failed load or save is returned, never dropped, and the store
//! keeps the previous state.
//!
//! The daemon only creates the table and loads it once at start
//! ([`crate::scheduling_state`]); nothing acts on it yet.

use crate::delivery_repair::{
    Repair, RepairAction, RepairError, RepairEvent, RepairPolicy, RepairSnapshot, RepairState,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::fmt;

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    /// A stored row cannot be read back exactly. The state of that message
    /// is unknown; do not treat it as new.
    Corrupt(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(e) => write!(f, "repair store: {e}"),
            StoreError::Corrupt(why) => write!(f, "repair store is corrupt: {why}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

/// Create the repair table if it does not exist. Safe to call on every
/// start, on the Station's existing state database.
pub fn initialize(connection: &Connection) -> Result<(), StoreError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS delivery_repair (\n\
             message TEXT PRIMARY KEY NOT NULL CHECK (length(message) > 0),\n\
             state TEXT NOT NULL CHECK (state IN ('not_sent', 'waiting', 'probing', \
                 'backing_off', 'reinjection_due', 'needs_attention', 'delivered', 'cancelled')),\n\
             epoch TEXT,\n\
             at TEXT,\n\
             unanswered TEXT NOT NULL\n\
         );",
    )?;
    Ok(())
}

/// (state name, epoch, time) for a state. The time is the handoff time
/// (`waiting`), the probe time (`probing`) or the next probe time
/// (`backing_off`).
fn encode(state: RepairState) -> (&'static str, Option<u32>, Option<u64>) {
    use RepairState as S;
    match state {
        S::NotSent => ("not_sent", None, None),
        S::Waiting { epoch, at } => ("waiting", Some(epoch), Some(at)),
        S::Probing { epoch, at } => ("probing", Some(epoch), Some(at)),
        S::BackingOff {
            epoch,
            next_probe_at,
        } => ("backing_off", Some(epoch), Some(next_probe_at)),
        S::ReinjectionDue { epoch } => ("reinjection_due", Some(epoch), None),
        S::NeedsAttention { epoch } => ("needs_attention", Some(epoch), None),
        S::Delivered => ("delivered", None, None),
        S::Cancelled => ("cancelled", None, None),
    }
}

fn decode(name: &str, epoch: Option<u32>, at: Option<u64>) -> Result<RepairState, String> {
    use RepairState as S;
    let state = match (name, epoch, at) {
        ("not_sent", None, None) => S::NotSent,
        ("waiting", Some(epoch), Some(at)) => S::Waiting { epoch, at },
        ("probing", Some(epoch), Some(at)) => S::Probing { epoch, at },
        ("backing_off", Some(epoch), Some(next_probe_at)) => S::BackingOff {
            epoch,
            next_probe_at,
        },
        ("reinjection_due", Some(epoch), None) => S::ReinjectionDue { epoch },
        ("needs_attention", Some(epoch), None) => S::NeedsAttention { epoch },
        ("delivered", None, None) => S::Delivered,
        ("cancelled", None, None) => S::Cancelled,
        _ => return Err(format!("state {name:?} with the wrong fields")),
    };
    Ok(state)
}

/// Write one message's repair state, replacing any earlier row for it.
pub fn save(connection: &Connection, message: &str, repair: &Repair) -> Result<(), StoreError> {
    if message.is_empty() {
        return Err(StoreError::Corrupt("empty message identity".into()));
    }
    let snapshot = repair.snapshot();
    let (name, epoch, at) = encode(snapshot.state);
    connection.execute(
        "INSERT INTO delivery_repair (message, state, epoch, at, unanswered) \
         VALUES (?1, ?2, ?3, ?4, ?5) \
         ON CONFLICT (message) DO UPDATE SET \
             state = excluded.state, epoch = excluded.epoch, at = excluded.at, \
             unanswered = excluded.unanswered",
        params![
            message,
            name,
            epoch.map(|e| e.to_string()),
            at.map(|t| t.to_string()),
            snapshot.unanswered.to_string(),
        ],
    )?;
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

type Row = (String, String, Option<String>, Option<String>, String);

fn restore_row(policy: RepairPolicy, row: Row) -> Result<(String, Repair), StoreError> {
    let (message, name, epoch, at, unanswered) = row;
    let corrupt = |why: String| StoreError::Corrupt(format!("message {message:?}: {why}"));
    let epoch = epoch
        .map(|e| parse_decimal::<u32>("epoch", &e))
        .transpose()?;
    let at = at.map(|t| parse_decimal::<u64>("time", &t)).transpose()?;
    let unanswered = parse_decimal::<u32>("unanswered probes", &unanswered)?;
    let state = decode(&name, epoch, at).map_err(corrupt)?;
    let repair = Repair::restore(policy, RepairSnapshot { state, unanswered })
        .map_err(|e| corrupt(e.to_string()))?;
    Ok((message, repair))
}

fn read_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
    ))
}

/// One message's repair state under `policy`, or `None` when nothing is
/// stored for it.
pub fn load(
    connection: &Connection,
    policy: RepairPolicy,
    message: &str,
) -> Result<Option<Repair>, StoreError> {
    let row = connection
        .query_row(
            "SELECT message, state, epoch, at, unanswered FROM delivery_repair \
             WHERE message = ?1",
            params![message],
            read_row,
        )
        .optional()?;
    row.map(|r| restore_row(policy, r).map(|(_, repair)| repair))
        .transpose()
}

/// Every stored repair under `policy`, ordered by message identity. One
/// unreadable row fails the whole load.
pub fn load_all(
    connection: &Connection,
    policy: RepairPolicy,
) -> Result<Vec<(String, Repair)>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT message, state, epoch, at, unanswered FROM delivery_repair ORDER BY message",
    )?;
    let rows = statement.query_map([], read_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(restore_row(policy, row?)?);
    }
    Ok(out)
}

/// A failed [`DurableRepairs`] call. In every case the store still holds
/// the state from before the call.
#[derive(Debug)]
pub enum DurableRepairError {
    /// The event does not fit the stored state; nothing changed.
    Repair(RepairError),
    /// The state could not be loaded or saved. The transition is not
    /// durable and the caller must not act on it. Applying the same event
    /// again starts from the stored state, so a retry is safe.
    Store(StoreError),
}

impl fmt::Display for DurableRepairError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DurableRepairError::Repair(e) => write!(f, "repair event refused: {e:?}"),
            DurableRepairError::Store(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for DurableRepairError {}

impl From<StoreError> for DurableRepairError {
    fn from(e: StoreError) -> Self {
        DurableRepairError::Store(e)
    }
}

impl From<rusqlite::Error> for DurableRepairError {
    fn from(e: rusqlite::Error) -> Self {
        DurableRepairError::Store(StoreError::Sqlite(e))
    }
}

/// Delivery repair state for every message, saved to the repair store on
/// every transition.
///
/// Nothing is cached: each call reads the stored row, so the store is the
/// only copy and a restart cannot lose a transition that was reported as
/// applied. [`Self::apply`] writes only when the state changed; an event a
/// terminal state absorbs writes nothing.
#[derive(Debug)]
pub struct DurableRepairs {
    connection: Connection,
    policy: RepairPolicy,
}

impl DurableRepairs {
    /// Create the table if missing. The policy applies to every stored
    /// repair when it is read, as for [`load`].
    pub fn open(connection: Connection, policy: RepairPolicy) -> Result<Self, StoreError> {
        initialize(&connection)?;
        Ok(Self { connection, policy })
    }

    /// The stored repair for `message`, or a new one (`NotSent`) when
    /// nothing is stored. A corrupt row is an error, never a new repair.
    pub fn get(&self, message: &str) -> Result<Repair, StoreError> {
        Ok(load(&self.connection, self.policy, message)?
            .unwrap_or_else(|| Repair::new(self.policy)))
    }

    /// See [`Repair::next_action`], for the stored state.
    pub fn next_action(&self, message: &str, now: u64) -> Result<RepairAction, StoreError> {
        Ok(self.get(message)?.next_action(now))
    }

    /// Apply `event` to the stored state of `message` and save the result
    /// before returning it. The read, the transition and the write are one
    /// transaction. On any error nothing is saved.
    pub fn apply(
        &mut self,
        message: &str,
        event: RepairEvent,
    ) -> Result<Repair, DurableRepairError> {
        // Immediate: take the write lock before reading, so another
        // connection cannot change the row between the read and the write.
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let stored = load(&transaction, self.policy, message)?;
        let mut repair = stored.unwrap_or_else(|| Repair::new(self.policy));
        let before = repair.snapshot();
        repair.apply(event).map_err(DurableRepairError::Repair)?;
        if stored.is_none() || repair.snapshot() != before {
            save(&transaction, message, &repair)?;
        }
        transaction.commit()?;
        Ok(repair)
    }

    /// Every stored repair, as [`load_all`].
    pub fn all(&self) -> Result<Vec<(String, Repair)>, StoreError> {
        load_all(&self.connection, self.policy)
    }

    /// Give the connection back, for example to reopen it in a test.
    pub fn into_connection(self) -> Connection {
        self.connection
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery_repair::RepairEvent;

    fn policy() -> RepairPolicy {
        RepairPolicy::new(3_600, 600, 7_200, 3, 2).unwrap()
    }

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        initialize(&c).unwrap();
        c
    }

    #[test]
    fn every_state_round_trips() {
        let c = db();
        let mut r = Repair::new(policy());
        let events = [
            RepairEvent::HandedOff {
                epoch: 1,
                at: u64::MAX - 1,
            },
            RepairEvent::ProbeSent { at: 1 << 40 },
            RepairEvent::ProbeUnanswered { at: 1 << 41 },
            RepairEvent::ProbeSent { at: 1 << 42 },
            RepairEvent::NegativeEvidence,
            RepairEvent::HandedOff { epoch: 2, at: 7 },
            RepairEvent::ProbeSent { at: 8 },
            RepairEvent::NegativeEvidence,
            RepairEvent::HandedOff { epoch: 3, at: 9 },
            RepairEvent::NegativeEvidence,
            RepairEvent::PositiveEvidence,
        ];
        let mut states = vec![r.state()];
        save(&c, "m1", &r).unwrap();
        assert_eq!(load(&c, policy(), "m1").unwrap(), Some(r));
        for e in events {
            r.apply(e).unwrap();
            save(&c, "m1", &r).unwrap();
            assert_eq!(load(&c, policy(), "m1").unwrap(), Some(r), "after {e:?}");
            states.push(r.state());
        }
        for want in [
            "not_sent",
            "waiting",
            "probing",
            "backing_off",
            "reinjection_due",
            "needs_attention",
            "delivered",
        ] {
            assert!(
                states.iter().any(|s| encode(*s).0 == want),
                "{want} not exercised"
            );
        }
        let mut cancelled = Repair::new(policy());
        cancelled.apply(RepairEvent::UserCancel).unwrap();
        save(&c, "m2", &cancelled).unwrap();
        let all = load_all(&c, policy()).unwrap();
        assert_eq!(
            all,
            vec![("m1".to_string(), r), ("m2".to_string(), cancelled)]
        );
    }

    #[test]
    fn missing_message_is_none_and_empty_identity_is_refused() {
        let c = db();
        assert_eq!(load(&c, policy(), "nope").unwrap(), None);
        assert!(save(&c, "", &Repair::new(policy())).is_err());
    }

    #[test]
    fn unreadable_rows_are_corrupt_not_new() {
        let bad_rows = [
            ("waiting", None, Some("5"), "0"),               // missing epoch
            ("waiting", Some("1"), None, "0"),               // missing time
            ("delivered", Some("1"), None, "0"),             // extra epoch
            ("waiting", Some("01"), Some("5"), "0"),         // non-canonical
            ("waiting", Some("-1"), Some("5"), "0"),         // signed
            ("waiting", Some("1"), Some("5"), "x"),          // not a number
            ("probing", Some("4294967296"), Some("5"), "0"), // epoch > u32
            ("waiting", Some("0"), Some("5"), "0"),          // epoch 0
            ("waiting", Some("1"), Some("5"), "2"),          // impossible count
        ];
        for (state, epoch, at, unanswered) in bad_rows {
            let c = db();
            c.execute(
                "INSERT INTO delivery_repair VALUES ('m', ?1, ?2, ?3, ?4)",
                params![state, epoch, at, unanswered],
            )
            .unwrap();
            assert!(
                matches!(load(&c, policy(), "m"), Err(StoreError::Corrupt(_))),
                "{state} {epoch:?} {at:?} {unanswered}"
            );
            assert!(matches!(
                load_all(&c, policy()),
                Err(StoreError::Corrupt(_))
            ));
        }
    }

    #[test]
    fn unknown_state_name_is_refused_by_the_table() {
        let c = db();
        assert!(c
            .execute(
                "INSERT INTO delivery_repair VALUES ('m', 'lost', NULL, NULL, '0')",
                [],
            )
            .is_err());
    }

    #[test]
    fn initialize_is_idempotent_and_keeps_rows() {
        let c = db();
        let mut r = Repair::new(policy());
        r.apply(RepairEvent::HandedOff { epoch: 1, at: 10 })
            .unwrap();
        save(&c, "m", &r).unwrap();
        initialize(&c).unwrap();
        assert_eq!(load(&c, policy(), "m").unwrap(), Some(r));
    }

    fn temp_db() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("oceanmail-repair-{}.sqlite", uuid::Uuid::new_v4()))
    }

    /// Open the file again, as a restarted Station would.
    fn restart(repairs: DurableRepairs, path: &std::path::Path) -> DurableRepairs {
        drop(repairs.into_connection());
        DurableRepairs::open(Connection::open(path).unwrap(), policy()).unwrap()
    }

    #[test]
    fn restart_resumes_probe_backoff_and_reinjection() {
        use RepairAction as A;
        use RepairState as S;
        let path = temp_db();
        let mut d = DurableRepairs::open(Connection::open(&path).unwrap(), policy()).unwrap();
        let m = "msg-1";
        assert_eq!(d.next_action(m, 0).unwrap(), A::SendFirst);
        // (event, state after it, next action at `now`)
        let steps = [
            (
                RepairEvent::HandedOff { epoch: 1, at: 100 },
                S::Waiting { epoch: 1, at: 100 },
                (3_700, A::Probe { epoch: 1 }),
            ),
            (
                RepairEvent::ProbeSent { at: 3_700 },
                S::Probing {
                    epoch: 1,
                    at: 3_700,
                },
                (3_700, A::WaitUntil { until: 7_300 }),
            ),
            (
                RepairEvent::ProbeUnanswered { at: 7_300 },
                S::BackingOff {
                    epoch: 1,
                    next_probe_at: 7_900,
                },
                (7_899, A::WaitUntil { until: 7_900 }),
            ),
            (
                RepairEvent::ProbeSent { at: 7_900 },
                S::Probing {
                    epoch: 1,
                    at: 7_900,
                },
                (7_900, A::WaitUntil { until: 11_500 }),
            ),
            (
                RepairEvent::ProbeUnanswered { at: 11_500 },
                S::BackingOff {
                    epoch: 1,
                    next_probe_at: 12_700,
                },
                (12_700, A::Probe { epoch: 1 }),
            ),
            (
                RepairEvent::ProbeSent { at: 12_700 },
                S::Probing {
                    epoch: 1,
                    at: 12_700,
                },
                (12_700, A::WaitUntil { until: 16_300 }),
            ),
            (
                RepairEvent::NegativeEvidence,
                S::ReinjectionDue { epoch: 1 },
                (12_800, A::Reinject { epoch: 2 }),
            ),
            (
                RepairEvent::HandedOff {
                    epoch: 2,
                    at: 13_000,
                },
                S::Waiting {
                    epoch: 2,
                    at: 13_000,
                },
                (13_000, A::WaitUntil { until: 16_600 }),
            ),
            (
                RepairEvent::ProbeSent { at: 16_600 },
                S::Probing {
                    epoch: 2,
                    at: 16_600,
                },
                (16_600, A::WaitUntil { until: 20_200 }),
            ),
            (
                RepairEvent::NegativeEvidence,
                S::ReinjectionDue { epoch: 2 },
                (16_700, A::Reinject { epoch: 3 }),
            ),
            (
                RepairEvent::HandedOff {
                    epoch: 3,
                    at: 17_000,
                },
                S::Waiting {
                    epoch: 3,
                    at: 17_000,
                },
                (17_000, A::WaitUntil { until: 20_600 }),
            ),
            (
                // Re-injection bound (2) reached.
                RepairEvent::NegativeEvidence,
                S::NeedsAttention { epoch: 3 },
                (17_100, A::AskUser),
            ),
            (
                RepairEvent::PositiveEvidence,
                S::Delivered,
                (17_200, A::Done),
            ),
        ];
        for (event, state, (now, action)) in steps {
            let applied = d.apply(m, event).unwrap();
            assert_eq!(applied.state(), state, "after {event:?}");
            d = restart(d, &path);
            let restored = d.get(m).unwrap();
            assert_eq!(restored, applied, "restart after {event:?}");
            assert_eq!(d.next_action(m, now).unwrap(), action, "after {event:?}");
        }
        // A stale epoch-2 handoff after delivery stays suppressed.
        let tomb = d
            .apply(m, RepairEvent::HandedOff { epoch: 2, at: 1 })
            .unwrap();
        assert!(tomb.suppresses_reinjection());
        d = restart(d, &path);
        assert_eq!(d.get(m).unwrap().state(), S::Delivered);
        drop(d);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn refused_event_saves_nothing() {
        let mut d = DurableRepairs::open(Connection::open_in_memory().unwrap(), policy()).unwrap();
        assert!(matches!(
            d.apply("m", RepairEvent::ProbeSent { at: 1 }),
            Err(DurableRepairError::Repair(RepairError::Unexpected))
        ));
        assert!(d.all().unwrap().is_empty());
        d.apply("m", RepairEvent::HandedOff { epoch: 1, at: 5 })
            .unwrap();
        assert!(d
            .apply("m", RepairEvent::HandedOff { epoch: 2, at: 6 })
            .is_err());
        assert_eq!(
            d.get("m").unwrap().state(),
            RepairState::Waiting { epoch: 1, at: 5 }
        );
    }

    #[test]
    fn failed_save_is_returned_and_retry_applies_once() {
        let mut d = DurableRepairs::open(Connection::open_in_memory().unwrap(), policy()).unwrap();
        d.apply("m", RepairEvent::HandedOff { epoch: 1, at: 5 })
            .unwrap();
        let c = d.into_connection();
        c.execute_batch(
            "CREATE TRIGGER no_update BEFORE UPDATE ON delivery_repair \
             BEGIN SELECT RAISE(ABORT, 'disk full'); END;",
        )
        .unwrap();
        let mut d = DurableRepairs::open(c, policy()).unwrap();
        assert!(matches!(
            d.apply("m", RepairEvent::ProbeSent { at: 4_000 }),
            Err(DurableRepairError::Store(StoreError::Sqlite(_)))
        ));
        assert_eq!(
            d.get("m").unwrap().state(),
            RepairState::Waiting { epoch: 1, at: 5 }
        );
        let c = d.into_connection();
        c.execute_batch("DROP TRIGGER no_update;").unwrap();
        let mut d = DurableRepairs::open(c, policy()).unwrap();
        let r = d.apply("m", RepairEvent::ProbeSent { at: 4_000 }).unwrap();
        assert_eq!(
            r.state(),
            RepairState::Probing {
                epoch: 1,
                at: 4_000
            }
        );
        assert_eq!(d.get("m").unwrap(), r);
    }

    #[test]
    fn corrupt_row_is_an_error_not_a_new_repair() {
        let c = db();
        c.execute(
            "INSERT INTO delivery_repair VALUES ('m', 'waiting', NULL, '5', '0')",
            [],
        )
        .unwrap();
        let mut d = DurableRepairs::open(c, policy()).unwrap();
        assert!(matches!(d.get("m"), Err(StoreError::Corrupt(_))));
        assert!(matches!(
            d.apply("m", RepairEvent::HandedOff { epoch: 1, at: 9 }),
            Err(DurableRepairError::Store(StoreError::Corrupt(_)))
        ));
        assert!(matches!(d.next_action("m", 0), Err(StoreError::Corrupt(_))));
    }

    #[test]
    fn absorbed_event_does_not_write() {
        let mut d = DurableRepairs::open(Connection::open_in_memory().unwrap(), policy()).unwrap();
        d.apply("m", RepairEvent::UserCancel).unwrap();
        let c = d.into_connection();
        c.execute_batch(
            "CREATE TRIGGER no_write BEFORE UPDATE ON delivery_repair \
             BEGIN SELECT RAISE(ABORT, 'unexpected write'); END;",
        )
        .unwrap();
        let mut d = DurableRepairs::open(c, policy()).unwrap();
        let r = d.apply("m", RepairEvent::PositiveEvidence).unwrap();
        assert_eq!(r.state(), RepairState::Cancelled);
    }
}
