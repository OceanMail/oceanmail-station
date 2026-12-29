//! Per-session account bytes and airtime for `oceanmail-ocp station
//! --state-db` (station #788, split from #202; gate row SCH-8, gap G-5).
//!
//! Every OCP session the link runs, placed or answered, gets one row in
//! `ocp_session_usage`: when it ended, the peer, our side, the airtime it
//! was charged (as the `ocp_airtime` ledger was: measured TX, or wall time
//! as an estimate) and the item bytes it moved each way. Beside it,
//! `ocp_session_account_bytes` gives those bytes per local account (the
//! Station's login, as `account_grants::recipient_account` gives it): the
//! sender's account for mail we sent, each local recipient's account for
//! mail we took. Bytes of an item with no local account (relay mail, a null
//! sender, an envelope that can't be read) are in the session's totals
//! only.
//!
//! A session the radio claim ended (station #688) is marked `preempted`,
//! with Mercury's last `BUFFER` at the claim in `tnc_buffered_at_claim`:
//! the bytes it still held to send, or NULL when it sent no `BUFFER` on that
//! link (station #850).
//!
//! Counting only: no balance is kept here (balance sync is INT-4 / G-10),
//! and nothing is refused on these figures. Each session is saved in one
//! transaction before [`SessionUsageLog::record`] returns, so a restart
//! keeps it. A session that ended early is recorded with what it moved.

use rusqlite::{params, Connection};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// Sessions that ended more than this many days ago are deleted when the
/// log opens, as for the airtime ledger (station #734).
pub const KEEP_DAYS: i64 = crate::ocp_airtime::KEEP_DAYS;

const DAY_MS: i64 = 86_400_000;

/// Which side of the session we were.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// A call this Station placed.
    Placed,
    /// A call this Station answered.
    Answered,
}

impl Side {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Side::Placed => "placed",
            Side::Answered => "answered",
        }
    }
}

/// Which way an account's bytes moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Direction {
    /// Mail from this account, sent to the peer.
    Sent,
    /// Mail for this account, taken from the peer.
    Received,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Direction::Sent => "sent",
            Direction::Received => "received",
        }
    }
}

/// Item bytes one session moved: the totals each way, and per local
/// account and direction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Moved {
    pub sent: u64,
    pub received: u64,
    pub by_account: BTreeMap<(String, Direction), u64>,
}

impl Moved {
    /// Add `bytes` for `account` in `direction`.
    pub fn add(&mut self, account: &str, direction: Direction, bytes: u64) {
        if bytes > 0 {
            *self
                .by_account
                .entry((account.to_string(), direction))
                .or_default() += bytes;
        }
    }
}

/// How a session the radio claim ended left the TNC (station #850).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preempted {
    /// Mercury's last `BUFFER` at the claim: the bytes it still held to
    /// send, not yet confirmed by the peer. `None` when it sent no `BUFFER`
    /// on this link.
    pub tnc_buffered: Option<u64>,
}

impl Preempted {
    /// `tnc_buffered=N`, or `tnc_buffered=unknown`, for a log line.
    pub fn log_field(&self) -> String {
        match self.tnc_buffered {
            Some(n) => format!("tnc_buffered={n}"),
            None => "tnc_buffered=unknown".to_string(),
        }
    }
}

/// One session, as saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionUsage {
    pub ended_unix_ms: i64,
    pub peer: String,
    pub side: Side,
    /// The airtime the session was charged.
    pub airtime: Duration,
    /// `true` when that is our TX time measured from the TNC's PTT lines,
    /// `false` when it is the wall time on the link as an estimate.
    pub airtime_measured: bool,
    pub moved: Moved,
    /// `Some` when the radio claim ended the session (station #850).
    pub preempted: Option<Preempted>,
}

/// The session log in the state database.
pub struct SessionUsageLog {
    connection: Connection,
}

