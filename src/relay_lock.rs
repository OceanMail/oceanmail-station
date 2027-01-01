//! The relay lock (station #868 and #878, ADR-031): may this Station use
//! its radio now?
//!
//! Stations are built to run with nobody aboard. While the law on automatic
//! transmission is unclear, a lock makes a person agree first:
//!
//! | Staffing | Lock on | Lock off |
//! |---|---|---|
//! | [`Staffing::Attended`] | the radio is open | open |
//! | [`Staffing::Unattended`] | closed, until a tap opens it for a few hours | open |
//!
//! While the radio is closed ([`radio_open`] says no) the Station relays
//! nothing for others, places no call of its own accord and answers none,
//! so it receives no mail by radio. Two things still go, each because a
//! person agreed to that one message: mail that someone aboard sent, and a
//! carried item that was tapped ([`RelayStore::tap`]).
//!
//! [`may_relay`] is the one answer to "may this item be relayed by radio
//! now?". Normal mail and the Emergency engine (#842) both ask it. Handing
//! an item to the Wharf over the Internet ([`Path::Internet`]) never waits.
//!
//! The lock is a config value (`OCEANMAIL_RELAY_LOCK`, read by
//! `oceanmail-ocp station`), which no user page changes. The rest is in the
//! Station state database: the staffing, `Unattended` until someone sets
//! it, the timed tap, and the taps for one message, each with who and when.
//!
//! **Both the timed tap and Attended end by themselves**
//! ([`DEFAULT_TAP`], [`DEFAULT_ATTENDED`]), so that a forgotten one doesn't
//! leave an empty boat with an open radio. They are measured on the
//! machine's own running time, not its clock, which can be wrong or jump:
//! see [`Clock`].
//!
//! Holding an item changes no custody and starts no retry count: the item
//! just stays in its queue, and the next call asks again.

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use std::fmt;
use std::path::Path as FsPath;
use std::time::Duration;

/// How long one tap opens the radio (ADR-031 decision 6). A tuning value.
pub const DEFAULT_TAP: Duration = Duration::from_secs(4 * 3600);

/// How long Attended lasts when nobody touches the Station (ADR-031
/// "Details"). The ADR names no number; this is a tuning value.
pub const DEFAULT_ATTENDED: Duration = Duration::from_secs(12 * 3600);

/// The crew is told this long before Attended or a tap ends.
pub const ENDING_SOON: Duration = Duration::from_secs(30 * 60);

/// The daemon saves the time used at least this often, so that a power cut
/// with a wrong clock can't give much of it back.
pub const SAVE_EVERY: Duration = Duration::from_secs(60);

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

/// May this Station use its radio of its own accord now: call, answer, and
/// relay? `unlocked`: a timed tap is active.
pub fn radio_open(lock: Lock, staffing: Staffing, unlocked: bool) -> bool {
    may_relay(lock, staffing, Path::Radio, unlocked)
}

/// A reading of this machine's clocks.
///
/// Within one boot, time is counted on `up_s`, which runs also while the
/// machine sleeps and which nobody can set. Across a boot only the wall
/// clock can tell how long it was off: a wall clock that went backwards
/// ends what was running, because then the time used is unknown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clock {
    /// This boot's own id.
    pub boot_id: String,
    /// Seconds since this boot.
    pub up_s: i64,
    /// Seconds since the epoch.
    pub unix: i64,
}

impl Clock {
    /// Read them (Linux). An error means the time used can't be known.
    pub fn now() -> Result<Self, StoreError> {
        let read = |path: &str| {
            std::fs::read_to_string(path).map_err(|e| StoreError(format!("{path}: {e}")))
        };
        let up = read("/proc/uptime")?;
        let up_s = up
            .split(['.', ' '])
            .next()
            .and_then(|t| t.parse().ok())
            .ok_or_else(|| StoreError(format!("/proc/uptime: {up:?}")))?;
        let boot_id = read("/proc/sys/kernel/random/boot_id")?.trim().to_string();
        if boot_id.is_empty() {
            return Err(StoreError("no boot id".into()));
        }
        Ok(Clock {
            boot_id,
            up_s,
            unix: crate::now_unix(),
        })
    }
}

/// What opens the radio for a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Timer {
    Tap,
    Attended,
}

impl Timer {
    fn as_str(self) -> &'static str {
        match self {
            Timer::Tap => "tap",
            Timer::Attended => "attended",
        }
    }
}

/// A timer that is still running.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub by: String,
    pub since_unix: i64,
    pub left: Duration,
}

/// The staffing and the timed tap at one moment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Opening {
    /// Set when the Station is Attended.
    pub attended: Option<Running>,
    /// Set while a timed tap is active.
    pub tap: Option<Running>,
}

impl Opening {
    pub fn staffing(&self) -> Staffing {
        match self.attended {
            Some(_) => Staffing::Attended,
            None => Staffing::Unattended,
        }
    }

