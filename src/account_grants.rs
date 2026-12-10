//! ADR-013 §4: account grants for paired devices.
//!
//! A device gets access to a mail account only when that account's own mail
//! credential is presented once, by the device itself, over TLS or loopback.
//! The Station checks the credential with an IMAP LOGIN against its own mail
//! store (Dovecot on loopback) and never stores it. Captain/Admin authority
//! never creates a grant.
//!
//! ADR-015 §5: a `station_admin` principal sets, changes or cancels an
//! account's departure date on this Station. At the departure time the
//! account's grants stop authorizing requests; the rows stay until purge.
//! Setting a date reads nothing of the account's mail and creates no grant.
use crate::auth::{
    private_response, AccountGrant, AccountPermission, AuthError, LabAuth, StationPermission,
};
use axum::{
    extract::{Path as ApiPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::json;
use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

/// Failed credential checks per device within the window before that device
/// is refused until the window passes.
pub const ACCOUNT_FAILURE_LIMIT: usize = 5;
const ACCOUNT_FAILURE_WINDOW: i64 = 600;
const IMAP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LINE: usize = 8 * 1024;
const MAX_PASSWORD: usize = 1024;

/// ADR-015 §5 and owner answer 1: grace between departure and purge.
pub const DEFAULT_GRACE_DAYS: i64 = 30;
/// Grace below this needs the account holder's own confirmation.
pub const MIN_UNCONFIRMED_GRACE_DAYS: i64 = 7;
pub const MAX_GRACE_DAYS: i64 = 365;
/// A departure date further ahead than this is refused as a likely mistake.
const MAX_DEPARTURE_AHEAD_DAYS: i64 = 3650;
const DAY_SECONDS: i64 = 86_400;

pub fn initialize_account_grant_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS device_account_grants (\n\
             device_id TEXT NOT NULL,\n\
             account_id TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL,\n\
             granted_at_unix INTEGER NOT NULL,\n\
             PRIMARY KEY (device_id, account_id)\n\
         );\n\
         CREATE TABLE IF NOT EXISTS account_departures (\n\
             account_id TEXT PRIMARY KEY NOT NULL,\n\
             departure_at_unix INTEGER NOT NULL,\n\
             grace_days INTEGER NOT NULL,\n\
             short_grace_confirmed_at_unix INTEGER,\n\
             set_by TEXT NOT NULL,\n\
             set_at_unix INTEGER NOT NULL\n\
         );\n\
         CREATE TABLE IF NOT EXISTS account_departure_policy (\n\
             id INTEGER PRIMARY KEY CHECK (id = 1),\n\
             default_grace_days INTEGER NOT NULL\n\
         );\n\
         CREATE TABLE IF NOT EXISTS account_purges (\n\
             account_id TEXT PRIMARY KEY NOT NULL,\n\
             departure_at_unix INTEGER NOT NULL,\n\
             grace_days INTEGER NOT NULL,\n\
             short_grace_confirmed INTEGER NOT NULL,\n\
             step TEXT NOT NULL,\n\
             started_at_unix INTEGER NOT NULL,\n\
             completed_at_unix INTEGER,\n\
             grants_removed INTEGER NOT NULL DEFAULT 0,\n\
             device_links_removed INTEGER NOT NULL DEFAULT 0\n\
         );",
    )
}

/// Mail login names: letters, digits and `. _ + @ -`, 1 to 128 characters.
pub fn valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+@-".contains(&c))
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_account_grant_schema(&connection)?;
    Ok(connection)
}