impl SessionUsageLog {
    /// Open the log at `db_path`, making its tables if needed, and delete
    /// sessions older than [`KEEP_DAYS`] before `now_unix_ms`. Returns the
    /// log and how many sessions were deleted.
    pub fn open(db_path: &Path, now_unix_ms: i64) -> Result<(Self, usize), String> {
        let connection = Connection::open(db_path).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        connection
            .execute_batch(
                "CREATE TABLE IF NOT EXISTS ocp_session_usage (\n\
                     session_id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
                     ended_unix_ms INTEGER NOT NULL,\n\
                     peer TEXT NOT NULL,\n\
                     side TEXT NOT NULL CHECK (side IN ('placed', 'answered')),\n\
                     airtime_ms INTEGER NOT NULL CHECK (airtime_ms >= 0),\n\
                     airtime_measured INTEGER NOT NULL CHECK (airtime_measured IN (0, 1)),\n\
                     item_bytes_sent INTEGER NOT NULL CHECK (item_bytes_sent >= 0),\n\
                     item_bytes_received INTEGER NOT NULL CHECK (item_bytes_received >= 0),\n\
                     preempted INTEGER NOT NULL DEFAULT 0 CHECK (preempted IN (0, 1)),\n\
                     tnc_buffered_at_claim INTEGER CHECK (tnc_buffered_at_claim IS NULL OR \
                         (preempted = 1 AND tnc_buffered_at_claim >= 0))\n\
                 );\n\
                 CREATE TABLE IF NOT EXISTS ocp_session_account_bytes (\n\
                     session_id INTEGER NOT NULL\n\
                         REFERENCES ocp_session_usage(session_id) ON DELETE CASCADE,\n\
                     account TEXT NOT NULL,\n\
                     direction TEXT NOT NULL CHECK (direction IN ('sent', 'received')),\n\
                     bytes INTEGER NOT NULL CHECK (bytes > 0),\n\
                     PRIMARY KEY (session_id, account, direction)\n\
                 );\n\
                 CREATE INDEX IF NOT EXISTS ocp_session_usage_ended\n\
                     ON ocp_session_usage(ended_unix_ms);",
            )
            .map_err(|e| e.to_string())?;
        add_preempt_columns(&connection).map_err(|e| e.to_string())?;
        let log = SessionUsageLog { connection };
        let pruned = log.prune(now_unix_ms)?;
        Ok((log, pruned))
    }

    /// Delete sessions that ended more than [`KEEP_DAYS`] before
    /// `now_unix_ms`, with their account rows.
    pub fn prune(&self, now_unix_ms: i64) -> Result<usize, String> {
        let cutoff = now_unix_ms.saturating_sub(KEEP_DAYS.saturating_mul(DAY_MS));
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        tx.execute(
            "DELETE FROM ocp_session_account_bytes WHERE session_id IN \
             (SELECT session_id FROM ocp_session_usage WHERE ended_unix_ms < ?1)",
            params![cutoff],
        )
        .map_err(|e| e.to_string())?;
        let n = tx
            .execute(
                "DELETE FROM ocp_session_usage WHERE ended_unix_ms < ?1",
                params![cutoff],
            )
            .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(n)
    }

    /// Save one session and its account rows in one transaction. Returns
    /// its `session_id`.
    pub fn record(&self, s: &SessionUsage) -> Result<i64, String> {
        let int = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
        let ms = i64::try_from(s.airtime.as_millis()).unwrap_or(i64::MAX);
        let tx = self
            .connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO ocp_session_usage (ended_unix_ms, peer, side, airtime_ms, \
             airtime_measured, item_bytes_sent, item_bytes_received, preempted, \
             tnc_buffered_at_claim) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                s.ended_unix_ms,
                s.peer,
                s.side.as_str(),
                ms,
                s.airtime_measured,
                int(s.moved.sent),
                int(s.moved.received),
                s.preempted.is_some(),
                s.preempted.and_then(|p| p.tnc_buffered).map(int)
            ],
        )
        .map_err(|e| e.to_string())?;
        let id = tx.last_insert_rowid();
        for ((account, direction), bytes) in &s.moved.by_account {
            if *bytes == 0 {
                continue;
            }
            tx.execute(
                "INSERT INTO ocp_session_account_bytes (session_id, account, direction, bytes) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![id, account, direction.as_str(), int(*bytes)],
            )
            .map_err(|e| e.to_string())?;
        }
        tx.commit().map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// The saved sessions, oldest first, with their account rows.
    pub fn sessions(&self) -> Result<Vec<(i64, SessionUsage)>, String> {
        let mut stmt = self
            .connection
            .prepare(
                "SELECT session_id, ended_unix_ms, peer, side, airtime_ms, airtime_measured, \
                 item_bytes_sent, item_bytes_received, preempted, tnc_buffered_at_claim \
                 FROM ocp_session_usage ORDER BY session_id",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, bool>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, bool>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                ))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for (id, ended, peer, side, ms, measured, sent, received, preempted, buffered) in rows {
            let mut moved = Moved {
                sent: u64::try_from(sent).unwrap_or(0),
                received: u64::try_from(received).unwrap_or(0),
                by_account: BTreeMap::new(),
            };
            let mut stmt = self
                .connection
                .prepare(
                    "SELECT account, direction, bytes FROM ocp_session_account_bytes \
                     WHERE session_id = ?1",
                )
                .map_err(|e| e.to_string())?;
            let accounts = stmt
                .query_map(params![id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| e.to_string())?;
            for (account, direction, bytes) in accounts {
                let direction = match direction.as_str() {
                    "sent" => Direction::Sent,
                    _ => Direction::Received,
                };
                moved
                    .by_account
                    .insert((account, direction), u64::try_from(bytes).unwrap_or(0));
            }
            out.push((
                id,
                SessionUsage {
                    ended_unix_ms: ended,
                    peer,
                    side: if side == "placed" {
                        Side::Placed
                    } else {
                        Side::Answered
                    },
                    airtime: Duration::from_millis(u64::try_from(ms).unwrap_or(0)),
                    airtime_measured: measured,
                    moved,
                    preempted: preempted.then(|| Preempted {
                        tnc_buffered: buffered.and_then(|b| u64::try_from(b).ok()),
                    }),
                },
            ));
        }
        Ok(out)
    }
}

