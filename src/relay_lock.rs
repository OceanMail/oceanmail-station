//! The relay lock (station #868, ADR-031): may this Station relay an item
//! by radio now?
//!
//! Stations are built to run with nobody aboard. While the law on automatic
//! relay is unclear, a lock makes a person agree before mail this Station
//! carries for another one goes out by radio:
//!
//! | Staffing | Lock on | Lock off |
//! |---|---|---|
//! | [`Staffing::Attended`] | relays by itself | relays by itself |
//! | [`Staffing::Unattended`] | holds each carried item until one tap | relays by itself |
//!
//! [`may_relay`] is the one answer to "may this item be relayed by radio
//! now?". Normal mail and the Emergency engine (#842) both ask it.
//! Handing an item to the Wharf over the Internet ([`Path::Internet`])
//! never waits, and neither does mail for this boat's own people: only
//! carried mail is asked about at all.
//!
//! The lock is a config value (`OCEANMAIL_RELAY_LOCK`, read by
//! `oceanmail-ocp station`), which no user page changes. The staffing is a setting in the Station
//! state database, `Unattended` until someone sets it, with who set it and
//! when. A tap is kept there too, by the item's queue entry, so one tap
//! covers that item with all its retries, also after a restart.
//!
//! Holding an item changes no custody and starts no retry count: the item
//! just stays in its queue, and the next call asks again.

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::fmt;
use std::path::Path as FsPath;

/// The lock (ADR-031). On by default; lab mode and the simulator run with
/// it off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    On,
    Off,
}

impl Lock {
    /// `on` or `off`, as `OCEANMAIL_RELAY_LOCK` takes it.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "on" => Some(Lock::On),
            "off" => Some(Lock::Off),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Lock::On => "on",
            Lock::Off => "off",
        }
    }
}

/// Whether a person is aboard to agree to each relay.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Staffing {
    Attended,
    /// The default: nobody is assumed to be aboard.
    #[default]
    Unattended,
}

impl Staffing {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "attended" => Some(Staffing::Attended),
            "unattended" => Some(Staffing::Unattended),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Staffing::Attended => "attended",
            Staffing::Unattended => "unattended",
        }
    }
}

/// How the item would leave this Station.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Path {
    /// On the air, to another Station.
    Radio,
    /// To the Wharf over the Internet. Never waits.
    Internet,
}

/// May an item this Station carries for another one leave by `path` now?
/// `tapped`: a person agreed to relay this item. Mail for this boat's own
/// people is never asked about.
pub fn may_relay(lock: Lock, staffing: Staffing, path: Path, tapped: bool) -> bool {
    match (path, lock, staffing) {
        (Path::Internet, _, _) => true,
        (Path::Radio, Lock::Off, _) => true,
        (Path::Radio, Lock::On, Staffing::Attended) => true,
        (Path::Radio, Lock::On, Staffing::Unattended) => tapped,
    }
}

/// One carried item waiting for a tap, as the admin page will list it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Held {
    /// The Station it is queued for.
    pub peer: String,
    /// Its name in that queue: stable over retries and restarts.
    pub item: String,
    /// When it was first held.
    pub since_unix: i64,
}

/// Why the relay store can't answer. Callers hold the item: no answer is
/// never a yes.
#[derive(Debug)]
pub struct StoreError(String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError(e.to_string())
    }
}

/// The staffing setting, taps and held items in the Station state
/// database.
pub struct RelayStore {
    connection: Connection,
}

impl RelayStore {
    /// Open (and if need be create) the tables in the database at `path`.
    pub fn open(path: &FsPath) -> Result<Self, StoreError> {
        let connection = Connection::open(path)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        Self::with_connection(connection)
    }