/// The grants that authorize a request at `now`. A grant for an account
/// whose departure time has passed (ADR-015 §5) authorizes nothing, although
/// its row stays until purge. A purged account (station #138) has no rows
/// left; any that appeared would authorize nothing either. Read on every
/// request, like revocation.
pub fn load_account_grants(
    db: &Path,
    device_id: &str,
    now: i64,
) -> rusqlite::Result<Vec<AccountGrant>> {
    let connection = open(db)?;
    let mut statement = connection.prepare(
        "SELECT g.account_id, g.permissions_json FROM device_account_grants g\n\
         WHERE g.device_id = ?1 AND NOT EXISTS (\n\
             SELECT 1 FROM account_departures d\n\
             WHERE d.account_id = g.account_id AND d.departure_at_unix <= ?2)\n\
         AND NOT EXISTS (SELECT 1 FROM account_purges p WHERE p.account_id = g.account_id)\n\
         ORDER BY g.account_id",
    )?;
    let rows = statement.query_map(params![device_id, now], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut grants = Vec::new();
    for row in rows {
        let (account_id, permissions_json) = row?;
        // A row that no longer parses grants nothing (fail closed).
        if let Ok(permissions) = serde_json::from_str::<Vec<AccountPermission>>(&permissions_json) {
            grants.push(AccountGrant::new(account_id, permissions));
        }
    }
    Ok(grants)
}

fn store_grant(
    db: &Path,
    device_id: &str,
    account_id: &str,
    permissions: &[AccountPermission],
    now: i64,
) -> rusqlite::Result<()> {
    let mut connection = open(db)?;
    // The grant and its audit event commit together.
    let connection = connection.transaction()?;
    connection.execute(
        "INSERT INTO device_account_grants(device_id, account_id, permissions_json, granted_at_unix)\n\
         VALUES (?1, ?2, ?3, ?4)\n\
         ON CONFLICT(device_id, account_id) DO UPDATE SET\n\
           permissions_json = excluded.permissions_json, granted_at_unix = excluded.granted_at_unix",
        params![
            device_id,
            account_id,
            serde_json::to_string(permissions).unwrap_or_else(|_| "[]".into()),
            now
        ],
    )?;
    log_grant_event(
        &connection,
        device_id,
        account_id,
        now,
        "account_grant_added",
        "device",
    )?;
    connection.commit()
}

fn remove_grant(db: &Path, device_id: &str, account_id: &str, now: i64) -> rusqlite::Result<bool> {
    remove_grant_as(db, device_id, account_id, now, "device")
}

/// `actor` is `device` (the device dropped its own grant) or
/// `account_holder` (the holder removed it with their mail credential).
fn remove_grant_as(
    db: &Path,
    device_id: &str,
    account_id: &str,
    now: i64,
    actor: &str,
) -> rusqlite::Result<bool> {
    let mut connection = open(db)?;
    // The removal and its audit event commit together.
    let connection = connection.transaction()?;
    let removed = connection.execute(
        "DELETE FROM device_account_grants WHERE device_id = ?1 AND account_id = ?2",
        params![device_id, account_id],
    )? > 0;
    if removed {
        log_grant_event(
            &connection,
            device_id,
            account_id,
            now,
            "account_grant_removed",
            actor,
        )?;
    }
    connection.commit()?;
    Ok(removed)
}

/// Grant changes go to the device event log like pairing and revocation:
/// device and account only, never the credential.
fn log_grant_event(
    connection: &Connection,
    device_id: &str,
    account_id: &str,
    now: i64,
    event: &str,
    actor: &str,
) -> rusqlite::Result<()> {
    crate::devices::initialize_device_schema(connection)?;
    crate::devices::log_event(
        connection,
        Some(device_id),
        None,
        now,
        event,
        actor,
        Some(account_id),
    )
}

/// Every device holding a grant for `account_id`, with its label, for the
/// account holder's own view. Revoked devices hold no grants.
fn load_account_devices(db: &Path, account_id: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
    let connection = open(db)?;
    crate::devices::initialize_device_schema(&connection)?;
    let mut statement = connection.prepare(
        "SELECT g.device_id, d.label, g.permissions_json, g.granted_at_unix\n\
         FROM device_account_grants g LEFT JOIN paired_devices d ON d.device_id = g.device_id\n\
         WHERE g.account_id = ?1 ORDER BY g.granted_at_unix, g.device_id",
    )?;
    let rows = statement.query_map(params![account_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut devices = Vec::new();
    for row in rows {
        let (device_id, label, permissions_json, granted_at) = row?;
        let permissions: Vec<AccountPermission> =
            serde_json::from_str(&permissions_json).unwrap_or_default();
        devices.push(json!({
            "device_id": device_id,
            "label": label,
            "permissions": permissions,
            "granted_at_unix": granted_at,
        }));
    }
    Ok(devices)
}

// ---------------------------------------------------------------- departure

/// An account's departure from this Station (ADR-015 §5). Non-content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Departure {
    pub account_id: String,
    pub departure_at_unix: i64,
    pub grace_days: i64,
    /// The account holder agreed to a grace below
    /// [`MIN_UNCONFIRMED_GRACE_DAYS`] for this departure.
    pub short_grace_confirmed: bool,
}

impl Departure {
    pub fn departed(&self, now: i64) -> bool {
        self.departure_at_unix <= now
    }

    pub fn grace_ends_at_unix(&self) -> i64 {
        self.departure_at_unix
            .saturating_add(self.grace_days.saturating_mul(DAY_SECONDS))
    }

    fn json(&self, now: i64) -> serde_json::Value {
        json!({
            "account_id": self.account_id,
            "departure_at_unix": self.departure_at_unix,
            "grace_days": self.grace_days,
            "grace_ends_at_unix": self.grace_ends_at_unix(),
            "short_grace_confirmed": self.short_grace_confirmed,
            "departed": self.departed(now),
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum DepartureError {
    /// The departure time has passed; it can no longer be changed or cancelled.
    Passed,
    /// The requested departure time is before now.
    InPast,
    /// Departure time or grace outside the accepted range.
    Invalid,
    /// Grace below the floor without the account holder's confirmation.
    ShortGraceUnconfirmed,
    Storage,
}

impl From<rusqlite::Error> for DepartureError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

/// The account's departure. After purge (station #138) the departure row is
/// gone and the purge record answers instead, so a purged account still
/// reads as departed: its departure cannot be changed or cancelled, no grant
/// can be added, and the submission policy keeps refusing its new mail.
fn read_departure(
    connection: &Connection,
    account_id: &str,
) -> rusqlite::Result<Option<Departure>> {
    if let Some(departure) = read_departure_row(connection, account_id)? {
        return Ok(Some(departure));
    }
    connection
        .query_row(
            "SELECT departure_at_unix, grace_days, short_grace_confirmed\n\
             FROM account_purges WHERE account_id = ?1",
            params![account_id],
            |row| {
                Ok(Departure {
                    account_id: account_id.to_string(),
                    departure_at_unix: row.get(0)?,
                    grace_days: row.get(1)?,
                    short_grace_confirmed: row.get::<_, i64>(2)? != 0,
                })
            },
        )
        .optional()
}

fn read_departure_row(
    connection: &Connection,
    account_id: &str,
) -> rusqlite::Result<Option<Departure>> {
    connection
        .query_row(
            "SELECT departure_at_unix, grace_days, short_grace_confirmed_at_unix\n\
             FROM account_departures WHERE account_id = ?1",
            params![account_id],
            |row| {
                Ok(Departure {
                    account_id: account_id.to_string(),
                    departure_at_unix: row.get(0)?,
                    grace_days: row.get(1)?,
                    short_grace_confirmed: row.get::<_, Option<i64>>(2)?.is_some(),
                })
            },
        )
        .optional()
}

pub fn load_departure(db: &Path, account_id: &str) -> rusqlite::Result<Option<Departure>> {
    read_departure(&open(db)?, account_id)
}

fn read_default_grace_days(connection: &Connection) -> rusqlite::Result<i64> {
    Ok(connection
        .query_row(
            "SELECT default_grace_days FROM account_departure_policy WHERE id = 1",
            [],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .unwrap_or(DEFAULT_GRACE_DAYS))
}

/// This Station's grace for a departure that names none.
pub fn load_default_grace_days(db: &Path) -> rusqlite::Result<i64> {
    read_default_grace_days(&open(db)?)
}

fn log_departure_event(
    connection: &Connection,
    now: i64,
    event: &str,
    actor: &str,
    detail: &str,
) -> rusqlite::Result<()> {
    crate::devices::initialize_device_schema(connection)?;
    crate::devices::log_event(connection, None, None, now, event, actor, Some(detail))
}

/// The Station default has no single account holder to confirm a short
/// grace, so it cannot go below the floor.
pub fn set_default_grace_days(
    db: &Path,
    days: i64,
    actor: &str,
    now: i64,
) -> Result<(), DepartureError> {
    if !(MIN_UNCONFIRMED_GRACE_DAYS..=MAX_GRACE_DAYS).contains(&days) {
        return Err(DepartureError::Invalid);
    }
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    transaction.execute(
        "INSERT INTO account_departure_policy(id, default_grace_days) VALUES (1, ?1)\n\
         ON CONFLICT(id) DO UPDATE SET default_grace_days = excluded.default_grace_days",
        params![days],
    )?;
    log_departure_event(
        &transaction,
        now,
        "departure_default_grace_changed",
        actor,
        &format!("default_grace_days={days}"),
    )?;
    transaction.commit()?;
    Ok(())
}

/// Set or change an account's departure. `grace_days` None keeps the
/// account's current grace, or takes the Station default on first set. The
/// check, the row and its audit event commit together.
pub fn set_departure(
    db: &Path,
    account_id: &str,
    departure_at_unix: i64,
    grace_days: Option<i64>,
    actor: &str,
    now: i64,
) -> Result<Departure, DepartureError> {
    if departure_at_unix < now {
        return Err(DepartureError::InPast);
    }
    if departure_at_unix - now > MAX_DEPARTURE_AHEAD_DAYS * DAY_SECONDS {
        return Err(DepartureError::Invalid);
    }
    if grace_days.is_some_and(|days| !(0..=MAX_GRACE_DAYS).contains(&days)) {
        return Err(DepartureError::Invalid);
    }
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let existing = read_departure(&transaction, account_id)?;
    if existing.as_ref().is_some_and(|d| d.departed(now)) {
        return Err(DepartureError::Passed);
    }
    let grace_days = match (grace_days, &existing) {
        (Some(days), _) => days,
        (None, Some(existing)) => existing.grace_days,
        (None, None) => read_default_grace_days(&transaction)?,
    };
    let confirmed = existing.as_ref().is_some_and(|d| d.short_grace_confirmed);
    if grace_days < MIN_UNCONFIRMED_GRACE_DAYS && !confirmed {
        return Err(DepartureError::ShortGraceUnconfirmed);
    }
    transaction.execute(
        "INSERT INTO account_departures(account_id, departure_at_unix, grace_days, set_by, set_at_unix)\n\
         VALUES (?1, ?2, ?3, ?4, ?5)\n\
         ON CONFLICT(account_id) DO UPDATE SET\n\
           departure_at_unix = excluded.departure_at_unix, grace_days = excluded.grace_days,\n\
           set_by = excluded.set_by, set_at_unix = excluded.set_at_unix",
        params![account_id, departure_at_unix, grace_days, actor, now],
    )?;
    log_departure_event(
        &transaction,
        now,
        if existing.is_some() {
            "account_departure_changed"
        } else {
            "account_departure_set"
        },
        actor,
        &format!("{account_id} departure_at_unix={departure_at_unix} grace_days={grace_days}"),
    )?;
    transaction.commit()?;
    Ok(Departure {
        account_id: account_id.to_string(),
        departure_at_unix,
        grace_days,
        short_grace_confirmed: confirmed,
    })
}

/// Cancel a departure that has not passed. Ok(false): none was set.
pub fn cancel_departure(
    db: &Path,
    account_id: &str,
    actor: &str,
    now: i64,
) -> Result<bool, DepartureError> {
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(existing) = read_departure(&transaction, account_id)? else {
        return Ok(false);
    };
    if existing.departed(now) {
        return Err(DepartureError::Passed);
    }
    transaction.execute(
        "DELETE FROM account_departures WHERE account_id = ?1",
        params![account_id],
    )?;
    log_departure_event(
        &transaction,
        now,
        "account_departure_cancelled",
        actor,
        account_id,
    )?;
    transaction.commit()?;
    Ok(true)
}

// ---------------------------------------------------------------- purge

// ADR-015 §5 (station #138): at the end of grace the Station removes the
// account's grants and device-to-account links and keeps one non-content
// purge record. The departure moves into that record, so the account still
// reads as departed after purge (`read_departure`).

/// One step of an account purge (ADR-015 §5, station #138). Each step is its
/// own transaction and records the next step in the purge row, so a purge
/// cut off between steps (a power cut) carries on from where it stopped the
/// next time [`run_due_purges`] runs, and running a step twice changes
/// nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeStep {
    /// The purge row exists; the account's grants are next.
    Grants,
    /// Grants are gone; the device-to-account links are next.
    DeviceLinks,
    /// Links are gone; the last step moves the departure into the record.
    Finish,
    /// Purged. Nothing is left to do.
    Done,
}

impl PurgeStep {
    fn as_str(self) -> &'static str {
        match self {
            Self::Grants => "grants",
            Self::DeviceLinks => "device_links",
            Self::Finish => "finish",
            Self::Done => "done",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "grants" => Self::Grants,
            "device_links" => Self::DeviceLinks,
            "finish" => Self::Finish,
            "done" => Self::Done,
            _ => return None,
        })
    }
}

/// The non-content purge record (ADR-015 §5 "Purge record"): the account
/// reference, its departure, when the purge ran and how many items it
/// removed. Never anything from the account's mail.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgeRecord {
    pub account_id: String,
    pub departure_at_unix: i64,
    pub grace_days: i64,
    pub started_at_unix: i64,
    /// None while the purge is still in progress.
    pub purged_at_unix: Option<i64>,
    pub grants_removed: i64,
    pub device_links_removed: i64,
}

impl PurgeRecord {
    pub fn json(&self) -> serde_json::Value {
        json!({
            "account_id": self.account_id,
            "departure_at_unix": self.departure_at_unix,
            "grace_days": self.grace_days,
            "started_at_unix": self.started_at_unix,
            "purged_at_unix": self.purged_at_unix,
            "items": {
                "account_grants": self.grants_removed,
                "device_account_links": self.device_links_removed,
            },
            // ADR-015 owner answer 2 asks for the unsynced count. There is
            // no sync model yet, so the Station cannot know it. Never 0.
            "unsynced_count": "unknown",
        })
    }

    fn detail(&self) -> String {
        format!(
            "{} departure_at_unix={} grace_days={} account_grants={} device_account_links={} unsynced_count=unknown",
            self.account_id,
            self.departure_at_unix,
            self.grace_days,
            self.grants_removed,
            self.device_links_removed
        )
    }
}

fn read_purge(
    connection: &Connection,
    account_id: &str,
) -> rusqlite::Result<Option<(PurgeRecord, Option<PurgeStep>)>> {
    connection
        .query_row(
            "SELECT departure_at_unix, grace_days, started_at_unix, completed_at_unix,\n\
                    grants_removed, device_links_removed, step\n\
             FROM account_purges WHERE account_id = ?1",
            params![account_id],
            |row| {
                Ok((
                    PurgeRecord {
                        account_id: account_id.to_string(),
                        departure_at_unix: row.get(0)?,
                        grace_days: row.get(1)?,
                        started_at_unix: row.get(2)?,
                        purged_at_unix: row.get(3)?,
                        grants_removed: row.get(4)?,
                        device_links_removed: row.get(5)?,
                    },
                    PurgeStep::parse(&row.get::<_, String>(6)?),
                ))
            },
        )
        .optional()
}

/// The account's purge record, finished or in progress.
pub fn load_purge_record(db: &Path, account_id: &str) -> rusqlite::Result<Option<PurgeRecord>> {
    Ok(read_purge(&open(db)?, account_id)?.map(|(record, _)| record))
}

/// Run the next step of `account_id`'s purge at `now` and return the step
/// that is next afterwards. A purge starts only once the account's grace has
/// ended; before that, or for an account with no departure, this does
/// nothing and returns `Ok(None)`. Each call is one transaction.
pub fn purge_step(db: &Path, account_id: &str, now: i64) -> rusqlite::Result<Option<PurgeStep>> {
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let next = match read_purge(&transaction, account_id)? {
        None => {
            let Some(departure) = read_departure_row(&transaction, account_id)? else {
                return Ok(None);
            };
            if departure.grace_ends_at_unix() > now {
                return Ok(None);
            }
            transaction.execute(
                "INSERT INTO account_purges(account_id, departure_at_unix, grace_days,\n\
                     short_grace_confirmed, step, started_at_unix)\n\
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    account_id,
                    departure.departure_at_unix,
                    departure.grace_days,
                    departure.short_grace_confirmed,
                    PurgeStep::Grants.as_str(),
                    now
                ],
            )?;
            log_departure_event(
                &transaction,
                now,
                "account_purge_started",
                "station",
                account_id,
            )?;
            PurgeStep::Grants
        }
        // An unknown step name means a newer Station wrote this row: leave
        // it alone rather than guess.
        Some((_, None)) => return Ok(None),
        Some((_, Some(PurgeStep::Done))) => PurgeStep::Done,
        Some((_, Some(PurgeStep::Grants))) => {
            let removed = transaction.execute(
                "DELETE FROM device_account_grants WHERE account_id = ?1",
                params![account_id],
            )?;
            transaction.execute(
                "UPDATE account_purges SET grants_removed = grants_removed + ?2, step = ?3\n\
                 WHERE account_id = ?1",
                params![account_id, removed as i64, PurgeStep::DeviceLinks.as_str()],
            )?;
            PurgeStep::DeviceLinks
        }
        Some((_, Some(PurgeStep::DeviceLinks))) => {
            let removed = crate::devices::remove_account_links(&transaction, account_id)?;
            transaction.execute(
                "UPDATE account_purges SET device_links_removed = device_links_removed + ?2,\n\
                     step = ?3\n\
                 WHERE account_id = ?1",
                params![account_id, removed as i64, PurgeStep::Finish.as_str()],
            )?;
            PurgeStep::Finish
        }
        Some((_, Some(PurgeStep::Finish))) => {
            transaction.execute(
                "DELETE FROM account_departures WHERE account_id = ?1",
                params![account_id],
            )?;
            transaction.execute(
                "UPDATE account_purges SET completed_at_unix = ?2, step = ?3 WHERE account_id = ?1",
                params![account_id, now, PurgeStep::Done.as_str()],
            )?;
            let (record, _) = read_purge(&transaction, account_id)?
                .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
            log_departure_event(
                &transaction,
                now,
                "account_purged",
                "station",
                &record.detail(),
            )?;
            PurgeStep::Done
        }
    };
    transaction.commit()?;
    Ok(Some(next))
}

/// Purge `account_id` to the end, if its grace has ended at `now`. Returns
/// the finished record, or None when no purge is due.
pub fn purge_account(
    db: &Path,
    account_id: &str,
    now: i64,
) -> rusqlite::Result<Option<PurgeRecord>> {
    loop {
        match purge_step(db, account_id, now)? {
            None => return Ok(None),
            Some(PurgeStep::Done) => return load_purge_record(db, account_id),
            Some(_) => {}
        }
    }
}

/// Every account whose grace has ended at `now` and that is not yet fully
/// purged, including purges cut off part way.
fn due_purges(db: &Path, now: i64) -> rusqlite::Result<Vec<String>> {
    let connection = open(db)?;
    let mut statement = connection.prepare(
        "SELECT account_id FROM account_purges WHERE completed_at_unix IS NULL\n\
         UNION\n\
         SELECT account_id FROM account_departures\n\
         WHERE departure_at_unix + grace_days * ?1 <= ?2\n\
         ORDER BY account_id",
    )?;
    let rows = statement.query_map(params![DAY_SECONDS, now], |row| row.get(0))?;
    rows.collect()
}

/// The periodic purge (main.rs): finish every purge that is due at `now`.
/// One account's failure does not stop the others; it is tried again on the
/// next run. Returns the records finished by this run.
pub fn run_due_purges(db: &Path, now: i64) -> rusqlite::Result<Vec<PurgeRecord>> {
    let mut finished = Vec::new();
    for account_id in due_purges(db, now)? {
        match purge_account(db, &account_id, now) {
            Ok(Some(record)) => finished.push(record),
            Ok(None) => {}
            // No account name in the log line: the purge record has it.
            Err(_) => eprintln!("account purge: a purge step failed; retrying next run"),
        }
    }
    Ok(finished)
}

/// Record that the account holder agreed to a grace below the floor for the
/// departure currently set. The caller must already have authenticated the
/// holder; no route calls this yet (it comes with holder self-service).
/// Ok(false): no departure is set, or it has passed. Cancelling the
/// departure drops the confirmation with it.
pub fn confirm_short_grace(db: &Path, account_id: &str, now: i64) -> rusqlite::Result<bool> {
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let confirmed = transaction.execute(
        "UPDATE account_departures SET short_grace_confirmed_at_unix = ?2\n\
         WHERE account_id = ?1 AND departure_at_unix > ?2",
        params![account_id, now],
    )? > 0;
    if confirmed {
        log_departure_event(
            &transaction,
            now,
            "account_short_grace_confirmed",
            "account_holder",
            account_id,
        )?;
    }
    transaction.commit()?;
    Ok(confirmed)
}

// ---------------------------------------------------------------- IMAP check

#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The mail store could not be reached or answered unexpectedly.
    Unavailable,
}

/// Checks a mail credential with IMAP LOGIN against the Station's own mail
/// store. Loopback only: the credential never leaves the Station host.
#[derive(Clone, Debug)]
pub struct ImapVerifier {
    addr: SocketAddr,
}

/// `OCEANMAIL_IMAP_VERIFY_ADDR`, e.g. `127.0.0.1:143`. Refuses non-loopback.
pub fn parse_imap_verify_addr(value: &str) -> io::Result<ImapVerifier> {
    let addr: SocketAddr = value
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid IMAP verify address"))?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IMAP verify address must be loopback",
        ));
    }
    Ok(ImapVerifier { addr })
}