/// Station #850: a log made before the preempt columns gets them, with
/// every session it holds not preempted.
fn add_preempt_columns(connection: &Connection) -> rusqlite::Result<()> {
    let mut have = Vec::new();
    {
        let mut stmt =
            connection.prepare("SELECT name FROM pragma_table_info('ocp_session_usage')")?;
        for name in stmt.query_map([], |r| r.get::<_, String>(0))? {
            have.push(name?);
        }
    }
    if !have.iter().any(|n| n == "preempted") {
        connection.execute_batch(
            "ALTER TABLE ocp_session_usage ADD COLUMN \
             preempted INTEGER NOT NULL DEFAULT 0 CHECK (preempted IN (0, 1));",
        )?;
    }
    if !have.iter().any(|n| n == "tnc_buffered_at_claim") {
        connection.execute_batch(
            "ALTER TABLE ocp_session_usage ADD COLUMN \
             tnc_buffered_at_claim INTEGER CHECK (tnc_buffered_at_claim IS NULL OR \
             (preempted = 1 AND tnc_buffered_at_claim >= 0));",
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db(tag: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!(
            "oceanmail-session-usage-{tag}-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    fn usage(ended: i64, peer: &str) -> SessionUsage {
        let mut moved = Moved {
            sent: 300,
            received: 120,
            ..Moved::default()
        };
        moved.add("a1@a.test", Direction::Sent, 200);
        moved.add("a2@a.test", Direction::Sent, 50);
        moved.add("a1@a.test", Direction::Received, 120);
        moved.add("a3@a.test", Direction::Sent, 0);
        SessionUsage {
            ended_unix_ms: ended,
            peer: peer.into(),
            side: Side::Placed,
            airtime: Duration::from_millis(4_250),
            airtime_measured: true,
            moved,
            preempted: None,
        }
    }

    /// Station #788: a session and its account rows are saved together,
    /// and a reopen keeps them. A zero count is not stored.
    #[test]
    fn a_session_is_saved_with_its_accounts_and_kept() {
        let path = db("saved");
        let now = 1_800_000_000_000;
        let (log, pruned) = SessionUsageLog::open(&path, now).unwrap();
        assert_eq!(pruned, 0);
        let first = usage(now - 1000, "peerb");
        let mut second = usage(now, "peerc");
        second.side = Side::Answered;
        second.airtime_measured = false;
        second.moved = Moved::default();
        let a = log.record(&first).unwrap();
        let b = log.record(&second).unwrap();
        assert!(b > a);
        drop(log);
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        let saved = log.sessions().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].1, first);
        assert_eq!(saved[1].1, second);
        assert!(!saved[0]
            .1
            .moved
            .by_account
            .contains_key(&("a3@a.test".to_string(), Direction::Sent)));
        drop(log);
        let _ = std::fs::remove_file(&path);
    }

    /// Sessions older than KEEP_DAYS go when the log opens, with their
    /// account rows; younger ones stay.
    #[test]
    fn old_sessions_are_pruned_with_their_accounts() {
        let path = db("prune");
        let now = 1_800_000_000_000;
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        log.record(&usage(now - KEEP_DAYS * DAY_MS - 1, "old"))
            .unwrap();
        log.record(&usage(now - KEEP_DAYS * DAY_MS, "edge"))
            .unwrap();
        drop(log);
        let (log, pruned) = SessionUsageLog::open(&path, now).unwrap();
        assert_eq!(pruned, 1);
        let saved = log.sessions().unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].1.peer, "edge");
        let orphans: i64 = log
            .connection
            .query_row(
                "SELECT COUNT(*) FROM ocp_session_account_bytes WHERE session_id NOT IN \
                 (SELECT session_id FROM ocp_session_usage)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);
        drop(log);
        let _ = std::fs::remove_file(&path);
    }

    /// A row that can't be saved leaves nothing behind: the session and its
    /// accounts are one transaction.
    #[test]
    fn a_failed_save_leaves_no_half_session() {
        let path = db("atomic");
        let now = 1_800_000_000_000;
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        log.connection
            .execute_batch(
                "CREATE TRIGGER no_accounts BEFORE INSERT ON ocp_session_account_bytes \
                 BEGIN SELECT RAISE(ABORT, 'blocked'); END",
            )
            .unwrap();
        assert!(log.record(&usage(now, "peerb")).is_err());
        assert!(log.sessions().unwrap().is_empty());
        drop(log);
        let _ = std::fs::remove_file(&path);
    }

    /// Station #850: a preempted session is saved with Mercury's backlog
    /// at the claim, or with none when Mercury sent no `BUFFER`; a session
    /// that was not preempted has neither.
    #[test]
    fn a_preempted_session_keeps_the_tnc_backlog_at_the_claim() {
        let path = db("preempted");
        let now = 1_800_000_000_000;
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        let mut known = usage(now, "peerb");
        known.preempted = Some(Preempted {
            tnc_buffered: Some(16_671),
        });
        let mut unknown = usage(now, "peerc");
        unknown.preempted = Some(Preempted { tnc_buffered: None });
        let plain = usage(now, "peerd");
        for s in [&known, &unknown, &plain] {
            log.record(s).unwrap();
        }
        let saved: Vec<SessionUsage> = log
            .sessions()
            .unwrap()
            .into_iter()
            .map(|(_, s)| s)
            .collect();
        assert_eq!(saved, [known, unknown, plain]);
        let rows: Vec<(bool, Option<i64>)> = log
            .connection
            .prepare("SELECT preempted, tnc_buffered_at_claim FROM ocp_session_usage ORDER BY session_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, [(true, Some(16_671)), (true, None), (false, None)]);
        // A backlog without a preempt is refused.
        assert!(log
            .connection
            .execute(
                "UPDATE ocp_session_usage SET tnc_buffered_at_claim = 1 WHERE peer = 'peerd'",
                [],
            )
            .is_err());
        drop(log);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_log_field_names_the_backlog_or_unknown() {
        assert_eq!(
            Preempted {
                tnc_buffered: Some(4321)
            }
            .log_field(),
            "tnc_buffered=4321"
        );
        assert_eq!(
            Preempted {
                tnc_buffered: Some(0)
            }
            .log_field(),
            "tnc_buffered=0"
        );
        assert_eq!(
            Preempted { tnc_buffered: None }.log_field(),
            "tnc_buffered=unknown"
        );
    }

    /// Station #850: a log made before the preempt columns opens, gets them,
    /// keeps its sessions as not preempted, and takes a preempted one.
    #[test]
    fn a_log_from_before_the_preempt_columns_gets_them() {
        let path = db("upgrade");
        let now = 1_800_000_000_000;
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE ocp_session_usage (\
                     session_id INTEGER PRIMARY KEY AUTOINCREMENT,\
                     ended_unix_ms INTEGER NOT NULL,\
                     peer TEXT NOT NULL,\
                     side TEXT NOT NULL CHECK (side IN ('placed', 'answered')),\
                     airtime_ms INTEGER NOT NULL CHECK (airtime_ms >= 0),\
                     airtime_measured INTEGER NOT NULL CHECK (airtime_measured IN (0, 1)),\
                     item_bytes_sent INTEGER NOT NULL CHECK (item_bytes_sent >= 0),\
                     item_bytes_received INTEGER NOT NULL CHECK (item_bytes_received >= 0));\
                 INSERT INTO ocp_session_usage (ended_unix_ms, peer, side, airtime_ms, \
                     airtime_measured, item_bytes_sent, item_bytes_received) \
                     VALUES (1799999999000, 'old', 'placed', 10, 1, 5, 0);",
            )
            .unwrap();
        }
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        let mut new = usage(now, "new");
        new.preempted = Some(Preempted {
            tnc_buffered: Some(7),
        });
        log.record(&new).unwrap();
        let saved = log.sessions().unwrap();
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].1.peer, "old");
        assert_eq!(saved[0].1.preempted, None);
        assert_eq!(saved[1].1, new);
        drop(log);
        // Opening again changes nothing.
        let (log, _) = SessionUsageLog::open(&path, now).unwrap();
        assert_eq!(log.sessions().unwrap().len(), 2);
        drop(log);
        let _ = std::fs::remove_file(&path);
    }
}