    pub fn with_connection(connection: Connection) -> Result<Self, StoreError> {
        connection.execute_batch(
            "CREATE TABLE IF NOT EXISTS relay_staffing (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 staffing TEXT NOT NULL CHECK (staffing IN ('attended', 'unattended')),
                 changed_by TEXT NOT NULL,
                 changed_at_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_staffing_changes (
                 staffing TEXT NOT NULL,
                 changed_by TEXT NOT NULL,
                 changed_at_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_held (
                 peer TEXT NOT NULL,
                 item TEXT NOT NULL,
                 since_unix INTEGER NOT NULL,
                 PRIMARY KEY (peer, item)
             );
             CREATE TABLE IF NOT EXISTS relay_taps (
                 peer TEXT NOT NULL,
                 item TEXT NOT NULL,
                 tapped_by TEXT NOT NULL,
                 tapped_at_unix INTEGER NOT NULL,
                 PRIMARY KEY (peer, item)
             );",
        )?;
        Ok(RelayStore { connection })
    }

    /// The staffing setting. `Unattended` until someone sets it.
    pub fn staffing(&self) -> Result<Staffing, StoreError> {
        let text: Option<String> = self
            .connection
            .query_row(
                "SELECT staffing FROM relay_staffing WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match text {
            None => Ok(Staffing::default()),
            Some(t) => Staffing::parse(&t)
                .ok_or_else(|| StoreError(format!("relay_staffing: unknown value {t:?}"))),
        }
    }

    /// Set the staffing, and record who did it and when.
    pub fn set_staffing(
        &mut self,
        staffing: Staffing,
        by: &str,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO relay_staffing (id, staffing, changed_by, changed_at_unix)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT (id) DO UPDATE SET staffing = ?1, changed_by = ?2,
                 changed_at_unix = ?3",
            params![staffing.as_str(), by, now_unix],
        )?;
        tx.execute(
            "INSERT INTO relay_staffing_changes (staffing, changed_by, changed_at_unix)
             VALUES (?1, ?2, ?3)",
            params![staffing.as_str(), by, now_unix],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Has a person agreed to relay `item`, queued for `peer`?
    pub fn tapped(&self, peer: &str, item: &str) -> Result<bool, StoreError> {
        Ok(self
            .connection
            .query_row(
                "SELECT 1 FROM relay_taps WHERE peer = ?1 AND item = ?2",
                params![peer, item],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Record one tap: `by` agrees to relay `item`, queued for `peer`. It
    /// covers every retry of that item, also after a restart. A second tap
    /// keeps the first.
    pub fn tap(
        &mut self,
        peer: &str,
        item: &str,
        by: &str,
        now_unix: i64,
    ) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO relay_taps (peer, item, tapped_by, tapped_at_unix)
             VALUES (?1, ?2, ?3, ?4) ON CONFLICT (peer, item) DO NOTHING",
            params![peer, item, by, now_unix],
        )?;
        Ok(())
    }

    /// Note that `item`, queued for `peer`, waits for a tap. The first time
    /// it was held is kept.
    pub fn hold(&mut self, peer: &str, item: &str, now_unix: i64) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO relay_held (peer, item, since_unix) VALUES (?1, ?2, ?3)
             ON CONFLICT (peer, item) DO NOTHING",
            params![peer, item, now_unix],
        )?;
        Ok(())
    }

    /// Items waiting for a tap, the longest waiting first.
    pub fn held(&self) -> Result<Vec<Held>, StoreError> {
        let mut statement = self.connection.prepare(
            "SELECT peer, item, since_unix FROM relay_held h
             WHERE NOT EXISTS (SELECT 1 FROM relay_taps t
                               WHERE t.peer = h.peer AND t.item = h.item)
             ORDER BY since_unix, peer, item",
        )?;
        let rows = statement.query_map([], |r| {
            Ok(Held {
                peer: r.get(0)?,
                item: r.get(1)?,
                since_unix: r.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Forget `item`, queued for `peer`, once it has left the queue for
    /// good (custody went onward, or it was removed).
    pub fn forget(&mut self, peer: &str, item: &str) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM relay_held WHERE peer = ?1 AND item = ?2",
            params![peer, item],
        )?;
        tx.execute(
            "DELETE FROM relay_taps WHERE peer = ?1 AND item = ?2",
            params![peer, item],
        )?;
        tx.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
