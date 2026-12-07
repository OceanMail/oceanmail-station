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
//! The daemon only creates the table and loads it once at start
//! ([`crate::scheduling_state`]); nothing acts on it yet.

use crate::delivery_repair::{Repair, RepairPolicy, RepairSnapshot, RepairState};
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
}