    /// How long until neither is running any more.
    pub fn left(&self) -> Option<Duration> {
        let left = |r: &Option<Running>| r.as_ref().map(|r| r.left);
        left(&self.attended).max(left(&self.tap))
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

/// The relay lock as the status API shows it (station #878): what the
/// radio service runs with, and whether it may use the radio now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LockView {
    /// `on` or `off` as the radio service last started with it; `null`
    /// when it has not run with this database yet.
    pub lock: Option<&'static str>,
    pub staffing: &'static str,
    /// May the Station call, answer and relay by radio now? `null` when
    /// the lock is not known.
    pub radio_open: Option<bool>,
    /// Why the radio is locked, in plain words; `null` when it is open or
    /// the lock is not known.
    pub locked_because: Option<&'static str>,
    /// Set while the Station is Attended.
    pub attended: Option<TimerView>,
    /// Set while a timed tap is active.
    pub tap: Option<TimerView>,
}

/// A running timer, without who set it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TimerView {
    pub since_unix: i64,
    pub ends_at_unix: i64,
}

/// Why the radio is locked: Unattended with no timed tap.
pub const LOCKED_UNATTENDED: &str =
    "the relay lock is on, nobody is aboard (Unattended) and no timed tap is active: \
     this Station answers no call and receives nothing by radio; only mail sent from \
     aboard and items a person tapped go";

impl LockView {
    fn new(lock: Option<Lock>, opening: &Opening, now_unix: i64) -> Self {
        let timer = |r: &Option<Running>| {
            r.as_ref().map(|r| TimerView {
                since_unix: r.since_unix,
                ends_at_unix: now_unix.saturating_add(secs(r.left)),
            })
        };
        let radio_open = lock.map(|l| radio_open(l, opening.staffing(), opening.tap.is_some()));
        LockView {
            lock: lock.map(Lock::as_str),
            staffing: opening.staffing().as_str(),
            radio_open,
            locked_because: (radio_open == Some(false)).then_some(LOCKED_UNATTENDED),
            attended: timer(&opening.attended),
            tap: timer(&opening.tap),
        }
    }
}