async fn read_line(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<String> {
    let mut line = Vec::new();
    let read = (&mut *reader)
        .take(MAX_LINE as u64)
        .read_until(b'\n', &mut line)
        .await
        .ok()?;
    if read == 0 || !line.ends_with(b"\n") {
        return None;
    }
    Some(String::from_utf8_lossy(&line).trim_end().to_string())
}

impl ImapVerifier {
    /// Ok(true) = accepted, Ok(false) = rejected (`NO`), Err = no usable answer.
    pub async fn verify(&self, account: &str, password: &str) -> Result<bool, VerifyError> {
        if !valid_account_id(account)
            || password.is_empty()
            || password.len() > MAX_PASSWORD
            || password.bytes().any(|b| b == 0)
        {
            return Ok(false);
        }
        tokio::time::timeout(IMAP_TIMEOUT, self.login(account, password))
            .await
            .unwrap_or(Err(VerifyError::Unavailable))
    }

    async fn login(&self, account: &str, password: &str) -> Result<bool, VerifyError> {
        let stream = TcpStream::connect(self.addr)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let greeting = read_line(&mut reader)
            .await
            .ok_or(VerifyError::Unavailable)?;
        if !greeting.starts_with("* OK") {
            return Err(VerifyError::Unavailable);
        }
        // Synchronizing literals carry any byte except NUL, so no quoting rules
        // apply to the password.
        write
            .write_all(format!("a1 LOGIN {{{}}}\r\n", account.len()).as_bytes())
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        if !self.continuation(&mut reader).await? {
            return Ok(false);
        }
        let mut second = account.as_bytes().to_vec();
        second.extend_from_slice(format!(" {{{}}}\r\n", password.len()).as_bytes());
        write
            .write_all(&second)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        if !self.continuation(&mut reader).await? {
            return Ok(false);
        }
        let mut third = password.as_bytes().to_vec();
        third.extend_from_slice(b"\r\n");
        write
            .write_all(&third)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        let result = loop {
            let line = read_line(&mut reader)
                .await
                .ok_or(VerifyError::Unavailable)?;
            if line.starts_with("a1 OK") {
                break Ok(true);
            }
            if line.starts_with("a1 NO") {
                break no_response(&line);
            }
            if line.starts_with("a1 ") {
                break Err(VerifyError::Unavailable);
            }
            // Untagged data (CAPABILITY etc.) is ignored.
        };
        let _ = write.write_all(b"a2 LOGOUT\r\n").await;
        result
    }

    /// True on `+` continuation; false if the server ended the command
    /// with NO; error otherwise.
    async fn continuation(
        &self,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> Result<bool, VerifyError> {
        loop {
            let line = read_line(reader).await.ok_or(VerifyError::Unavailable)?;
            if line.starts_with('+') {
                return Ok(true);
            }
            if line.starts_with("a1 NO") {
                return no_response(&line);
            }
            if line.starts_with("a1 ") {
                return Err(VerifyError::Unavailable);
            }
        }
    }
}

/// A tagged `NO`: a rejected credential, unless its response code says the
/// mail store itself cannot check it now (RFC 5530), which is not the
/// user's fault and must not count as a failed attempt.
fn no_response(line: &str) -> Result<bool, VerifyError> {
    const NOT_THE_USER: [&str; 3] = ["[UNAVAILABLE]", "[PRIVACYREQUIRED]", "[SERVERBUG]"];
    let upper = line.to_ascii_uppercase();
    if NOT_THE_USER.iter().any(|code| upper.contains(code)) {
        Err(VerifyError::Unavailable)
    } else {
        Ok(false)
    }
}

// ---------------------------------------------------------------- HTTP

#[derive(Clone)]
pub struct AccountGrantState {
    pub auth: LabAuth,
    pub db_path: PathBuf,
    pub verifier: Option<ImapVerifier>,
    failures: Arc<Mutex<Vec<(String, i64)>>>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl AccountGrantState {
    pub fn new(auth: LabAuth, db_path: PathBuf, verifier: Option<ImapVerifier>) -> Self {
        Self {
            auth,
            db_path,
            verifier,
            failures: Arc::new(Mutex::new(Vec::new())),
            clock: Arc::new(crate::now_unix),
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }

    fn locked_out(&self, device_id: &str, now: i64) -> bool {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.retain(|(_, t)| now - *t < ACCOUNT_FAILURE_WINDOW);
        failures.iter().filter(|(d, _)| d == device_id).count() >= ACCOUNT_FAILURE_LIMIT
    }

    fn note_failure(&self, device_id: &str, now: i64) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.push((device_id.to_string(), now));
    }
}

pub fn build_account_grant_router(state: AccountGrantState) -> Router {
    Router::new()
        .route("/api/v1/devices/self/accounts", get(list_own).post(add_own))
        .route(
            "/api/v1/devices/self/accounts/{account_id}",
            delete(remove_own),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/grants",
            post(holder_list),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/grants/{device_id}/remove",
            post(holder_remove),
        )
        .route(
            "/api/v1/accounts/departure-policy",
            get(departure_policy).put(set_departure_policy),
        )
        .route(
            "/api/v1/accounts/{account_id}/departure",
            get(departure).put(put_departure).delete(delete_departure),
        )
        .with_state(state)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    private_response(json!({ "error": code }), status)
}

/// Only a paired device acting for itself; lab runtime credentials cannot
/// create or hold device grants.
fn device(state: &AccountGrantState, headers: &HeaderMap) -> Result<String, AuthError> {
    let context = state.auth.authenticate(headers, state.now())?;
    context
        .paired_device_id()
        .map(str::to_string)
        .ok_or(AuthError::Forbidden)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    account: String,
    password: String,
    #[serde(default)]
    permissions: Option<Vec<AccountPermission>>,
}

async fn add_own(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    Json(body): Json<AddBody>,
) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let Some(verifier) = state.verifier.clone() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_verification_not_configured",
        );
    };
    let now = state.now();
    if !valid_account_id(&body.account) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if state.locked_out(&device_id, now) {
        return error(StatusCode::TOO_MANY_REQUESTS, "too_many_failures");
    }
    let permissions = body.permissions.unwrap_or_else(|| {
        vec![
            AccountPermission::ContextRead,
            AccountPermission::SentEvidenceRead,
        ]
    });
    let mut permissions = permissions;
    permissions.sort_by_key(|p| format!("{p:?}"));
    permissions.dedup();
    if permissions.is_empty() {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if let Err(response) = check_holder(
        &state,
        &verifier,
        &device_id,
        &body.account,
        &body.password,
        now,
    )
    .await
    {
        return *response;
    }
    // A grant stored after departure would authorize nothing; say so, and
    // only to someone who has just proved they hold the account.
    match load_departure(&state.db_path, &body.account) {
        Ok(Some(departure)) if departure.departed(now) => {
            return error(StatusCode::CONFLICT, "account_departed");
        }
        Ok(_) => {}
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
    match store_grant(&state.db_path, &device_id, &body.account, &permissions, now) {
        Ok(()) => private_response(
            json!({ "account_id": body.account, "permissions": permissions }),
            StatusCode::CREATED,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

async fn list_own(State(state): State<AccountGrantState>, headers: HeaderMap) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    match load_account_grants(&state.db_path, &device_id, state.now()) {
        Ok(grants) => private_response(json!({ "account_grants": grants }), StatusCode::OK),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

async fn remove_own(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    match remove_grant(&state.db_path, &device_id, &account_id, state.now()) {
        Ok(removed) => private_response(
            json!({ "account_id": account_id, "removed": removed }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

/// The account holder's own mail credential, checked against the Station's
/// mail store, with the per-device failure lockout.
async fn check_holder(
    state: &AccountGrantState,
    verifier: &ImapVerifier,
    device_id: &str,
    account: &str,
    password: &str,
    now: i64,
) -> Result<(), Box<Response>> {
    match verifier.verify(account, password).await {
        Ok(true) => Ok(()),
        Ok(false) => {
            state.note_failure(device_id, now);
            // Wrong password and unknown account are indistinguishable.
            Err(Box::new(error(
                StatusCode::FORBIDDEN,
                "account_credential_rejected",
            )))
        }
        Err(VerifyError::Unavailable) => Err(Box::new(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        ))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HolderBody {
    password: String,
}

/// Common gate for the holder routes: a paired device, a configured mail
/// store, a valid account name, no lockout, and the holder's credential.
async fn holder_gate(
    state: &AccountGrantState,
    headers: &HeaderMap,
    account_id: &str,
    password: &str,
) -> Result<(), Box<Response>> {
    let device_id = device(state, headers).map_err(|e| Box::new(e.into_response()))?;
    let Some(verifier) = state.verifier.clone() else {
        return Err(Box::new(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_verification_not_configured",
        )));
    };
    let now = state.now();
    if !valid_account_id(account_id) {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
    }
    if state.locked_out(&device_id, now) {
        return Err(Box::new(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_failures",
        )));
    }
    check_holder(state, &verifier, &device_id, account_id, password, now).await
}

/// The account holder lists every device granted to their account.
async fn holder_list(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
    Json(body): Json<HolderBody>,
) -> Response {
    if let Err(response) = holder_gate(&state, &headers, &account_id, &body.password).await {
        return *response;
    }
    match load_account_devices(&state.db_path, &account_id) {
        Ok(devices) => private_response(
            json!({ "account_id": account_id, "devices": devices }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

/// The account holder removes any device's grant to their account, for
/// example a lost phone, without the Station admin.
async fn holder_remove(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath((account_id, device_id)): ApiPath<(String, String)>,
    Json(body): Json<HolderBody>,
) -> Response {
    if let Err(response) = holder_gate(&state, &headers, &account_id, &body.password).await {
        return *response;
    }
    match remove_grant_as(
        &state.db_path,
        &device_id,
        &account_id,
        state.now(),
        "account_holder",
    ) {
        Ok(removed) => private_response(
            json!({ "account_id": account_id, "device_id": device_id, "removed": removed }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

// ---------------------------------------------------------------- departure HTTP

/// A `station_admin` principal (paired device or loopback lab credential),
/// as for device management. Returns the audit actor and the request time.
fn admin(state: &AccountGrantState, headers: &HeaderMap) -> Result<(String, i64), AuthError> {
    let now = state.now();
    let context = state.auth.authenticate(headers, now)?;
    context.require_station(StationPermission::StationAdmin)?;
    Ok((context.actor(), now))
}

fn departure_error(err: DepartureError) -> Response {
    match err {
        DepartureError::Passed => error(StatusCode::CONFLICT, "departure_passed"),
        DepartureError::InPast => error(StatusCode::BAD_REQUEST, "departure_in_past"),
        DepartureError::Invalid => error(StatusCode::BAD_REQUEST, "invalid_request"),
        DepartureError::ShortGraceUnconfirmed => error(
            StatusCode::CONFLICT,
            "short_grace_needs_holder_confirmation",
        ),
        DepartureError::Storage => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

async fn departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
) -> Response {
    let now = match admin(&state, &headers) {
        Ok((_, now)) => now,
        Err(err) => return err.into_response(),
    };
    if !valid_account_id(&account_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    match load_departure(&state.db_path, &account_id) {
        Ok(departure) => private_response(
            json!({
                "account_id": account_id,
                "departure": departure.map(|d| d.json(now)),
            }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DepartureBody {
    departure_at_unix: i64,
    #[serde(default)]
    grace_days: Option<i64>,
}

async fn put_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
    Json(body): Json<DepartureBody>,
) -> Response {
    let (actor, now) = match admin(&state, &headers) {
        Ok(admin) => admin,
        Err(err) => return err.into_response(),
    };
    if !valid_account_id(&account_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    match set_departure(
        &state.db_path,
        &account_id,
        body.departure_at_unix,
        body.grace_days,
        &actor,
        now,
    ) {
        Ok(departure) => private_response(departure.json(now), StatusCode::OK),
        Err(err) => departure_error(err),
    }
}

async fn delete_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
) -> Response {
    let (actor, now) = match admin(&state, &headers) {
        Ok(admin) => admin,
        Err(err) => return err.into_response(),
    };
    if !valid_account_id(&account_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    match cancel_departure(&state.db_path, &account_id, &actor, now) {
        Ok(cancelled) => private_response(
            json!({ "account_id": account_id, "cancelled": cancelled }),
            StatusCode::OK,
        ),
        Err(err) => departure_error(err),
    }
}

async fn departure_policy(State(state): State<AccountGrantState>, headers: HeaderMap) -> Response {
    if let Err(err) = admin(&state, &headers) {
        return err.into_response();
    }
    match load_default_grace_days(&state.db_path) {
        Ok(days) => private_response(json!({ "default_grace_days": days }), StatusCode::OK),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyBody {
    default_grace_days: i64,
}

async fn set_departure_policy(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    Json(body): Json<PolicyBody>,
) -> Response {
    let (actor, now) = match admin(&state, &headers) {
        Ok(admin) => admin,
        Err(err) => return err.into_response(),
    };
    match set_default_grace_days(&state.db_path, body.default_grace_days, &actor, now) {
        Ok(()) => private_response(
            json!({ "default_grace_days": body.default_grace_days }),
            StatusCode::OK,
        ),
        Err(err) => departure_error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Minimal IMAP server: accepts LOGIN with synchronizing literals.
    async fn fake_imap(user: &'static str, pass: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    write.write_all(b"* OK ready\r\n").await.unwrap();
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let n1: usize = line
                        .trim_end()
                        .trim_end_matches('}')
                        .rsplit('{')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    write.write_all(b"+ go\r\n").await.unwrap();
                    let mut buf = vec![0u8; n1];
                    reader.read_exact(&mut buf).await.unwrap();
                    let got_user = String::from_utf8(buf).unwrap();
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    let n2: usize = line
                        .trim()
                        .trim_end_matches('}')
                        .trim_start_matches('{')
                        .parse()
                        .unwrap();
                    write.write_all(b"+ go\r\n").await.unwrap();
                    let mut buf = vec![0u8; n2];
                    reader.read_exact(&mut buf).await.unwrap();
                    let got_pass = String::from_utf8(buf).unwrap();
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    write
                        .write_all(b"* CAPABILITY IMAP4rev1\r\n")
                        .await
                        .unwrap();
                    if got_user == user && got_pass == pass {
                        write.write_all(b"a1 OK Logged in\r\n").await.unwrap();
                    } else {
                        write
                            .write_all(b"a1 NO [AUTHENTICATIONFAILED] no\r\n")
                            .await
                            .unwrap();
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn imap_login_accepts_only_the_right_credential() {
        let addr = fake_imap("alice@boat", "p\"w {3}\\x").await;
        let verifier = ImapVerifier { addr };
        assert_eq!(verifier.verify("alice@boat", "p\"w {3}\\x").await, Ok(true));
        assert_eq!(verifier.verify("alice@boat", "wrong").await, Ok(false));
        assert_eq!(verifier.verify("bob@boat", "p\"w {3}\\x").await, Ok(false));
        // Rejected locally without contacting the server.
        assert_eq!(verifier.verify("bad name", "x").await, Ok(false));
        assert_eq!(verifier.verify("alice@boat", "").await, Ok(false));
        assert_eq!(verifier.verify("alice@boat", "a\0b").await, Ok(false));
    }

    #[tokio::test]
    async fn unreachable_mail_store_is_unavailable_not_rejected() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let verifier = ImapVerifier { addr };
        assert_eq!(
            verifier.verify("alice", "pw").await,
            Err(VerifyError::Unavailable)
        );
    }

    #[test]
    fn verify_address_must_be_loopback() {
        assert!(parse_imap_verify_addr("127.0.0.1:143").is_ok());
        assert!(parse_imap_verify_addr("[::1]:143").is_ok());
        assert!(parse_imap_verify_addr("192.168.1.2:143").is_err());
        assert!(parse_imap_verify_addr("nonsense").is_err());
    }

    #[test]
    fn server_side_no_is_unavailable_not_rejected() {
        assert!(matches!(
            no_response("a1 NO [UNAVAILABLE] backend down"),
            Err(VerifyError::Unavailable)
        ));
        assert!(matches!(
            no_response("a1 NO [serverbug] oops"),
            Err(VerifyError::Unavailable)
        ));
        assert!(matches!(
            no_response("a1 NO [AUTHENTICATIONFAILED] bad"),
            Ok(false)
        ));
    }

    #[test]
    fn grants_store_load_and_remove() {
        let root = std::env::temp_dir().join(format!("oceanmail-grants-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        store_grant(
            &db,
            "dev-1",
            "alice",
            &[AccountPermission::SentEvidenceRead],
            10,
        )
        .unwrap();
        let grants = load_account_grants(&db, "dev-1", 10).unwrap();
        assert_eq!(grants.len(), 1);
        assert!(load_account_grants(&db, "dev-2", 10).unwrap().is_empty());
        assert!(remove_grant(&db, "dev-1", "alice", 0).unwrap());
        assert!(load_account_grants(&db, "dev-1", 10).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    // ------------------------------------------------------------ purge (#138)

    /// Departure at `PT`, 30 days grace: purge is due at `PURGE_AT`.
    const PT: i64 = 1_800_000_000;
    const PURGE_AT: i64 = PT + 30 * DAY_SECONDS;

    /// alice on dev-1 and dev-2 (dev-3 granted and removed again), bob on
    /// dev-1, alice departs at `PT`.
    fn purge_fixture() -> (PathBuf, PathBuf) {
        let (root, db) = temp_db();
        let perms = [AccountPermission::ContextRead];
        for device in ["dev-1", "dev-2", "dev-3"] {
            store_grant(&db, device, "alice", &perms, PT - 10 * DAY_SECONDS).unwrap();
        }
        assert!(remove_grant(&db, "dev-3", "alice", PT - 9 * DAY_SECONDS).unwrap());
        store_grant(&db, "dev-1", "bob", &perms, PT - 10 * DAY_SECONDS).unwrap();
        set_departure(&db, "alice", PT, None, "admin-device", PT - DAY_SECONDS).unwrap();
        (root, db)
    }

    fn grant_rows(db: &Path, account: &str) -> i64 {
        open(db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_account_grants WHERE account_id = ?1",
                params![account],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Device events that still link a device to `account`.
    fn link_rows(db: &Path, account: &str) -> i64 {
        open(db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_events WHERE device_id IS NOT NULL AND detail = ?1",
                params![account],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn departure_rows(db: &Path) -> i64 {
        open(db)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM account_departures", [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn expected_record(purged_at: i64) -> PurgeRecord {
        PurgeRecord {
            account_id: "alice".into(),
            departure_at_unix: PT,
            grace_days: 30,
            started_at_unix: purged_at,
            purged_at_unix: Some(purged_at),
            grants_removed: 2,
            // Three grants added, one removed.
            device_links_removed: 4,
        }
    }

    #[test]
    fn purge_runs_at_the_end_of_grace_with_an_injected_clock() {
        let (root, db) = purge_fixture();
        // Not before the end of grace, not even one second.
        for now in [PT - 1, PT, PURGE_AT - 1] {
            assert!(run_due_purges(&db, now).unwrap().is_empty());
            assert_eq!(purge_step(&db, "alice", now).unwrap(), None);
        }
        assert_eq!(load_purge_record(&db, "alice").unwrap(), None);
        assert_eq!(grant_rows(&db, "alice"), 2);
        assert_eq!(link_rows(&db, "alice"), 4);

        assert_eq!(
            run_due_purges(&db, PURGE_AT).unwrap(),
            vec![expected_record(PURGE_AT)]
        );
        assert_eq!(grant_rows(&db, "alice"), 0);
        assert_eq!(link_rows(&db, "alice"), 0);
        assert_eq!(departure_rows(&db), 0);
        // Another account on the same Station keeps its grant and links.
        assert_eq!(grant_rows(&db, "bob"), 1);
        assert_eq!(link_rows(&db, "bob"), 1);
        assert_eq!(
            load_account_grants(&db, "dev-1", PURGE_AT).unwrap().len(),
            1
        );
        // The grant events stay, without the account: the device's own
        // history is kept, the link to the account is not.
        let events = event_types(&db);
        assert_eq!(
            events
                .iter()
                .filter(|e| e.starts_with("account_grant_"))
                .count(),
            5
        );
        assert!(events.ends_with(&["account_purge_started".into(), "account_purged".into()]));

        // Idempotent: later runs find nothing to do and change nothing.
        let before = event_types(&db);
        assert!(run_due_purges(&db, PURGE_AT + DAY_SECONDS)
            .unwrap()
            .is_empty());
        assert_eq!(
            purge_account(&db, "alice", PURGE_AT + DAY_SECONDS).unwrap(),
            Some(expected_record(PURGE_AT))
        );
        assert_eq!(
            purge_step(&db, "alice", PURGE_AT + DAY_SECONDS).unwrap(),
            Some(PurgeStep::Done)
        );
        assert_eq!(event_types(&db), before);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn purge_record_holds_no_content() {
        let (root, db) = purge_fixture();
        let record = purge_account(&db, "alice", PURGE_AT).unwrap().unwrap();
        assert_eq!(
            record.json(),
            json!({
                "account_id": "alice",
                "departure_at_unix": PT,
                "grace_days": 30,
                "started_at_unix": PURGE_AT,
                "purged_at_unix": PURGE_AT,
                "items": { "account_grants": 2, "device_account_links": 4 },
                "unsynced_count": "unknown",
            })
        );
        let detail: String = open(&db)
            .unwrap()
            .query_row(
                "SELECT detail FROM device_events WHERE event_type = 'account_purged'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            detail,
            format!(
                "alice departure_at_unix={PT} grace_days=30 account_grants=2 \
                 device_account_links=4 unsynced_count=unknown"
            )
        );
        // The purge row carries only these columns: no message, folder,
        // header or credential column exists to fill.
        let connection = open(&db).unwrap();
        let mut statement = connection
            .prepare("PRAGMA table_info(account_purges)")
            .unwrap();
        let columns: Vec<String> = statement
            .query_map([], |row| row.get(1))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(
            columns,
            [
                "account_id",
                "departure_at_unix",
                "grace_days",
                "short_grace_confirmed",
                "step",
                "started_at_unix",
                "completed_at_unix",
                "grants_removed",
                "device_links_removed",
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A kill (power cut) after each step: the Station restarts, the next
    /// periodic run finishes the purge, and the result matches an
    /// uninterrupted purge.
    #[test]
    fn purge_resumes_after_a_kill_between_any_two_steps() {
        let expected_next = [
            PurgeStep::Grants,
            PurgeStep::DeviceLinks,
            PurgeStep::Finish,
            PurgeStep::Done,
        ];
        for steps_before_kill in 1..=3 {
            let (root, db) = purge_fixture();
            for next in &expected_next[..steps_before_kill] {
                assert_eq!(purge_step(&db, "alice", PURGE_AT).unwrap(), Some(*next));
            }
            // State at the kill.
            let record = load_purge_record(&db, "alice").unwrap().unwrap();
            assert_eq!(record.purged_at_unix, None);
            assert_eq!(
                grant_rows(&db, "alice"),
                if steps_before_kill < 2 { 2 } else { 0 }
            );
            assert_eq!(
                link_rows(&db, "alice"),
                if steps_before_kill < 3 { 4 } else { 0 }
            );
            assert_eq!(departure_rows(&db), 1);
            // Still departed while the purge is half done.
            assert!(load_departure(&db, "alice")
                .unwrap()
                .unwrap()
                .departed(PURGE_AT));
            assert!(load_account_grants(&db, "dev-2", PURGE_AT)
                .unwrap()
                .is_empty());

            // Restart an hour later: the periodic run finishes it.
            let restart = PURGE_AT + 3_600;
            let finished = run_due_purges(&db, restart).unwrap();
            let mut expected = expected_record(restart);
            expected.started_at_unix = PURGE_AT;
            assert_eq!(finished, vec![expected], "kill after {steps_before_kill}");
            assert_eq!(grant_rows(&db, "alice"), 0);
            assert_eq!(link_rows(&db, "alice"), 0);
            assert_eq!(departure_rows(&db), 0);
            assert!(run_due_purges(&db, restart + 1).unwrap().is_empty());
            let purged = event_types(&db)
                .iter()
                .filter(|e| *e == "account_purged")
                .count();
            assert_eq!(purged, 1);
            let _ = std::fs::remove_dir_all(root);
        }
    }

    /// The submission policy (station #140) and the grant path both read the
    /// departure through `load_departure`. After purge the departure row is
    /// gone but the account still reads as departed, so new mail stays
    /// refused and no grant can come back.
    #[test]
    fn a_purged_account_still_reads_as_departed() {
        let (root, db) = purge_fixture();
        let departure = load_departure(&db, "alice").unwrap().unwrap();
        purge_account(&db, "alice", PURGE_AT).unwrap().unwrap();
        assert_eq!(departure_rows(&db), 0);
        assert_eq!(load_departure(&db, "alice").unwrap(), Some(departure));
        for now in [PURGE_AT, PURGE_AT + 365 * DAY_SECONDS] {
            assert!(load_departure(&db, "alice").unwrap().unwrap().departed(now));
            assert_eq!(
                set_departure(&db, "alice", now + DAY_SECONDS, None, "admin", now),
                Err(DepartureError::Passed)
            );
            assert_eq!(
                cancel_departure(&db, "alice", "admin", now),
                Err(DepartureError::Passed)
            );
        }
        // A grant row written behind the API's back still authorizes nothing.
        store_grant(
            &db,
            "dev-9",
            "alice",
            &[AccountPermission::ContextRead],
            PURGE_AT + 10,
        )
        .unwrap();
        assert!(load_account_grants(&db, "dev-9", PURGE_AT + 10)
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn nothing_is_purged_without_a_passed_grace() {
        let (root, db) = temp_db();
        store_grant(
            &db,
            "dev-1",
            "carol",
            &[AccountPermission::ContextRead],
            1_000,
        )
        .unwrap();
        // No departure.
        assert!(run_due_purges(&db, i64::MAX / 2).unwrap().is_empty());
        // A departure cancelled before it passed.
        set_departure(&db, "carol", 2_000, Some(7), "admin", 1_000).unwrap();
        assert!(cancel_departure(&db, "carol", "admin", 1_500).unwrap());
        assert!(run_due_purges(&db, 2_000 + 8 * DAY_SECONDS)
            .unwrap()
            .is_empty());
        assert_eq!(grant_rows(&db, "carol"), 1);
        // Grace 0 days: purge is due at the departure second itself.
        set_departure(&db, "carol", 3_000, Some(7), "admin", 2_000).unwrap();
        assert!(confirm_short_grace(&db, "carol", 2_000).unwrap());
        set_departure(&db, "carol", 3_000, Some(0), "admin", 2_000).unwrap();
        assert!(run_due_purges(&db, 2_999).unwrap().is_empty());
        let finished = run_due_purges(&db, 3_000).unwrap();
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].grants_removed, 1);
        assert!(
            load_departure(&db, "carol")
                .unwrap()
                .unwrap()
                .short_grace_confirmed
        );
        let _ = std::fs::remove_dir_all(root);
    }

    // ------------------------------------------------------------ departure

    use crate::devices::{create_pairing_code, token_message, DeviceRegistry};
    use ed25519_dalek::{Signer, SigningKey};
    use std::sync::atomic::{AtomicI64, Ordering};

    const DAY: i64 = DAY_SECONDS;

    fn temp_db() -> (PathBuf, PathBuf) {
        let root =
            std::env::temp_dir().join(format!("oceanmail-departure-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        (root, db)
    }

    fn event_types(db: &Path) -> Vec<String> {
        let connection = open(db).unwrap();
        crate::devices::initialize_device_schema(&connection).unwrap();
        let mut statement = connection
            .prepare("SELECT event_type FROM device_events ORDER BY event_id")
            .unwrap();
        let rows = statement.query_map([], |row| row.get(0)).unwrap();
        rows.map(Result::unwrap).collect()
    }

    #[test]
    fn departure_set_change_cancel_and_expiry_with_injected_clock() {
        let (root, db) = temp_db();
        let perms = [AccountPermission::ContextRead];
        store_grant(&db, "dev-1", "alice", &perms, 1_000).unwrap();
        store_grant(&db, "dev-1", "bob", &perms, 1_000).unwrap();
        let granted =
            |now: i64| -> Vec<AccountGrant> { load_account_grants(&db, "dev-1", now).unwrap() };
        let alice = AccountGrant::new("alice".into(), perms.to_vec());
        let bob = AccountGrant::new("bob".into(), perms.to_vec());
        assert_eq!(load_departure(&db, "alice").unwrap(), None);

        // Set: default grace, nothing changes before the departure time.
        let set = set_departure(&db, "alice", 5_000, None, "admin", 1_000).unwrap();
        assert_eq!(set.grace_days, DEFAULT_GRACE_DAYS);
        assert_eq!(set.grace_ends_at_unix(), 5_000 + 30 * DAY);
        assert_eq!(load_departure(&db, "alice").unwrap(), Some(set));
        assert_eq!(granted(4_999), vec![alice.clone(), bob.clone()]);

        // Change: later date and an explicit grace; the old time no longer ends anything.
        let changed = set_departure(&db, "alice", 9_000, Some(14), "admin", 2_000).unwrap();
        assert_eq!((changed.departure_at_unix, changed.grace_days), (9_000, 14));
        assert_eq!(granted(5_000), vec![alice.clone(), bob.clone()]);
        // A change that names no grace keeps the account's own.
        let kept = set_departure(&db, "alice", 8_000, None, "admin", 2_500).unwrap();
        assert_eq!((kept.departure_at_unix, kept.grace_days), (8_000, 14));

        // Cancel: the grant keeps authorizing past the cancelled time.
        assert_eq!(cancel_departure(&db, "alice", "admin", 3_000), Ok(true));
        assert_eq!(cancel_departure(&db, "alice", "admin", 3_000), Ok(false));
        assert_eq!(load_departure(&db, "alice").unwrap(), None);
        assert_eq!(granted(8_000), vec![alice.clone(), bob.clone()]);

        // Expiry: at the departure second the account's grants stop, on
        // every device, and only that account's.
        store_grant(&db, "dev-2", "alice", &perms, 3_000).unwrap();
        set_departure(&db, "alice", 6_000, None, "admin", 3_500).unwrap();
        assert_eq!(granted(5_999), vec![alice.clone(), bob.clone()]);
        assert_eq!(granted(6_000), vec![bob.clone()]);
        assert!(load_account_grants(&db, "dev-2", 6_000).unwrap().is_empty());
        // The rows stay for the purge to remove.
        let rows: i64 = open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_account_grants WHERE account_id = 'alice'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, 2);

        // Once passed it can be neither changed nor cancelled.
        assert_eq!(
            set_departure(&db, "alice", 20_000, None, "admin", 6_000),
            Err(DepartureError::Passed)
        );
        assert_eq!(
            cancel_departure(&db, "alice", "admin", 6_000),
            Err(DepartureError::Passed)
        );
        assert_eq!(granted(7_000), vec![bob]);

        assert_eq!(
            event_types(&db)
                .into_iter()
                .filter(|e| e.starts_with("account_departure"))
                .collect::<Vec<_>>(),
            [
                "account_departure_set",
                "account_departure_changed",
                "account_departure_changed",
                "account_departure_cancelled",
                "account_departure_set",
            ]
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn departure_time_and_grace_bounds() {
        let (root, db) = temp_db();
        let now = 1_000_000;
        assert_eq!(
            set_departure(&db, "alice", now - 1, None, "admin", now),
            Err(DepartureError::InPast)
        );
        assert_eq!(
            set_departure(
                &db,
                "alice",
                now + MAX_DEPARTURE_AHEAD_DAYS * DAY + 1,
                None,
                "admin",
                now
            ),
            Err(DepartureError::Invalid)
        );
        assert_eq!(
            set_departure(&db, "alice", i64::MAX, None, "admin", now),
            Err(DepartureError::Invalid)
        );
        for grace in [-1, MAX_GRACE_DAYS + 1] {
            assert_eq!(
                set_departure(&db, "alice", now + 10, Some(grace), "admin", now),
                Err(DepartureError::Invalid)
            );
        }
        // A refused request stores nothing.
        assert_eq!(load_departure(&db, "alice").unwrap(), None);
        // "Now" is accepted: the admin may end access immediately.
        assert!(set_departure(&db, "alice", now, None, "admin", now)
            .unwrap()
            .departed(now));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn station_default_grace_is_configurable_but_not_below_the_floor() {
        let (root, db) = temp_db();
        assert_eq!(load_default_grace_days(&db).unwrap(), 30);
        for days in [MIN_UNCONFIRMED_GRACE_DAYS - 1, 0, -5, MAX_GRACE_DAYS + 1] {
            assert_eq!(
                set_default_grace_days(&db, days, "admin", 10),
                Err(DepartureError::Invalid)
            );
        }
        assert_eq!(load_default_grace_days(&db).unwrap(), 30);
        set_default_grace_days(&db, 45, "admin", 10).unwrap();
        assert_eq!(load_default_grace_days(&db).unwrap(), 45);
        // New departures take the Station default; one already set keeps its grace.
        set_departure(&db, "alice", 500, None, "admin", 20).unwrap();
        set_default_grace_days(&db, 10, "admin", 30).unwrap();
        let bob = set_departure(&db, "bob", 500, None, "admin", 40).unwrap();
        assert_eq!(bob.grace_days, 10);
        assert_eq!(
            load_departure(&db, "alice").unwrap().unwrap().grace_days,
            45
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn grace_below_seven_days_needs_the_holders_confirmation() {
        let (root, db) = temp_db();
        // Nothing to confirm before a departure exists.
        assert!(!confirm_short_grace(&db, "alice", 10).unwrap());
        assert_eq!(
            set_departure(&db, "alice", 5_000, Some(6), "admin", 10),
            Err(DepartureError::ShortGraceUnconfirmed)
        );
        assert_eq!(load_departure(&db, "alice").unwrap(), None);
        // The floor itself needs no confirmation.
        let set = set_departure(&db, "alice", 5_000, Some(7), "admin", 10).unwrap();
        assert!(!set.short_grace_confirmed);
        assert_eq!(
            set_departure(&db, "alice", 5_000, Some(3), "admin", 20),
            Err(DepartureError::ShortGraceUnconfirmed)
        );
        assert_eq!(load_departure(&db, "alice").unwrap().unwrap().grace_days, 7);

        assert!(confirm_short_grace(&db, "alice", 30).unwrap());
        let short = set_departure(&db, "alice", 5_000, Some(3), "admin", 40).unwrap();
        assert!(short.short_grace_confirmed);
        assert_eq!(short.grace_days, 3);
        assert_eq!(load_departure(&db, "alice").unwrap(), Some(short));
        // One account's confirmation is not another's.
        set_departure(&db, "bob", 5_000, None, "admin", 40).unwrap();
        assert_eq!(
            set_departure(&db, "bob", 5_000, Some(3), "admin", 40),
            Err(DepartureError::ShortGraceUnconfirmed)
        );

        // Cancelling drops the confirmation with the departure.
        assert_eq!(cancel_departure(&db, "alice", "admin", 50), Ok(true));
        assert_eq!(
            set_departure(&db, "alice", 5_000, Some(3), "admin", 60),
            Err(DepartureError::ShortGraceUnconfirmed)
        );
        // No confirming after the departure has passed.
        set_departure(&db, "alice", 5_000, None, "admin", 60).unwrap();
        assert!(!confirm_short_grace(&db, "alice", 5_000).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    struct Lab {
        root: PathBuf,
        db: PathBuf,
        registry: DeviceRegistry,
        state: AccountGrantState,
        clock: Arc<AtomicI64>,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn lab(verifier: Option<ImapVerifier>, now: i64) -> Lab {
        let (root, db) = temp_db();
        let registry = DeviceRegistry::new(db.clone(), "station-a".into()).unwrap();
        let auth = LabAuth::from_runtime_file("station-a".into(), None)
            .unwrap()
            .with_devices(registry.clone());
        let clock = Arc::new(AtomicI64::new(now));
        let mut state = AccountGrantState::new(auth, db.clone(), verifier);
        let shared = clock.clone();
        state.clock = Arc::new(move || shared.load(Ordering::SeqCst));
        Lab {
            root,
            db,
            registry,
            state,
            clock,
        }
    }

    impl Lab {
        fn now(&self) -> i64 {
            self.clock.load(Ordering::SeqCst)
        }

        /// Pair a device with these Station permissions; returns its id and key.
        fn pair(&self, seed: u8, permissions: &[StationPermission]) -> (String, SigningKey) {
            let key = SigningKey::from_bytes(&[seed; 32]);
            let code = create_pairing_code(&self.db, permissions, "test", self.now()).unwrap();
            let public: String = key
                .verifying_key()
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let device = self
                .registry
                .pair(None, &code.code, &public, "test device", self.now())
                .unwrap();
            (device.device_id, key)
        }

        fn login(&self, device_id: &str, key: &SigningKey) -> HeaderMap {
            let (challenge, _) = self.registry.challenge(device_id, self.now()).unwrap();
            let signature = key.sign(&token_message("station-a", device_id, &challenge));
            let (token, _) = self
                .registry
                .issue_token(device_id, &challenge, &signature.to_bytes(), self.now())
                .unwrap();
            let token: String = token.iter().map(|b| format!("{b:02x}")).collect();
            let mut headers = HeaderMap::new();
            headers.insert(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            headers
        }
    }

    async fn body(response: Response) -> (StatusCode, serde_json::Value) {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn put_dep(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        at: i64,
        grace: Option<i64>,
    ) -> (StatusCode, serde_json::Value) {
        body(
            put_departure(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.to_string()),
                Json(DepartureBody {
                    departure_at_unix: at,
                    grace_days: grace,
                }),
            )
            .await,
        )
        .await
    }

    /// After purge a device asking about the account gets exactly the answer
    /// it gets for an account this Station never had: no grant listed, the
    /// account denied on the request path, nothing to remove.
    #[tokio::test]
    async fn after_purge_devices_get_the_unknown_account_denial() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(5, &[]);
        let crew = lab.login(&crew_id, &crew_key);
        let add = |headers: HeaderMap| {
            add_own(
                State(lab.state.clone()),
                headers,
                Json(AddBody {
                    account: "alice".into(),
                    password: "pw".into(),
                    permissions: None,
                }),
            )
        };
        assert_eq!(add(crew.clone()).await.status(), StatusCode::CREATED);
        set_departure(&lab.db, "alice", 2_000, Some(7), "admin", 1_000).unwrap();
        let purge_at = 2_000 + 7 * DAY;
        assert_eq!(run_due_purges(&lab.db, purge_at).unwrap().len(), 1);
        lab.clock.store(purge_at, Ordering::SeqCst);
        let crew = lab.login(&crew_id, &crew_key);

        let denial = |account: &str| {
            lab.state
                .auth
                .authenticate(&crew, purge_at)
                .unwrap()
                .require_account(account, AccountPermission::ContextRead)
        };
        assert_eq!(denial("alice"), Err(AuthError::Forbidden));
        assert_eq!(denial("alice"), denial("never-here"));
        let (status, own) = body(list_own(State(lab.state.clone()), crew.clone()).await).await;
        assert_eq!(
            (status, own),
            (StatusCode::OK, json!({ "account_grants": [] }))
        );
        for account in ["alice", "never-here"] {
            let (status, removed) = body(
                remove_own(
                    State(lab.state.clone()),
                    crew.clone(),
                    ApiPath(account.to_string()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(removed["removed"], false);
        }
        // The holder, with their own credential, sees no device left.
        let (status, devices) = body(
            holder_list(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath("alice".into()),
                Json(HolderBody {
                    password: "pw".into(),
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(devices["devices"], json!([]));
        // The holder's credential still cannot bring the account back here.
        let (status, refused) = body(add(crew.clone()).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "account_departed");
    }

    #[tokio::test]
    async fn only_station_admin_reaches_the_departure_routes() {
        let lab = lab(None, 1_000);
        let (crew_id, crew_key) = lab.pair(1, &[StationPermission::StationStatusRead]);
        let crew = lab.login(&crew_id, &crew_key);
        // A grant for the account is not admin authority over its departure.
        store_grant(
            &lab.db,
            &crew_id,
            "alice",
            &[AccountPermission::ContextRead],
            1_000,
        )
        .unwrap();
        for (headers, expected) in [
            (HeaderMap::new(), StatusCode::UNAUTHORIZED),
            (crew, StatusCode::FORBIDDEN),
        ] {
            let state = || State(lab.state.clone());
            let account = || ApiPath("alice".to_string());
            assert_eq!(
                put_dep(&lab, &headers, "alice", 2_000, None).await.0,
                expected
            );
            let responses = [
                departure(state(), headers.clone(), account()).await,
                delete_departure(state(), headers.clone(), account()).await,
                departure_policy(state(), headers.clone()).await,
                set_departure_policy(
                    state(),
                    headers.clone(),
                    Json(PolicyBody {
                        default_grace_days: 60,
                    }),
                )
                .await,
            ];
            for response in responses {
                assert_eq!(response.status(), expected);
            }
        }
        assert_eq!(load_departure(&lab.db, "alice").unwrap(), None);
        assert_eq!(load_default_grace_days(&lab.db).unwrap(), 30);
    }

    #[tokio::test]
    async fn admin_sets_changes_and_cancels_a_departure_over_http() {
        let lab = lab(None, 1_000);
        let (admin_id, admin_key) = lab.pair(2, &[StationPermission::StationAdmin]);
        let admin = lab.login(&admin_id, &admin_key);
        let state = || State(lab.state.clone());
        let account = || ApiPath("alice".to_string());

        let (status, got) = body(departure(state(), admin.clone(), account()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got, json!({ "account_id": "alice", "departure": null }));

        let (status, set) = put_dep(&lab, &admin, "alice", 3_000, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            set,
            json!({
                "account_id": "alice", "departure_at_unix": 3_000, "grace_days": 30,
                "grace_ends_at_unix": 3_000 + 30 * DAY, "short_grace_confirmed": false,
                "departed": false,
            })
        );
        let (_, got) = body(departure(state(), admin.clone(), account()).await).await;
        assert_eq!(got["departure"], set);

        // Change, with the refusals an admin can meet.
        let (status, changed) = put_dep(&lab, &admin, "alice", 4_000, Some(10)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(changed["departure_at_unix"], 4_000);
        assert_eq!(changed["grace_days"], 10);
        let (status, refused) = put_dep(&lab, &admin, "alice", 4_000, Some(2)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "short_grace_needs_holder_confirmation");
        let (status, refused) = put_dep(&lab, &admin, "alice", 999, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(refused["error"], "departure_in_past");
        let (status, _) = put_dep(&lab, &admin, "not an account", 4_000, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // The audit event names the acting admin device, not the account's content.
        let actor: String = open(&lab.db)
            .unwrap()
            .query_row(
                "SELECT actor FROM device_events WHERE event_type = 'account_departure_set'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(actor.contains(&admin_id), "{actor}");

        // Station default grace.
        let (status, policy) = body(
            set_departure_policy(
                state(),
                admin.clone(),
                Json(PolicyBody {
                    default_grace_days: 60,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, policy),
            (StatusCode::OK, json!({ "default_grace_days": 60 }))
        );
        let (_, policy) = body(departure_policy(state(), admin.clone()).await).await;
        assert_eq!(policy, json!({ "default_grace_days": 60 }));
        let response = set_departure_policy(
            state(),
            admin.clone(),
            Json(PolicyBody {
                default_grace_days: 6,
            }),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // Cancel, then cancel again.
        let (status, cancelled) =
            body(delete_departure(state(), admin.clone(), account()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            cancelled,
            json!({ "account_id": "alice", "cancelled": true })
        );
        let (_, cancelled) = body(delete_departure(state(), admin.clone(), account()).await).await;
        assert_eq!(cancelled["cancelled"], false);

        // After the departure time: shown as departed, fixed.
        put_dep(&lab, &admin, "alice", 5_000, None).await;
        lab.clock.store(5_000, Ordering::SeqCst);
        let admin = lab.login(&admin_id, &admin_key);
        let (_, got) = body(departure(state(), admin.clone(), account()).await).await;
        assert_eq!(got["departure"]["departed"], true);
        let (status, refused) = put_dep(&lab, &admin, "alice", 9_000, None).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "departure_passed");
        let (status, refused) =
            body(delete_departure(state(), admin.clone(), account()).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "departure_passed");
    }

    /// The path every authenticated route takes: token -> device row ->
    /// grants, at the request's own time.
    #[tokio::test]
    async fn a_departed_accounts_grants_stop_authorizing_requests() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (admin_id, admin_key) = lab.pair(3, &[StationPermission::StationAdmin]);
        let (crew_id, crew_key) = lab.pair(4, &[]);
        let crew = lab.login(&crew_id, &crew_key);
        let add = |headers: HeaderMap| {
            add_own(
                State(lab.state.clone()),
                headers,
                Json(AddBody {
                    account: "alice".into(),
                    password: "pw".into(),
                    permissions: None,
                }),
            )
        };
        assert_eq!(add(crew.clone()).await.status(), StatusCode::CREATED);
        let allowed = |headers: &HeaderMap, now: i64| {
            lab.state
                .auth
                .authenticate(headers, now)
                .unwrap()
                .require_account("alice", AccountPermission::ContextRead)
                .is_ok()
        };
        assert!(allowed(&crew, 1_000));

        let admin = lab.login(&admin_id, &admin_key);
        // Setting a departure gives the admin nothing on the account.
        assert_eq!(
            put_dep(&lab, &admin, "alice", 2_000, None).await.0,
            StatusCode::OK
        );
        assert!(!allowed(&admin, 1_000));
        // The same token, one second either side of the departure time.
        assert!(allowed(&crew, 1_999));
        assert!(!allowed(&crew, 2_000));

        lab.clock.store(2_000, Ordering::SeqCst);
        let (status, own) = body(list_own(State(lab.state.clone()), crew.clone()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(own, json!({ "account_grants": [] }));
        // The holder's credential no longer makes a working grant here.
        let (status, refused) = body(add(crew.clone()).await).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "account_departed");
        assert!(!allowed(&crew, 2_000));
    }

    /// Against a real Dovecot: `OCEANMAIL_TEST_IMAP_ADDR=127.0.0.1:143
    /// OCEANMAIL_TEST_IMAP_USER=.. OCEANMAIL_TEST_IMAP_PASS=.. cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn real_imap_server_login() {
        let addr = std::env::var("OCEANMAIL_TEST_IMAP_ADDR").unwrap();
        let user = std::env::var("OCEANMAIL_TEST_IMAP_USER").unwrap();
        let pass = std::env::var("OCEANMAIL_TEST_IMAP_PASS").unwrap();
        let verifier = parse_imap_verify_addr(&addr).unwrap();
        assert_eq!(verifier.verify(&user, &pass).await, Ok(true));
        assert_eq!(verifier.verify(&user, "definitely-wrong").await, Ok(false));
        assert_eq!(verifier.verify("nobody-here", &pass).await, Ok(false));
    }
}