/// Read the [`LockView`] from the database at `path` without changing it.
/// `Ok(None)`: the relay tables are not there (the radio service has not
/// run with this database).
pub fn read_view(path: &FsPath, clock: &Clock) -> Result<Option<LockView>, StoreError> {
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let present = connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'relay_lock_in_use'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !present {
        return Ok(None);
    }
    // The tables are made together, so the rest are there too.
    let store = RelayStore { connection };
    let opening = store.opening(clock)?;
    Ok(Some(LockView::new(
        store.noted_lock()?,
        &opening,
        clock.unix,
    )))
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
             CREATE TABLE IF NOT EXISTS relay_timers (
                 kind TEXT PRIMARY KEY CHECK (kind IN ('tap', 'attended')),
                 set_by TEXT NOT NULL,
                 set_at_unix INTEGER NOT NULL,
                 length_s INTEGER NOT NULL,
                 used_s INTEGER NOT NULL,
                 boot_id TEXT NOT NULL,
                 up_s INTEGER NOT NULL,
                 saved_at_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_unlock_changes (
                 change TEXT NOT NULL CHECK (change IN ('unlock', 'lock')),
                 length_s INTEGER,
                 changed_by TEXT NOT NULL,
                 changed_at_unix INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_lock_in_use (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 lock TEXT NOT NULL CHECK (lock IN ('on', 'off')),
                 noted_at_unix INTEGER NOT NULL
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

    /// The staffing and the timed tap now. An Attended that has run out
    /// reads as Unattended.
    pub fn opening(&self, clock: &Clock) -> Result<Opening, StoreError> {
        let text: Option<String> = self
            .connection
            .query_row(
                "SELECT staffing FROM relay_staffing WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let staffing = match text {
            None => Staffing::default(),
            Some(t) => Staffing::parse(&t)
                .ok_or_else(|| StoreError(format!("relay_staffing: unknown value {t:?}")))?,
        };
        let attended = match staffing {
            Staffing::Attended => running(&self.connection, Timer::Attended, clock)?,
            Staffing::Unattended => None,
        };
        Ok(Opening {
            attended,
            tap: running(&self.connection, Timer::Tap, clock)?,
        })
    }

    /// Set the staffing, and record who did it and when. Attended lasts for
    /// `length`; setting it again starts the time again.
    pub fn set_staffing(
        &mut self,
        staffing: Staffing,
        length: Duration,
        by: &str,
        clock: &Clock,
    ) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        put_staffing(&tx, staffing, by, clock.unix)?;
        match staffing {
            Staffing::Attended => start(&tx, Timer::Attended, length, by, clock)?,
            Staffing::Unattended => end(&tx, Timer::Attended)?,
        }
        tx.commit()?;
        Ok(())
    }

    /// One tap: the radio is open for `length` from now.
    pub fn unlock(&mut self, length: Duration, by: &str, clock: &Clock) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        start(&tx, Timer::Tap, length, by, clock)?;
        tx.execute(
            "INSERT INTO relay_unlock_changes (change, length_s, changed_by, changed_at_unix)
             VALUES ('unlock', ?1, ?2, ?3)",
            params![secs(length), by, clock.unix],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Lock now: the timed tap ends, and Attended with it, or the radio
    /// would stay open.
    pub fn lock_now(&mut self, by: &str, clock: &Clock) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        end(&tx, Timer::Tap)?;
        end(&tx, Timer::Attended)?;
        put_staffing(&tx, Staffing::Unattended, by, clock.unix)?;
        tx.execute(
            "INSERT INTO relay_unlock_changes (change, changed_by, changed_at_unix)
             VALUES ('lock', ?1, ?2)",
            params![by, clock.unix],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Save the time used so far ([`SAVE_EVERY`]), and take out what has
    /// run out.
    pub fn save_used(&mut self, clock: &Clock) -> Result<(), StoreError> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for timer in [Timer::Tap, Timer::Attended] {
            match running(&tx, timer, clock)? {
                Some(r) => {
                    tx.execute(
                        "UPDATE relay_timers SET used_s = length_s - ?2, boot_id = ?3,
                             up_s = ?4, saved_at_unix = ?5
                         WHERE kind = ?1",
                        params![
                            timer.as_str(),
                            secs(r.left),
                            clock.boot_id,
                            clock.up_s,
                            clock.unix
                        ],
                    )?;
                }
                None => end(&tx, timer)?,
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The radio service notes the lock it runs with, for the status API:
    /// its setting is not in the API's own environment.
    pub fn note_lock(&mut self, lock: Lock, now_unix: i64) -> Result<(), StoreError> {
        self.connection.execute(
            "INSERT INTO relay_lock_in_use (id, lock, noted_at_unix) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET lock = ?1, noted_at_unix = ?2",
            params![lock.as_str(), now_unix],
        )?;
        Ok(())
    }

    /// The lock as the radio service last started with it. `None`: it has
    /// not run with this database.
    pub fn noted_lock(&self) -> Result<Option<Lock>, StoreError> {
        let text: Option<String> = self
            .connection
            .query_row("SELECT lock FROM relay_lock_in_use WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?;
        text.map(|t| {
            Lock::parse(&t)
                .ok_or_else(|| StoreError(format!("relay_lock_in_use: unknown value {t:?}")))
        })
        .transpose()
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

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

fn put_staffing(
    c: &Connection,
    staffing: Staffing,
    by: &str,
    now_unix: i64,
) -> Result<(), StoreError> {
    c.execute(
        "INSERT INTO relay_staffing (id, staffing, changed_by, changed_at_unix)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT (id) DO UPDATE SET staffing = ?1, changed_by = ?2,
             changed_at_unix = ?3",
        params![staffing.as_str(), by, now_unix],
    )?;
    c.execute(
        "INSERT INTO relay_staffing_changes (staffing, changed_by, changed_at_unix)
         VALUES (?1, ?2, ?3)",
        params![staffing.as_str(), by, now_unix],
    )?;
    Ok(())
}

fn start(
    c: &Connection,
    timer: Timer,
    length: Duration,
    by: &str,
    clock: &Clock,
) -> Result<(), StoreError> {
    c.execute(
        "INSERT OR REPLACE INTO relay_timers
             (kind, set_by, set_at_unix, length_s, used_s, boot_id, up_s, saved_at_unix)
         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?3)",
        params![
            timer.as_str(),
            by,
            clock.unix,
            secs(length),
            clock.boot_id,
            clock.up_s
        ],
    )?;
    Ok(())
}

fn end(c: &Connection, timer: Timer) -> Result<(), StoreError> {
    c.execute(
        "DELETE FROM relay_timers WHERE kind = ?1",
        params![timer.as_str()],
    )?;
    Ok(())
}

/// `timer`, when it has time left.
fn running(c: &Connection, timer: Timer, clock: &Clock) -> Result<Option<Running>, StoreError> {
    let row = c
        .query_row(
            "SELECT set_by, set_at_unix, length_s, used_s, boot_id, up_s, saved_at_unix
             FROM relay_timers WHERE kind = ?1",
            params![timer.as_str()],
            |r| {
                Ok((
                    Running {
                        by: r.get(0)?,
                        since_unix: r.get(1)?,
                        left: Duration::ZERO,
                    },
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((mut run, length, used, boot_id, up_s, saved_at)) = row else {
        return Ok(None);
    };
    let since_saved = if boot_id == clock.boot_id {
        clock.up_s.saturating_sub(up_s)
    } else {
        clock.unix.saturating_sub(saved_at)
    };
    if since_saved < 0 {
        return Ok(None); // the time used is unknown
    }
    let left = length.saturating_sub(used).saturating_sub(since_saved);
    if left <= 0 {
        return Ok(None);
    }
    run.left = Duration::from_secs(left as u64);
    Ok(Some(run))
}

#[cfg(test)]
mod tests;
