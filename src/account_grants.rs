//! ADR-013 §4: account grants for paired devices.
//!
//! A device gets access to a mail account only when that account's own mail
//! credential is presented once, by the device itself, over TLS or loopback.
//! The Station checks the credential with an IMAP LOGIN against its own mail
//! store (Dovecot on loopback) and never stores it. Captain/Admin authority
//! never creates a grant.
//!
//! ADR-015 §5: a `station_admin` principal sets, changes or cancels an
//! account's departure date on this Station, and so can the account holder
//! with the account's own grant and mail credential (station #137), who
//! alone can agree to a grace under 7 days. At the departure time the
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
    collections::BTreeSet,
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

/// ADR-015 §5: grace between departure and purge. Owner answer 1 set 30
/// days; owner ruling Q75 (2026-12-22, station #725) set 7: the Station
/// holds the mail it has for 7 days, so the leave can be reversed.
pub const DEFAULT_GRACE_DAYS: i64 = 7;

/// What `POST /api/v1/devices/self/accounts` grants when the request names
/// no `permissions`. The account holder has just proved the account's own
/// credential, so the default covers what the holder does with their own
/// account from a device: its details, its sent-message evidence, and the
/// approve-before-transit API (`docs/DELIVERY_APPROVAL_API.md`), which uses
/// the retrieval-plan permissions (#316). A device that asks for less gets
/// less.
pub const DEFAULT_ACCOUNT_PERMISSIONS: [AccountPermission; 4] = [
    AccountPermission::ContextRead,
    AccountPermission::SentEvidenceRead,
    AccountPermission::RetrievalPlanRead,
    AccountPermission::RetrievalPlanWrite,
];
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
         );",
    )?;
    initialize_purge_schema(connection)
}

/// Mail login names: letters, digits and `. _ + @ -`, 1 to 128 characters.
pub fn valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+@-".contains(&c))
}

/// An account id as the Station stores and compares it: ASCII lowercase, as
/// Dovecot normalizes login names and [`recipient_account`] reads addresses.
/// Every route that takes an account name takes it as this type, so one
/// account has one spelling in every table. Syntax is checked separately
/// ([`valid_account_id`]), after authorization.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountId(pub String);

impl From<&str> for AccountId {
    fn from(value: &str) -> Self {
        Self(value.to_ascii_lowercase())
    }
}

impl<'de> Deserialize<'de> for AccountId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|value| Self::from(value.as_str()))
    }
}

/// Tables of the Station database whose `account_id` names an account and
/// is part of a unique key: this module's, the sender grants
/// (`sending_grants`) and the delivery-approval settings and items
/// (`delivery_approval::store`). A row already in [`AccountId`]'s spelling
/// wins over one in another case.
const ACCOUNT_ID_TABLES: [&str; 7] = [
    "device_account_grants",
    "account_departures",
    "account_purges",
    "account_sender_grants",
    "delivery_approval_items",
    "delivery_approval_rules",
    "delivery_approval_address_book",
];

/// Evidence tables with an `account_id` and no unique key on it: every row
/// is kept and only respelled (Codex and Adama on #894).
const ACCOUNT_ID_EVIDENCE_TABLES: [&str; 3] = [
    "observed_submission_accounts",
    "delivery_approval_evidence",
    "delivery_approval_policy_evidence",
];

/// Bring rows stored before [`AccountId`] to its spelling, in every table of
/// the Station database that names an account: [`ACCOUNT_ID_TABLES`] and
/// [`ACCOUNT_ID_EVIDENCE_TABLES`]. Where a row in that spelling exists
/// already, it stays and the other one goes; an evidence row is never
/// dropped. A table not created yet is skipped. Each table is only read,
/// with no write lock taken, unless it has such a row (Adama on #894).
/// Every module that opens the database to write runs it.
pub(crate) fn normalize_account_ids(connection: &mut Connection) -> rusqlite::Result<()> {
    for (table, keyed) in ACCOUNT_ID_EVIDENCE_TABLES
        .iter()
        .map(|t| (t, false))
        .chain(ACCOUNT_ID_TABLES.iter().map(|t| (t, true)))
    {
        if !table_exists(connection, table)? {
            continue;
        }
        let found: bool = connection.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE account_id <> lower(account_id))"),
            [],
            |row| row.get(0),
        )?;
        if !found {
            continue;
        }
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // `OR IGNORE` and the `DELETE`: in a keyed table the row already in
        // lowercase wins. An evidence table has no such key, so every row
        // is respelled and none is deleted.
        transaction.execute(
            &format!(
                "UPDATE OR IGNORE {table} SET account_id = lower(account_id)\n\
                 WHERE account_id <> lower(account_id)"
            ),
            [],
        )?;
        if keyed {
            transaction.execute(
                &format!("DELETE FROM {table} WHERE account_id <> lower(account_id)"),
                [],
            )?;
        }
        transaction.commit()?;
    }
    Ok(())
}

fn table_exists(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [table],
        |row| row.get(0),
    )
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let mut connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_account_grant_schema(&connection)?;
    normalize_account_ids(&mut connection)?;
    Ok(connection)
}

/// The grants that authorize a request at `now`. A grant for an account
/// whose departure time has passed (ADR-015 §5) authorizes nothing, although
/// its row stays until purge. Read on every request, like revocation.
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

pub(crate) fn store_grant(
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
    /// Restore: the departure time has not passed; cancel it instead.
    NotPassed,
    /// Restore: the grace has ended, so the purge is due or done.
    PurgeDue,
    Storage,
}

impl From<rusqlite::Error> for DepartureError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

pub(crate) fn read_departure(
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

// ------------------------------------------------- new mail after departure

/// Owner ruling Q75 (station #725, ADR-015): the account on this Station
/// that a recipient address names, if any. An account is a mail login
/// (Dovecot's passdb), and its addresses are `login@DOMAIN` and
/// `login+tag@DOMAIN` (`oceanmail-station-setup`'s sender-login map), so
/// the login is the local part up to the first `+`, lowercased as Postfix's
/// local delivery does. Only a domain in `local_domains` (lowercase) names
/// an account here; a recipient in any other domain is relay traffic for
/// another Station and names none. A bare local part names one: Postfix
/// delivers it locally.
pub fn recipient_account(rcpt: &str, local_domains: &BTreeSet<String>) -> Option<String> {
    let local = match rcpt.rsplit_once('@') {
        Some((local, domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            if !local_domains.contains(&domain) {
                return None;
            }
            local
        }
        None => rcpt,
    };
    let login = local
        .split_once('+')
        .map_or(local, |(login, _)| login)
        .to_ascii_lowercase();
    (valid_account_id(&login) && !login.contains('@')).then_some(login)
}

/// Owner ruling Q75 (station #725): the accounts among `accounts` whose
/// departure time is at or before `now`, so no new mail is taken aboard for
/// them until a restore removes the departure. Read only: no write
/// transaction per item or per recipient. A database without the departure
/// table has had no departure. Any other failure is an error, and the
/// caller neither delivers to nor drops a recipient it could not check.
/// Account ids compare without case, as logins do.
pub fn departed_among(
    db: &Path,
    accounts: &BTreeSet<String>,
    now: i64,
) -> rusqlite::Result<BTreeSet<String>> {
    let connection = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    let has_table: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master\n\
             WHERE type = 'table' AND name = 'account_departures')",
        [],
        |row| row.get(0),
    )?;
    let mut departed = BTreeSet::new();
    if !has_table {
        return Ok(departed);
    }
    let mut statement = connection.prepare(
        "SELECT 1 FROM account_departures\n\
         WHERE account_id = ?1 COLLATE NOCASE AND departure_at_unix <= ?2",
    )?;
    for account in accounts {
        if statement.exists(params![account, now])? {
            departed.insert(account.clone());
        }
    }
    Ok(departed)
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
    write_departure(
        db,
        account_id,
        departure_at_unix,
        grace_days,
        actor,
        now,
        false,
    )
}

/// As [`set_departure`], by the account holder (station #137, ADR-015 §5
/// "The user can also set their own"). A grace below
/// [`MIN_UNCONFIRMED_GRACE_DAYS`] that the holder asks for is the holder's
/// own confirmation: it is recorded with the departure, in the same
/// transaction, as [`confirm_short_grace`] would.
pub fn set_own_departure(
    db: &Path,
    account_id: &str,
    departure_at_unix: i64,
    grace_days: Option<i64>,
    actor: &str,
    now: i64,
) -> Result<Departure, DepartureError> {
    write_departure(
        db,
        account_id,
        departure_at_unix,
        grace_days,
        actor,
        now,
        true,
    )
}

fn write_departure(
    db: &Path,
    account_id: &str,
    departure_at_unix: i64,
    grace_days: Option<i64>,
    actor: &str,
    now: i64,
    holder: bool,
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
    let mut confirmed = existing.as_ref().is_some_and(|d| d.short_grace_confirmed);
    let holder_confirms = holder && grace_days < MIN_UNCONFIRMED_GRACE_DAYS && !confirmed;
    if grace_days < MIN_UNCONFIRMED_GRACE_DAYS && !confirmed && !holder_confirms {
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
    if holder_confirms {
        transaction.execute(
            "UPDATE account_departures SET short_grace_confirmed_at_unix = ?2\n\
             WHERE account_id = ?1",
            params![account_id, now],
        )?;
        log_departure_event(
            &transaction,
            now,
            "account_short_grace_confirmed",
            actor,
            account_id,
        )?;
        confirmed = true;
    }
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

/// Record that the account holder agreed to a grace below the floor for the
/// departure currently set. The caller must already have authenticated the
/// holder (`POST /api/v1/devices/self/accounts/{account}/departure/confirm-short-grace`,
/// station #137). Ok(false): no departure is set, or it has passed.
/// Cancelling the departure drops the confirmation with it.
pub fn confirm_short_grace(db: &Path, account_id: &str, now: i64) -> rusqlite::Result<bool> {
    confirm_short_grace_as(db, account_id, "account_holder", now)
}

fn confirm_short_grace_as(
    db: &Path,
    account_id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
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
            actor,
            account_id,
        )?;
    }
    transaction.commit()?;
    Ok(confirmed)
}

// ---------------------------------------------------------------- purge

/// Where a purge stands. Each stage is committed on its own, so a purge
/// that stops between stages (power cut, kill) resumes at the next one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeStage {
    /// The purge record exists; the grants are still there.
    Started,
    /// The account's grants (its device-to-account links) are gone.
    GrantsRemoved,
    /// The record has its purge time. The departure row stays as the
    /// account's tombstone.
    Purged,
}

impl PurgeStage {
    fn as_str(self) -> &'static str {
        match self {
            PurgeStage::Started => "started",
            PurgeStage::GrantsRemoved => "grants_removed",
            PurgeStage::Purged => "purged",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "started" => Some(PurgeStage::Started),
            "grants_removed" => Some(PurgeStage::GrantsRemoved),
            "purged" => Some(PurgeStage::Purged),
            _ => None,
        }
    }
}

/// ADR-015 §5 purge record: one non-content row per purged departure.
/// It says what was removed here, not that any mail was delivered.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgeRecord {
    pub account_id: String,
    pub departure_at_unix: i64,
    pub grace_days: i64,
    pub started_at_unix: i64,
    pub purged_at_unix: Option<i64>,
    pub stage: PurgeStage,
    /// Device-to-account grants removed by this purge.
    pub grants_removed: i64,
}

fn initialize_purge_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS account_purges (\n\
             account_id TEXT NOT NULL,\n\
             departure_at_unix INTEGER NOT NULL,\n\
             grace_days INTEGER NOT NULL,\n\
             started_at_unix INTEGER NOT NULL,\n\
             purged_at_unix INTEGER,\n\
             stage TEXT NOT NULL,\n\
             grants_removed INTEGER NOT NULL DEFAULT 0,\n\
             PRIMARY KEY (account_id, departure_at_unix)\n\
         );",
    )
}

fn read_purge(
    connection: &Connection,
    account_id: &str,
    departure_at_unix: i64,
) -> rusqlite::Result<Option<PurgeRecord>> {
    connection
        .query_row(
            "SELECT account_id, departure_at_unix, grace_days, started_at_unix,\n\
                    purged_at_unix, stage, grants_removed\n\
             FROM account_purges WHERE account_id = ?1 AND departure_at_unix = ?2",
            params![account_id, departure_at_unix],
            purge_row,
        )
        .optional()
}

fn purge_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PurgeRecord> {
    let stage: String = row.get(5)?;
    // An unknown stage fails the read, so the purge stops and says so
    // rather than guess where it stood.
    let stage = PurgeStage::parse(&stage).ok_or_else(|| {
        rusqlite::Error::FromSqlConversionFailure(
            5,
            rusqlite::types::Type::Text,
            format!("unknown purge stage {stage:?}").into(),
        )
    })?;
    Ok(PurgeRecord {
        account_id: row.get(0)?,
        departure_at_unix: row.get(1)?,
        grace_days: row.get(2)?,
        started_at_unix: row.get(3)?,
        purged_at_unix: row.get(4)?,
        stage,
        grants_removed: row.get(6)?,
    })
}

/// Every purge record for `account_id`, oldest departure first.
pub fn load_purge_records(db: &Path, account_id: &str) -> rusqlite::Result<Vec<PurgeRecord>> {
    let connection = open(db)?;
    let mut statement = connection.prepare(
        "SELECT account_id, departure_at_unix, grace_days, started_at_unix,\n\
                purged_at_unix, stage, grants_removed\n\
         FROM account_purges WHERE account_id = ?1 ORDER BY departure_at_unix",
    )?;
    let rows = statement.query_map(params![account_id], purge_row)?;
    rows.collect()
}

/// Departures whose grace has ended at `now` and whose purge has not
/// finished. A purge cut short is found here again.
fn due_purges(connection: &Connection, now: i64) -> rusqlite::Result<Vec<Departure>> {
    let mut statement = connection.prepare(
        "SELECT d.account_id, d.departure_at_unix, d.grace_days, d.short_grace_confirmed_at_unix\n\
         FROM account_departures d WHERE NOT EXISTS (\n\
             SELECT 1 FROM account_purges p WHERE p.account_id = d.account_id\n\
             AND p.departure_at_unix = d.departure_at_unix AND p.stage = 'purged')\n\
         ORDER BY d.account_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(Departure {
            account_id: row.get(0)?,
            departure_at_unix: row.get(1)?,
            grace_days: row.get(2)?,
            short_grace_confirmed: row.get::<_, Option<i64>>(3)?.is_some(),
        })
    })?;
    let mut due = Vec::new();
    for row in rows {
        let departure = row?;
        if departure.grace_ends_at_unix() <= now {
            due.push(departure);
        }
    }
    Ok(due)
}

/// Do the next stage of `account_id`'s purge, in one transaction, and
/// return the stage reached. None: no departure whose grace has ended.
/// Calling it again after [`PurgeStage::Purged`] answers None and changes
/// nothing.
pub fn advance_purge(
    db: &Path,
    account_id: &str,
    now: i64,
) -> rusqlite::Result<Option<PurgeStage>> {
    let mut connection = open(db)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(departure) = read_departure(&transaction, account_id)? else {
        return Ok(None);
    };
    if departure.grace_ends_at_unix() > now {
        return Ok(None);
    }
    let at = departure.departure_at_unix;
    let next = match read_purge(&transaction, account_id, at)? {
        None => {
            transaction.execute(
                "INSERT INTO account_purges(account_id, departure_at_unix, grace_days,\n\
                     started_at_unix, stage)\n\
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    account_id,
                    at,
                    departure.grace_days,
                    now,
                    PurgeStage::Started.as_str()
                ],
            )?;
            log_departure_event(
                &transaction,
                now,
                "account_purge_started",
                "purge",
                &format!("{account_id} departure_at_unix={at}"),
            )?;
            PurgeStage::Started
        }
        Some(record) if record.stage == PurgeStage::Purged => return Ok(None),
        Some(record) if record.stage == PurgeStage::Started => {
            let removed = remove_account_grants(&transaction, account_id, now)?;
            transaction.execute(
                "UPDATE account_purges SET stage = ?3, grants_removed = grants_removed + ?4\n\
                 WHERE account_id = ?1 AND departure_at_unix = ?2",
                params![account_id, at, PurgeStage::GrantsRemoved.as_str(), removed],
            )?;
            PurgeStage::GrantsRemoved
        }
        Some(record) => {
            // A grant added since the previous stage goes too.
            let removed = remove_account_grants(&transaction, account_id, now)?;
            let grants_removed = record.grants_removed + removed;
            transaction.execute(
                "UPDATE account_purges SET stage = ?3, grants_removed = ?4, purged_at_unix = ?5\n\
                 WHERE account_id = ?1 AND departure_at_unix = ?2",
                params![
                    account_id,
                    at,
                    PurgeStage::Purged.as_str(),
                    grants_removed,
                    now
                ],
            )?;
            // The departure row stays: it is what keeps the account's
            // submissions refused (`submission::decide`) and a new grant
            // answering `account_departed`, since the account's mail
            // credential outlives this slice of the purge.
            log_departure_event(
                &transaction,
                now,
                "account_purged",
                "purge",
                &format!(
                    "{account_id} departure_at_unix={at} grace_days={} purged_at_unix={now} grants_removed={grants_removed}",
                    departure.grace_days
                ),
            )?;
            PurgeStage::Purged
        }
    };
    transaction.commit()?;
    Ok(Some(next))
}

/// Remove every grant of `account_id`, one `account_grant_removed` event per
/// device with the actor `purge`. Returns how many were removed.
fn remove_account_grants(
    connection: &Connection,
    account_id: &str,
    now: i64,
) -> rusqlite::Result<i64> {
    let devices: Vec<String> = {
        let mut statement = connection.prepare(
            "SELECT device_id FROM device_account_grants WHERE account_id = ?1 ORDER BY device_id",
        )?;
        let rows = statement.query_map(params![account_id], |row| row.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    connection.execute(
        "DELETE FROM device_account_grants WHERE account_id = ?1",
        params![account_id],
    )?;
    for device_id in &devices {
        log_grant_event(
            connection,
            device_id,
            account_id,
            now,
            "account_grant_removed",
            "purge",
        )?;
    }
    Ok(devices.len() as i64)
}

/// Run every purge that is due at `now` to its end, and return the records
/// of the purges finished by this call. One account's failure does not stop
/// the others; the first error is returned after all were tried.
pub fn run_due_purges(db: &Path, now: i64) -> rusqlite::Result<Vec<PurgeRecord>> {
    let due = {
        let connection = open(db)?;
        due_purges(&connection, now)?
    };
    let mut finished = Vec::new();
    let mut first_error = None;
    for departure in due {
        let account_id = departure.account_id.as_str();
        let result = (|| {
            while let Some(stage) = advance_purge(db, account_id, now)? {
                if stage == PurgeStage::Purged {
                    return Ok(true);
                }
            }
            Ok(false)
        })();
        match result {
            Ok(true) => {
                let connection = open(db)?;
                if let Some(record) =
                    read_purge(&connection, account_id, departure.departure_at_unix)?
                {
                    finished.push(record);
                }
            }
            Ok(false) => {}
            Err(err) => {
                first_error.get_or_insert(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(finished),
    }
}

// ------------------------------------------------------- pre-purge warning

/// How far ahead of an account's purge it is listed (ADR-015 owner answer
/// 2: warn from 7 days before purge).
pub const PURGE_WARNING_DAYS: i64 = 7;

/// An account whose purge is due within [`PURGE_WARNING_DAYS`] (station
/// #139). The purge is due when its grace ends; a purge that is already
/// due but has not finished yet stays listed until it has. A finished purge
/// keeps its departure row (#551) but is no longer listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgeWarning {
    pub departure: Departure,
}

impl PurgeWarning {
    fn json(&self, now: i64) -> serde_json::Value {
        let d = &self.departure;
        json!({
            "account_id": d.account_id,
            "departure_at_unix": d.departure_at_unix,
            "grace_days": d.grace_days,
            "purge_at_unix": d.grace_ends_at_unix(),
            "departed": d.departed(now),
            // No sync model yet: the Station cannot tell what a device has
            // not synced, so the count is unknown, never 0 (station #139).
            "unsynced_items": "unknown",
        })
    }
}

/// Accounts whose purge is due by `now` + [`PURGE_WARNING_DAYS`], soonest
/// purge first. With `device_id`, only accounts that device holds a grant
/// row for, departed or not: a departed account's grants authorize nothing,
/// but they are how a device knows the account was its own.
pub fn purge_warnings(
    db: &Path,
    device_id: Option<&str>,
    now: i64,
) -> rusqlite::Result<Vec<PurgeWarning>> {
    let connection = open(db)?;
    initialize_purge_schema(&connection)?;
    let mut statement = connection.prepare(
        "SELECT d.account_id, d.departure_at_unix, d.grace_days,\n\
                d.short_grace_confirmed_at_unix\n\
         FROM account_departures d\n\
         WHERE NOT EXISTS (\n\
             SELECT 1 FROM account_purges p WHERE p.account_id = d.account_id\n\
             AND p.departure_at_unix = d.departure_at_unix AND p.stage = 'purged')\n\
         AND (?1 IS NULL OR EXISTS (\n\
             SELECT 1 FROM device_account_grants g\n\
             WHERE g.account_id = d.account_id AND g.device_id = ?1))",
    )?;
    let rows = statement.query_map(params![device_id], |row| {
        Ok(Departure {
            account_id: row.get(0)?,
            departure_at_unix: row.get(1)?,
            grace_days: row.get(2)?,
            short_grace_confirmed: row.get::<_, Option<i64>>(3)?.is_some(),
        })
    })?;
    let horizon = now.saturating_add(PURGE_WARNING_DAYS * DAY_SECONDS);
    let mut warnings = Vec::new();
    for row in rows {
        let departure = row?;
        if departure.grace_ends_at_unix() <= horizon {
            warnings.push(PurgeWarning { departure });
        }
    }
    warnings.sort_by(|a, b| {
        (a.departure.grace_ends_at_unix(), &a.departure.account_id)
            .cmp(&(b.departure.grace_ends_at_unix(), &b.departure.account_id))
    });
    Ok(warnings)
}

/// Station #173 (owner answer Q21, 2026-12-09): give a departed account its
/// access back before purge. The departure is removed, so the account's
/// grants, which stay until purge, authorize again; nothing else changes.
/// Ok(false): no departure is set. Refused while the departure has not
/// passed (cancel it instead) and once the grace has ended.
pub fn restore_departure(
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
    if !existing.departed(now) {
        return Err(DepartureError::NotPassed);
    }
    // A purge that has started (its record exists) wins over the clock of
    // a request that read `now` just before the grace ended (Codex P2).
    if existing.grace_ends_at_unix() <= now
        || read_purge(&transaction, account_id, existing.departure_at_unix)?.is_some()
    {
        return Err(DepartureError::PurgeDue);
    }
    transaction.execute(
        "DELETE FROM account_departures WHERE account_id = ?1",
        params![account_id],
    )?;
    log_departure_event(
        &transaction,
        now,
        "account_departure_restored",
        actor,
        &format!(
            "{account_id} departure_at_unix={} grace_days={}",
            existing.departure_at_unix, existing.grace_days
        ),
    )?;
    transaction.commit()?;
    Ok(true)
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

    /// Count one credential check of `device_id` before it runs, in the same
    /// lock as the limit, so checks running at once share one count. `None`
    /// at the limit. The entry stays as a failure unless
    /// [`Self::forget_attempt`] takes it back; a request that is dropped
    /// while its check runs stays counted.
    fn begin_attempt(&self, device_id: &str, now: i64) -> Option<(String, i64)> {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.retain(|(_, t)| now - *t < ACCOUNT_FAILURE_WINDOW);
        if failures.iter().filter(|(d, _)| d == device_id).count() >= ACCOUNT_FAILURE_LIMIT {
            return None;
        }
        let attempt = (device_id.to_string(), now);
        failures.push(attempt.clone());
        Some(attempt)
    }

    /// The check did not fail: take its entry back. Entries of one device
    /// and second are alike, so any one of them will do.
    fn forget_attempt(&self, attempt: &(String, i64)) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(at) = failures.iter().position(|f| f == attempt) {
            failures.swap_remove(at);
        }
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
            "/api/v1/devices/self/accounts/{account_id}/departure",
            get(own_departure).put(put_own_departure),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/departure/cancel",
            post(cancel_own_departure),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/departure/confirm-short-grace",
            post(confirm_own_short_grace),
        )
        .route(
            "/api/v1/devices/self/purge-warnings",
            get(own_purge_warnings),
        )
        .route("/api/v1/accounts/purge-warnings", get(all_purge_warnings))
        .route(
            "/api/v1/devices/self/accounts/{account_id}/departure/restore",
            post(restore_own_departure),
        )
        .route(
            "/api/v1/accounts/{account_id}/departure/restore",
            post(restore_departure_admin),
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
    account: AccountId,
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
    let AccountId(account) = body.account;
    if !valid_account_id(&account) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let permissions = body
        .permissions
        .unwrap_or_else(|| DEFAULT_ACCOUNT_PERMISSIONS.to_vec());
    let mut permissions = permissions;
    permissions.sort_by_key(|p| format!("{p:?}"));
    permissions.dedup();
    if permissions.is_empty() {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if let Err(response) =
        check_holder(&state, &verifier, &device_id, &account, &body.password, now).await
    {
        return *response;
    }
    // A grant stored after departure would authorize nothing; say so, and
    // only to someone who has just proved they hold the account.
    match load_departure(&state.db_path, &account) {
        Ok(Some(departure)) if departure.departed(now) => {
            return error(StatusCode::CONFLICT, "account_departed");
        }
        Ok(_) => {}
        Err(_) => return error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
    match store_grant(&state.db_path, &device_id, &account, &permissions, now) {
        Ok(()) => private_response(
            json!({ "account_id": account, "permissions": permissions }),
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
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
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
    let Some(attempt) = state.begin_attempt(device_id, now) else {
        return Err(Box::new(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_failures",
        )));
    };
    match verifier.verify(account, password).await {
        Ok(true) => {
            state.forget_attempt(&attempt);
            Ok(())
        }
        // Wrong password and unknown account are indistinguishable.
        Ok(false) => Err(Box::new(error(
            StatusCode::FORBIDDEN,
            "account_credential_rejected",
        ))),
        Err(VerifyError::Unavailable) => {
            state.forget_attempt(&attempt);
            Err(Box::new(error(
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
            )))
        }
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
    check_holder(state, &verifier, &device_id, account_id, password, now).await
}

/// The account holder lists every device granted to their account.
async fn holder_list(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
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
    ApiPath((AccountId(account_id), device_id)): ApiPath<(AccountId, String)>,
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
        DepartureError::NotPassed => error(StatusCode::CONFLICT, "departure_not_passed"),
        DepartureError::PurgeDue => error(StatusCode::CONFLICT, "purge_due"),
        DepartureError::Storage => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

fn restore_response(account_id: &str, result: Result<bool, DepartureError>) -> Response {
    match result {
        Ok(true) => private_response(
            json!({ "account_id": account_id, "restored": true }),
            StatusCode::OK,
        ),
        Ok(false) => error(StatusCode::NOT_FOUND, "no_departure"),
        Err(err) => departure_error(err),
    }
}

/// Station #173: the admin restores a departed account before purge.
async fn restore_departure_admin(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
) -> Response {
    let (actor, now) = match admin(&state, &headers) {
        Ok(admin) => admin,
        Err(err) => return err.into_response(),
    };
    if !valid_account_id(&account_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    let result = restore_departure(&state.db_path, &account_id, &actor, now);
    restore_response(&account_id, result)
}

/// Station #173: the account holder restores their own departed account
/// before purge. The account's grants authorize nothing once it has
/// departed, so this route does not ask for one: a paired device and the
/// account's own mail credential are the authority (ADR-013 §4), with the
/// same per-device lockout as the other holder routes.
async fn restore_own_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    Json(body): Json<HolderBody>,
) -> Response {
    if let Err(response) = holder_gate(&state, &headers, &account_id, &body.password).await {
        return *response;
    }
    let now = state.now();
    let actor = match state.auth.authenticate(&headers, now) {
        Ok(context) => format!("account_holder:{}", context.actor()),
        Err(err) => return err.into_response(),
    };
    let result = restore_departure(&state.db_path, &account_id, &actor, now);
    restore_response(&account_id, result)
}

async fn departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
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
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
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
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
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

// ------------------------------------------------- pre-purge warning HTTP

fn purge_warnings_response(
    state: &AccountGrantState,
    device_id: Option<&str>,
    now: i64,
) -> Response {
    match purge_warnings(&state.db_path, device_id, now) {
        Ok(warnings) => private_response(
            json!({
                "warning_days": PURGE_WARNING_DAYS,
                "accounts": warnings.iter().map(|w| w.json(now)).collect::<Vec<_>>(),
            }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

/// Station #139: every account whose purge is due within 7 days, for a
/// `station_admin`.
async fn all_purge_warnings(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
) -> Response {
    match admin(&state, &headers) {
        Ok((_, now)) => purge_warnings_response(&state, None, now),
        Err(err) => err.into_response(),
    }
}

/// Station #139: the same list for a paired device, limited to accounts it
/// was granted. It stays readable after departure, when the account's
/// grants no longer authorize anything else, since that is when the
/// warning matters.
async fn own_purge_warnings(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
) -> Response {
    match device(&state, &headers) {
        Ok(device_id) => purge_warnings_response(&state, Some(&device_id), state.now()),
        Err(err) => err.into_response(),
    }
}

// ------------------------------------------------- holder's own departure HTTP

/// Station #137 (ADR-015 §5, "The user can also set their own"): the
/// account's own grant, as `context_read`, opens the holder's departure
/// routes; `station_admin` does not. Another account's grant, a device with
/// Station permissions only, an unknown account and a malformed account
/// name all get the same 403, checked before anything is read. A departed
/// account's grants authorize nothing, so after the departure time the
/// holder can no longer change it.
fn own_account(
    state: &AccountGrantState,
    headers: &HeaderMap,
    account_id: &str,
) -> Result<(String, i64), AuthError> {
    let now = state.now();
    let context = state.auth.authenticate(headers, now)?;
    context.require_account(account_id, AccountPermission::ContextRead)?;
    Ok((format!("account_holder:{}", context.actor()), now))
}

/// A change to the departure ends every grant of the account and, after
/// #138, its mail: a read grant alone is not enough (Apollo on #496). Past
/// the grant check, the holder's own mail credential is checked as for the
/// other holder routes, with the same per-device lockout.
async fn own_account_with_credential(
    state: &AccountGrantState,
    headers: &HeaderMap,
    account_id: &str,
    password: &str,
) -> Result<(String, i64), Box<Response>> {
    let holder =
        own_account(state, headers, account_id).map_err(|e| Box::new(e.into_response()))?;
    holder_gate(state, headers, account_id, password).await?;
    Ok(holder)
}

async fn own_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
) -> Response {
    let now = match own_account(&state, &headers, &account_id) {
        Ok((_, now)) => now,
        Err(err) => return err.into_response(),
    };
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
struct OwnDepartureBody {
    password: String,
    departure_at_unix: i64,
    #[serde(default)]
    grace_days: Option<i64>,
}

/// Set or change the holder's own departure. A grace under 7 days asked
/// for here, with the account's credential, is the holder's confirmation
/// of it.
async fn put_own_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    Json(body): Json<OwnDepartureBody>,
) -> Response {
    let (actor, now) =
        match own_account_with_credential(&state, &headers, &account_id, &body.password).await {
            Ok(holder) => holder,
            Err(response) => return *response,
        };
    match set_own_departure(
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

async fn cancel_own_departure(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    Json(body): Json<HolderBody>,
) -> Response {
    let (actor, now) =
        match own_account_with_credential(&state, &headers, &account_id, &body.password).await {
            Ok(holder) => holder,
            Err(response) => return *response,
        };
    match cancel_departure(&state.db_path, &account_id, &actor, now) {
        Ok(cancelled) => private_response(
            json!({ "account_id": account_id, "cancelled": cancelled }),
            StatusCode::OK,
        ),
        Err(err) => departure_error(err),
    }
}

/// The holder agrees to a grace under 7 days for the departure set now,
/// for example by an admin, who can then shorten it. 404 `no_departure`
/// when none is set.
async fn confirm_own_short_grace(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    Json(body): Json<HolderBody>,
) -> Response {
    let (actor, now) =
        match own_account_with_credential(&state, &headers, &account_id, &body.password).await {
            Ok(holder) => holder,
            Err(response) => return *response,
        };
    let confirmed =
        confirm_short_grace_as(&state.db_path, &account_id, &actor, now).and_then(|confirmed| {
            Ok(if confirmed {
                load_departure(&state.db_path, &account_id)?
            } else {
                None
            })
        });
    match confirmed {
        Ok(Some(departure)) => private_response(departure.json(now), StatusCode::OK),
        Ok(None) => error(StatusCode::NOT_FOUND, "no_departure"),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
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
        assert_eq!(set.grace_ends_at_unix(), 5_000 + DEFAULT_GRACE_DAYS * DAY);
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

    /// Station #725: which account a recipient names here.
    #[test]
    fn recipient_account_is_the_login_in_a_local_domain() {
        let local = BTreeSet::from(["b.test".to_string()]);
        let of = |r: &str| recipient_account(r, &local);
        assert_eq!(of("bob@b.test").as_deref(), Some("bob"));
        assert_eq!(of("Bob+News@B.TEST.").as_deref(), Some("bob"));
        assert_eq!(of("bob").as_deref(), Some("bob"));
        // Relay traffic for another Station names no account here.
        assert_eq!(of("bob@c.test"), None);
        // Not a login: nothing to check.
        assert_eq!(of("@b.test"), None);
        assert_eq!(of("+x@b.test"), None);
        assert_eq!(of("a b@b.test"), None);
    }

    /// Station #725 AC 2 and 7: an account has left from its departure
    /// time on, to the second, until a restore removes the departure.
    /// Read only; no table means no departure; an unreadable database is an
    /// error, never "nobody left".
    #[test]
    fn departed_among_reads_departures_to_the_second() {
        let (root, db) = temp_db();
        let accounts = BTreeSet::from(["bob".to_string(), "carol".to_string()]);
        // No file: an error, and none is made.
        assert!(departed_among(&db, &accounts, 1_000).is_err());
        assert!(!db.exists());
        // No table: nobody has left.
        Connection::open(&db).unwrap();
        assert!(departed_among(&db, &accounts, 1_000).unwrap().is_empty());
        set_departure(&db, "Bob", 1_000, None, "admin", 900).unwrap();
        let bytes = std::fs::read(&db).unwrap();
        let at = |now| departed_among(&db, &accounts, now).unwrap();
        assert!(at(999).is_empty(), "one second before");
        assert_eq!(at(1_000), BTreeSet::from(["bob".to_string()]));
        assert_eq!(at(1_001), BTreeSet::from(["bob".to_string()]));
        assert_eq!(std::fs::read(&db).unwrap(), bytes, "read only");
        restore_departure(&db, "bob", "admin", 2_000).unwrap();
        assert!(at(2_001).is_empty(), "restored");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn station_default_grace_is_configurable_but_not_below_the_floor() {
        let (root, db) = temp_db();
        assert_eq!(load_default_grace_days(&db).unwrap(), DEFAULT_GRACE_DAYS);
        for days in [MIN_UNCONFIRMED_GRACE_DAYS - 1, 0, -5, MAX_GRACE_DAYS + 1] {
            assert_eq!(
                set_default_grace_days(&db, days, "admin", 10),
                Err(DepartureError::Invalid)
            );
        }
        assert_eq!(load_default_grace_days(&db).unwrap(), DEFAULT_GRACE_DAYS);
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
            let code = create_pairing_code(
                &self.db,
                "test",
                self.now(),
                crate::devices::PairingLimits::default(),
            )
            .unwrap();
            let public: String = key
                .verifying_key()
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            let device = self
                .registry
                .pair(
                    crate::devices::PairOrigin::IN_PROCESS,
                    &code.code,
                    &public,
                    "test device",
                    self.now(),
                )
                .unwrap();
            // Approved with these permissions and the pairing defaults, as
            // ticked in advance (stations #769, #770).
            let mut permissions = permissions.to_vec();
            permissions.extend(crate::devices::DEFAULT_PAIRING_PERMISSIONS);
            assert!(crate::devices::approve_device(
                &self.db,
                &device.device_id,
                &permissions,
                "test",
                crate::devices::PairingLimits::default(),
                self.now(),
            )
            .unwrap());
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
                ApiPath(account.into()),
                Json(DepartureBody {
                    departure_at_unix: at,
                    grace_days: grace,
                }),
            )
            .await,
        )
        .await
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
            let account = || ApiPath("alice".into());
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
        assert_eq!(
            load_default_grace_days(&lab.db).unwrap(),
            DEFAULT_GRACE_DAYS
        );
    }

    #[tokio::test]
    async fn admin_sets_changes_and_cancels_a_departure_over_http() {
        let lab = lab(None, 1_000);
        let (admin_id, admin_key) = lab.pair(2, &[StationPermission::StationAdmin]);
        let admin = lab.login(&admin_id, &admin_key);
        let state = || State(lab.state.clone());
        let account = || ApiPath("alice".into());

        let (status, got) = body(departure(state(), admin.clone(), account()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(got, json!({ "account_id": "alice", "departure": null }));

        let (status, set) = put_dep(&lab, &admin, "alice", 3_000, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            set,
            json!({
                "account_id": "alice", "departure_at_unix": 3_000, "grace_days": DEFAULT_GRACE_DAYS,
                "grace_ends_at_unix": 3_000 + DEFAULT_GRACE_DAYS * DAY, "short_grace_confirmed": false,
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

    async fn put_own(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        password: &str,
        at: i64,
        grace: Option<i64>,
    ) -> (StatusCode, serde_json::Value) {
        body(
            put_own_departure(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.into()),
                Json(OwnDepartureBody {
                    password: password.into(),
                    departure_at_unix: at,
                    grace_days: grace,
                }),
            )
            .await,
        )
        .await
    }

    async fn cancel_own(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        password: &str,
    ) -> (StatusCode, serde_json::Value) {
        body(
            cancel_own_departure(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.into()),
                Json(HolderBody {
                    password: password.into(),
                }),
            )
            .await,
        )
        .await
    }

    async fn confirm_own(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        password: &str,
    ) -> (StatusCode, serde_json::Value) {
        body(
            confirm_own_short_grace(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.into()),
                Json(HolderBody {
                    password: password.into(),
                }),
            )
            .await,
        )
        .await
    }

    /// Station #137 AC3: the holder routes answer every principal without
    /// the account's own grant with the same 403, whether the account
    /// exists, belongs to someone else, or the device is a Station admin;
    /// the right password does not stand in for the grant.
    #[tokio::test]
    async fn holder_departure_routes_need_the_accounts_own_grant() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (admin_id, admin_key) = lab.pair(5, &[StationPermission::StationAdmin]);
        let (bob_id, bob_key) = lab.pair(6, &[StationPermission::StationStatusRead]);
        let (alice_id, alice_key) = lab.pair(7, &[]);
        store_grant(&lab.db, &bob_id, "bob", &DEFAULT_ACCOUNT_PERMISSIONS, 1_000).unwrap();
        // A grant to alice without context_read is not the holder's grant here.
        store_grant(
            &lab.db,
            &alice_id,
            "alice",
            &[AccountPermission::SentEvidenceRead],
            1_000,
        )
        .unwrap();
        let admin = lab.login(&admin_id, &admin_key);
        let bob = lab.login(&bob_id, &bob_key);
        let alice_narrow = lab.login(&alice_id, &alice_key);
        set_departure(&lab.db, "alice", 5_000, None, "admin", 1_000).unwrap();
        let mut denials = Vec::new();
        for (headers, account) in [
            (HeaderMap::new(), "alice"),
            (admin.clone(), "alice"),
            (bob.clone(), "alice"),
            (alice_narrow.clone(), "alice"),
            (bob.clone(), "nobody"),
            (bob.clone(), "not an account"),
            (admin.clone(), "nobody"),
        ] {
            denials.push(
                body(
                    own_departure(
                        State(lab.state.clone()),
                        headers.clone(),
                        ApiPath(account.into()),
                    )
                    .await,
                )
                .await,
            );
            denials.push(put_own(&lab, &headers, account, "pw", 3_000, Some(1)).await);
            denials.push(cancel_own(&lab, &headers, account, "pw").await);
            denials.push(confirm_own(&lab, &headers, account, "pw").await);
        }
        let (unauth, rest) = denials.split_at(4);
        for denial in unauth {
            assert_eq!(denial.0, StatusCode::UNAUTHORIZED);
        }
        for denial in rest {
            assert_eq!(
                denial,
                &(StatusCode::FORBIDDEN, json!({ "error": "forbidden" }))
            );
        }
        // Nothing changed for alice, and no short grace was confirmed.
        let kept = load_departure(&lab.db, "alice").unwrap().unwrap();
        assert_eq!(
            (kept.departure_at_unix, kept.grace_days),
            (5_000, DEFAULT_GRACE_DAYS)
        );
        assert!(!kept.short_grace_confirmed);
        assert_eq!(load_departure(&lab.db, "nobody").unwrap(), None);
    }

    /// Apollo on #496: the default read grant alone cannot change the
    /// departure. A wrong password changes nothing, counts toward the
    /// device lockout, and GET still works on the grant alone.
    #[tokio::test]
    async fn holder_departure_changes_need_the_accounts_password() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(10, &[]);
        store_grant(
            &lab.db,
            &crew_id,
            "alice",
            &DEFAULT_ACCOUNT_PERMISSIONS,
            1_000,
        )
        .unwrap();
        let crew = lab.login(&crew_id, &crew_key);
        set_departure(&lab.db, "alice", 5_000, None, "admin", 1_000).unwrap();
        let rejected = (
            StatusCode::FORBIDDEN,
            json!({ "error": "account_credential_rejected" }),
        );
        assert_eq!(
            put_own(&lab, &crew, "alice", "guess", 1_000, Some(0)).await,
            rejected
        );
        assert_eq!(cancel_own(&lab, &crew, "alice", "guess").await, rejected);
        assert_eq!(confirm_own(&lab, &crew, "alice", "guess").await, rejected);
        let kept = load_departure(&lab.db, "alice").unwrap().unwrap();
        assert_eq!(
            (kept.departure_at_unix, kept.grace_days),
            (5_000, DEFAULT_GRACE_DAYS)
        );
        assert!(!kept.short_grace_confirmed);
        let (status, got) = body(
            own_departure(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath("alice".into()),
            )
            .await,
        )
        .await;
        assert_eq!(
            (status, &got["departure"]["departure_at_unix"]),
            (StatusCode::OK, &json!(5_000))
        );
        // Two more failures reach the lockout; then even the right
        // password waits.
        cancel_own(&lab, &crew, "alice", "guess").await;
        cancel_own(&lab, &crew, "alice", "guess").await;
        assert_eq!(
            cancel_own(&lab, &crew, "alice", "pw").await,
            (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "too_many_failures" })
            )
        );
        assert!(load_departure(&lab.db, "alice").unwrap().is_some());
    }

    /// Station #137 AC2: the holder sets, changes and cancels their own
    /// departure, and agrees to a grace under 7 days, either with the date
    /// or for a date an admin set.
    #[tokio::test]
    async fn holder_sets_changes_cancels_and_confirms_their_own_departure() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(8, &[]);
        let (admin_id, admin_key) = lab.pair(9, &[StationPermission::StationAdmin]);
        store_grant(
            &lab.db,
            &crew_id,
            "alice",
            &DEFAULT_ACCOUNT_PERMISSIONS,
            1_000,
        )
        .unwrap();
        let crew = lab.login(&crew_id, &crew_key);
        let admin = lab.login(&admin_id, &admin_key);
        let get = || {
            own_departure(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath("alice".into()),
            )
        };

        let (status, got) = body(get().await).await;
        assert_eq!(
            (status, got),
            (
                StatusCode::OK,
                json!({ "account_id": "alice", "departure": null })
            )
        );
        // Nothing to confirm yet.
        assert_eq!(
            confirm_own(&lab, &crew, "alice", "pw").await,
            (StatusCode::NOT_FOUND, json!({ "error": "no_departure" }))
        );

        // Set, with the Station default grace.
        let (status, set) = put_own(&lab, &crew, "alice", "pw", 3_000, None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            set,
            json!({
                "account_id": "alice", "departure_at_unix": 3_000, "grace_days": DEFAULT_GRACE_DAYS,
                "grace_ends_at_unix": 3_000 + DEFAULT_GRACE_DAYS * DAY, "short_grace_confirmed": false,
                "departed": false,
            })
        );
        let (_, got) = body(get().await).await;
        assert_eq!(got["departure"], set);
        // The audit names the holder and the device, not station_admin.
        let actor: String = open(&lab.db)
            .unwrap()
            .query_row(
                "SELECT actor FROM device_events WHERE event_type = 'account_departure_set'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            actor.starts_with("account_holder:") && actor.contains(&crew_id),
            "{actor}"
        );

        // Change: a grace under 7 days asked for by the holder is confirmed.
        let (status, short) = put_own(&lab, &crew, "alice", "pw", 4_000, Some(2)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            (
                &short["departure_at_unix"],
                &short["grace_days"],
                &short["short_grace_confirmed"]
            ),
            (&json!(4_000), &json!(2), &json!(true))
        );
        assert!(event_types(&lab.db).contains(&"account_short_grace_confirmed".to_string()));
        // The usual refusals reach the holder too.
        assert_eq!(
            put_own(&lab, &crew, "alice", "pw", 999, None).await,
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "departure_in_past" })
            )
        );
        assert_eq!(
            put_own(&lab, &crew, "alice", "pw", 4_000, Some(-1)).await.0,
            StatusCode::BAD_REQUEST
        );

        // Cancel; a second cancel finds none. Cancelling drops the
        // confirmation with the departure.
        assert_eq!(
            cancel_own(&lab, &crew, "alice", "pw").await,
            (
                StatusCode::OK,
                json!({ "account_id": "alice", "cancelled": true })
            )
        );
        assert_eq!(
            cancel_own(&lab, &crew, "alice", "pw").await.1["cancelled"],
            false
        );

        // An admin sets a date; the holder confirms a short grace for it,
        // and then the admin can shorten it.
        assert_eq!(
            put_dep(&lab, &admin, "alice", 6_000, None).await.0,
            StatusCode::OK
        );
        let (status, refused) = put_dep(&lab, &admin, "alice", 6_000, Some(3)).await;
        assert_eq!(
            (status, refused["error"].as_str()),
            (
                StatusCode::CONFLICT,
                Some("short_grace_needs_holder_confirmation")
            )
        );
        let (status, confirmed) = confirm_own(&lab, &crew, "alice", "pw").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(confirmed["short_grace_confirmed"], true);
        assert_eq!(confirmed["grace_days"], DEFAULT_GRACE_DAYS);
        let (status, shortened) = put_dep(&lab, &admin, "alice", 6_000, Some(3)).await;
        assert_eq!(
            (status, &shortened["grace_days"]),
            (StatusCode::OK, &json!(3))
        );

        // At the departure time the holder's grant authorizes nothing, so
        // the date is fixed for the holder as well.
        lab.clock.store(6_000, Ordering::SeqCst);
        let crew = lab.login(&crew_id, &crew_key);
        assert_eq!(
            own_departure(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath("alice".into())
            )
            .await
            .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            put_own(&lab, &crew, "alice", "pw", 9_000, None).await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            load_departure(&lab.db, "alice")
                .unwrap()
                .unwrap()
                .departure_at_unix,
            6_000
        );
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

    // ---------------------------------------------------------------- purge

    fn events_where(db: &Path, event: &str) -> Vec<(Option<String>, String, Option<String>)> {
        let connection = open(db).unwrap();
        crate::devices::initialize_device_schema(&connection).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT device_id, actor, detail FROM device_events\n\
                 WHERE event_type = ?1 ORDER BY event_id",
            )
            .unwrap();
        let rows = statement
            .query_map(params![event], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .unwrap();
        rows.map(Result::unwrap).collect()
    }

    /// alice on dev-1 and dev-2, bob on dev-1; alice leaves at 2_000 with
    /// 7 days' grace. Returns the second her grace ends.
    fn departed_alice(db: &Path) -> i64 {
        let perms = [AccountPermission::ContextRead];
        store_grant(db, "dev-1", "alice", &perms, 1_000).unwrap();
        store_grant(db, "dev-2", "alice", &perms, 1_000).unwrap();
        store_grant(db, "dev-1", "bob", &perms, 1_000).unwrap();
        let departure = set_departure(db, "alice", 2_000, Some(7), "admin", 1_000).unwrap();
        departure.grace_ends_at_unix()
    }

    #[test]
    fn purge_waits_for_the_end_of_grace_and_keeps_one_record() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        assert_eq!(end, 2_000 + 7 * DAY);

        // Departed but in grace: the rows stay, nothing is recorded.
        assert!(run_due_purges(&db, end - 1).unwrap().is_empty());
        assert_eq!(advance_purge(&db, "alice", end - 1).unwrap(), None);
        assert_eq!(load_account_devices(&db, "alice").unwrap().len(), 2);
        assert!(load_purge_records(&db, "alice").unwrap().is_empty());

        let purged = run_due_purges(&db, end).unwrap();
        let record = PurgeRecord {
            account_id: "alice".into(),
            departure_at_unix: 2_000,
            grace_days: 7,
            started_at_unix: end,
            purged_at_unix: Some(end),
            stage: PurgeStage::Purged,
            grants_removed: 2,
        };
        assert_eq!(purged, vec![record.clone()]);
        assert_eq!(load_purge_records(&db, "alice").unwrap(), vec![record]);
        // Her grants and device links are gone; bob's are not.
        assert!(load_account_devices(&db, "alice").unwrap().is_empty());
        assert_eq!(load_account_devices(&db, "bob").unwrap().len(), 1);
        assert_eq!(load_account_grants(&db, "dev-1", end).unwrap().len(), 1);
        // The departure stays as the account's tombstone.
        assert!(load_departure(&db, "alice").unwrap().unwrap().departed(end));
        assert_eq!(
            events_where(&db, "account_purged"),
            vec![(
                None,
                "purge".into(),
                Some(format!(
                    "alice departure_at_unix=2000 grace_days=7 purged_at_unix={end} grants_removed=2"
                ))
            )]
        );
        assert_eq!(
            events_where(&db, "account_grant_removed"),
            vec![
                (Some("dev-1".into()), "purge".into(), Some("alice".into())),
                (Some("dev-2".into()), "purge".into(), Some("alice".into())),
            ]
        );

        // Idempotent: a second run, then or later, finds nothing to do.
        let events = event_types(&db).len();
        assert!(run_due_purges(&db, end).unwrap().is_empty());
        assert!(run_due_purges(&db, end + 30 * DAY).unwrap().is_empty());
        assert_eq!(advance_purge(&db, "alice", end + DAY).unwrap(), None);
        assert_eq!(event_types(&db).len(), events);
        assert_eq!(load_purge_records(&db, "alice").unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// AC1: the purge stops after each stage (a kill: each stage is its own
    /// commit, and the next run opens the database afresh) and the next run
    /// finishes it, with one record and no event twice.
    #[test]
    fn a_purge_cut_short_after_any_stage_resumes_on_the_next_run() {
        for stages_before_kill in 1..=2 {
            let (root, db) = temp_db();
            let end = departed_alice(&db);
            let mut reached = None;
            for _ in 0..stages_before_kill {
                reached = advance_purge(&db, "alice", end).unwrap();
            }
            let expected_removed = match reached {
                Some(PurgeStage::Started) => {
                    // Nothing removed yet; the grants still exist but
                    // authorize nothing (departed).
                    assert_eq!(load_account_devices(&db, "alice").unwrap().len(), 2);
                    assert!(load_account_grants(&db, "dev-2", end).unwrap().is_empty());
                    2
                }
                Some(PurgeStage::GrantsRemoved) => {
                    assert!(load_account_devices(&db, "alice").unwrap().is_empty());
                    // A grant written between stages goes in the last one.
                    store_grant(
                        &db,
                        "dev-3",
                        "alice",
                        &[AccountPermission::ContextRead],
                        end,
                    )
                    .unwrap();
                    3
                }
                other => panic!("unexpected stage {other:?}"),
            };
            let record = load_purge_records(&db, "alice").unwrap();
            assert_eq!(record.len(), 1);
            assert_eq!(record[0].purged_at_unix, None);
            assert!(load_departure(&db, "alice").unwrap().is_some());

            // Restart an hour later.
            let later = end + 3_600;
            let purged = run_due_purges(&db, later).unwrap();
            assert_eq!(purged.len(), 1, "after {stages_before_kill} stage(s)");
            assert_eq!(purged[0].started_at_unix, end);
            assert_eq!(purged[0].purged_at_unix, Some(later));
            assert_eq!(purged[0].grants_removed, expected_removed);
            assert!(load_account_devices(&db, "alice").unwrap().is_empty());
            assert_eq!(events_where(&db, "account_purge_started").len(), 1);
            assert_eq!(events_where(&db, "account_purged").len(), 1);
            assert_eq!(
                events_where(&db, "account_grant_removed").len() as i64,
                expected_removed
            );
            assert!(run_due_purges(&db, later + 1).unwrap().is_empty());
            let _ = std::fs::remove_dir_all(root);
        }
    }

    #[test]
    fn purge_record_columns_hold_no_content() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        run_due_purges(&db, end).unwrap();
        let connection = open(&db).unwrap();
        let statement = connection.prepare("SELECT * FROM account_purges").unwrap();
        let columns: Vec<&str> = statement.column_names().collect();
        assert_eq!(
            columns,
            [
                "account_id",
                "departure_at_unix",
                "grace_days",
                "started_at_unix",
                "purged_at_unix",
                "stage",
                "grants_removed"
            ]
        );
        drop(statement);
        drop(connection);
        let _ = std::fs::remove_dir_all(root);
    }

    /// AC3: after the purge the account's devices get the same denial as for
    /// an account this Station never knew.
    #[tokio::test]
    async fn after_purge_the_accounts_devices_get_the_unknown_account_denial() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (admin_id, admin_key) = lab.pair(5, &[StationPermission::StationAdmin]);
        let (crew_id, crew_key) = lab.pair(6, &[]);
        let crew = lab.login(&crew_id, &crew_key);
        let added = add_own(
            State(lab.state.clone()),
            crew.clone(),
            Json(AddBody {
                account: "alice".into(),
                password: "pw".into(),
                permissions: None,
            }),
        )
        .await;
        assert_eq!(added.status(), StatusCode::CREATED);
        let admin = lab.login(&admin_id, &admin_key);
        assert_eq!(
            put_dep(&lab, &admin, "alice", 2_000, Some(7)).await.0,
            StatusCode::OK
        );

        let end = 2_000 + 7 * DAY;
        lab.clock.store(end, Ordering::SeqCst);
        assert_eq!(run_due_purges(&lab.db, end).unwrap().len(), 1);
        // Tokens are short-lived: sign in again at the new time.
        let crew = lab.login(&crew_id, &crew_key);
        let admin = lab.login(&admin_id, &admin_key);

        let get = |account: &'static str| {
            own_departure(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath(account.into()),
            )
        };
        let purged = body(get("alice").await).await;
        let unknown = body(get("nobody").await).await;
        assert_eq!(purged.0, StatusCode::FORBIDDEN);
        assert_eq!(purged, unknown);
        let (status, own) = body(list_own(State(lab.state.clone()), crew.clone()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(own, json!({ "account_grants": [] }));
        // The admin still sees the departure, as passed.
        let (status, dep) = body(
            departure(
                State(lab.state.clone()),
                admin.clone(),
                ApiPath("alice".into()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dep["departure"]["departed"], json!(true));
        // Her mail credential outlives this purge; it makes no new grant.
        let (status, refused) = body(
            add_own(
                State(lab.state.clone()),
                crew.clone(),
                Json(AddBody {
                    account: "alice".into(),
                    password: "pw".into(),
                    permissions: None,
                }),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(refused["error"], "account_departed");
        assert!(load_account_devices(&lab.db, "alice").unwrap().is_empty());
    }

    /// Codex P1 on #551: a purge must not reopen submission. The Postfix
    /// policy refuses a departed account's new mail before, during and
    /// after the purge.
    #[test]
    fn purge_keeps_the_departed_accounts_submissions_refused() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        let submit = |account: &str, now: i64| {
            let attributes: std::collections::HashMap<String, String> = [
                ("request", "smtpd_access_policy"),
                ("protocol_state", "END-OF-MESSAGE"),
                ("sasl_username", account),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
            crate::submission::decide(&db, &attributes, now)
        };
        use crate::submission::PolicyDecision::{Dunno, RejectDeparted};
        assert_eq!(submit("alice", end - 1), RejectDeparted);
        advance_purge(&db, "alice", end).unwrap();
        assert_eq!(submit("alice", end), RejectDeparted);
        run_due_purges(&db, end).unwrap();
        assert_eq!(
            load_purge_records(&db, "alice").unwrap()[0].stage,
            PurgeStage::Purged
        );
        assert_eq!(submit("alice", end), RejectDeparted);
        assert_eq!(submit("alice", end + 365 * DAY), RejectDeparted);
        assert_eq!(submit("bob", end), Dunno);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn an_unknown_purge_stage_stops_the_purge() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        advance_purge(&db, "alice", end).unwrap();
        open(&db)
            .unwrap()
            .execute("UPDATE account_purges SET stage = 'shredded'", [])
            .unwrap();
        assert!(advance_purge(&db, "alice", end).is_err());
        assert!(run_due_purges(&db, end).is_err());
        assert!(load_purge_records(&db, "alice").is_err());
        // Nothing was guessed: alice's grants are still there.
        assert_eq!(load_account_devices(&db, "alice").unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    // ------------------------------------------------- pre-purge warning

    fn warned(db: &Path, device: Option<&str>, now: i64) -> Vec<String> {
        purge_warnings(db, device, now)
            .unwrap()
            .into_iter()
            .map(|w| w.departure.account_id)
            .collect()
    }

    /// Station #139: an account is listed from 7 days before its purge (the
    /// end of its grace) until the purge, soonest first; a device sees only
    /// accounts it was granted.
    #[test]
    fn purge_warning_lists_accounts_from_seven_days_before_purge() {
        let (root, db) = temp_db();
        let perms = [AccountPermission::ContextRead];
        store_grant(&db, "dev-1", "alice", &perms, 1_000).unwrap();
        store_grant(&db, "dev-2", "bob", &perms, 1_000).unwrap();
        store_grant(&db, "dev-2", "carol", &perms, 1_000).unwrap();
        // alice: purge at 2_000 + 30 days; bob: 3_000 + 7 days (sooner).
        set_departure(&db, "alice", 2_000, Some(30), "admin", 1_000).unwrap();
        set_departure(&db, "bob", 3_000, Some(7), "admin", 1_000).unwrap();
        let alice_purge = 2_000 + 30 * DAY;
        let bob_purge = 3_000 + 7 * DAY;

        // bob's warning starts before departure: 7 days of grace is all
        // the warning there is.
        assert!(warned(&db, None, bob_purge - 7 * DAY - 1).is_empty());
        assert_eq!(warned(&db, None, bob_purge - 7 * DAY), ["bob"]);
        assert_eq!(warned(&db, None, alice_purge - 7 * DAY - 1), ["bob"]);
        assert_eq!(warned(&db, None, alice_purge - 7 * DAY), ["bob", "alice"]);
        // A purge that is due but has not run yet stays listed.
        assert_eq!(warned(&db, None, alice_purge + DAY), ["bob", "alice"]);

        // Per device: only accounts with a grant row there, departed or not.
        let now = alice_purge - DAY;
        assert_eq!(warned(&db, Some("dev-1"), now), ["alice"]);
        assert_eq!(warned(&db, Some("dev-2"), now), ["bob"]);
        assert!(warned(&db, Some("dev-3"), now).is_empty());

        let w = purge_warnings(&db, Some("dev-1"), now).unwrap();
        assert_eq!(
            w[0].json(now),
            json!({
                "account_id": "alice",
                "departure_at_unix": 2_000,
                "grace_days": 30,
                "purge_at_unix": alice_purge,
                "departed": true,
                "unsynced_items": "unknown",
            })
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// #551 keeps a purged account's departure row as a tombstone: the
    /// warning drops the account once its purge has finished, and keeps it
    /// while a purge is only part done.
    #[test]
    fn a_finished_purge_is_no_longer_listed() {
        let (root, db) = temp_db();
        let perms = [AccountPermission::ContextRead];
        store_grant(&db, "dev-1", "alice", &perms, 1_000).unwrap();
        store_grant(&db, "dev-1", "bob", &perms, 1_000).unwrap();
        set_departure(&db, "alice", 2_000, Some(7), "admin", 1_000).unwrap();
        set_departure(&db, "bob", 2_000, Some(7), "admin", 1_000).unwrap();
        let due = 2_000 + 7 * DAY;
        // bob's purge stops after its first stage; alice's runs to the end.
        assert_eq!(
            advance_purge(&db, "bob", due).unwrap(),
            Some(PurgeStage::Started)
        );
        while let Some(stage) = advance_purge(&db, "alice", due).unwrap() {
            if stage == PurgeStage::Purged {
                break;
            }
        }
        assert!(load_departure(&db, "alice").unwrap().is_some(), "tombstone");
        assert_eq!(warned(&db, None, due + 1), ["bob"]);
        assert_eq!(warned(&db, Some("dev-1"), due + 1), ["bob"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn purge_warning_routes_admin_sees_all_a_device_its_own() {
        let lab = lab(None, 1_000);
        let (admin_id, admin_key) = lab.pair(20, &[StationPermission::StationAdmin]);
        let (crew_id, crew_key) = lab.pair(21, &[StationPermission::StationStatusRead]);
        let (other_id, other_key) = lab.pair(22, &[]);
        let perms = [AccountPermission::ContextRead];
        store_grant(&lab.db, &crew_id, "alice", &perms, 1_000).unwrap();
        store_grant(&lab.db, &other_id, "bob", &perms, 1_000).unwrap();
        set_departure(&lab.db, "alice", 2_000, Some(7), "admin", 1_000).unwrap();
        set_departure(&lab.db, "bob", 2_000, Some(7), "admin", 1_000).unwrap();

        // After departure, inside the warning: alice's grants authorize
        // nothing, but her device still gets the warning.
        let now = 2_000 + DAY;
        lab.clock.store(now, Ordering::SeqCst);
        let admin = lab.login(&admin_id, &admin_key);
        let crew = lab.login(&crew_id, &crew_key);
        let other = lab.login(&other_id, &other_key);
        assert!(lab
            .state
            .auth
            .authenticate(&crew, now)
            .unwrap()
            .require_account("alice", AccountPermission::ContextRead)
            .is_err());

        let accounts = |v: &serde_json::Value| -> Vec<String> {
            v["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a["account_id"].as_str().unwrap().to_string())
                .collect()
        };
        let all = |h: HeaderMap| all_purge_warnings(State(lab.state.clone()), h);
        let own = |h: HeaderMap| own_purge_warnings(State(lab.state.clone()), h);

        let (status, v) = body(all(admin.clone()).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(v["warning_days"], 7);
        assert_eq!(accounts(&v), ["alice", "bob"]);
        assert_eq!(v["accounts"][0]["unsynced_items"], "unknown");
        assert_eq!(v["accounts"][0]["purge_at_unix"], 2_000 + 7 * DAY);
        // A device without station_admin cannot read the full list.
        assert_eq!(all(crew.clone()).await.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            all(HeaderMap::new()).await.status(),
            StatusCode::UNAUTHORIZED
        );

        let (status, v) = body(own(crew).await).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(accounts(&v), ["alice"]);
        let (_, v) = body(own(other).await).await;
        assert_eq!(accounts(&v), ["bob"]);
        // The admin's device holds no grant: its own list is empty.
        let (_, v) = body(own(admin).await).await;
        assert!(accounts(&v).is_empty());
        assert_eq!(
            own(HeaderMap::new()).await.status(),
            StatusCode::UNAUTHORIZED
        );
    }

    // ------------------------------------------------------------ restore

    fn restore_events(db: &Path) -> Vec<(String, String)> {
        let connection = open(db).unwrap();
        crate::devices::initialize_device_schema(&connection).unwrap();
        let mut statement = connection
            .prepare(
                "SELECT actor, detail FROM device_events\n\
                 WHERE event_type = 'account_departure_restored' ORDER BY event_id",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        rows.map(Result::unwrap).collect()
    }

    /// Station #173 (owner answer Q21): a departed account gets its existing
    /// grants back any time before purge, and only then.
    #[test]
    fn restore_brings_the_grants_back_between_departure_and_purge() {
        let (root, db) = temp_db();
        let perms = [AccountPermission::ContextRead];
        store_grant(&db, "dev-1", "alice", &perms, 1_000).unwrap();
        store_grant(&db, "dev-2", "alice", &perms, 1_000).unwrap();
        assert_eq!(restore_departure(&db, "alice", "admin", 1_000), Ok(false));
        set_departure(&db, "alice", 2_000, Some(7), "admin", 1_000).unwrap();

        // Not passed yet: that is a cancel, not a restore.
        assert_eq!(
            restore_departure(&db, "alice", "admin", 1_999),
            Err(DepartureError::NotPassed)
        );
        assert!(load_departure(&db, "alice").unwrap().is_some());

        // Departed at 2_000: no grant authorizes; restore gives both back.
        assert!(load_account_grants(&db, "dev-1", 2_000).unwrap().is_empty());
        assert_eq!(restore_departure(&db, "alice", "admin", 2_000), Ok(true));
        assert_eq!(load_departure(&db, "alice").unwrap(), None);
        for device in ["dev-1", "dev-2"] {
            let grants = load_account_grants(&db, device, 2_000).unwrap();
            assert_eq!(grants.len(), 1, "{device}");
        }
        assert_eq!(
            restore_events(&db),
            vec![(
                "admin".to_string(),
                "alice departure_at_unix=2000 grace_days=7".to_string()
            )]
        );
        // Nothing left to restore.
        assert_eq!(restore_departure(&db, "alice", "admin", 2_001), Ok(false));

        // The last second of grace still restores; at its end the purge is due.
        let departure = set_departure(&db, "alice", 3_000, Some(7), "admin", 2_001).unwrap();
        let end = departure.grace_ends_at_unix();
        assert_eq!(
            restore_departure(&db, "alice", "admin", end),
            Err(DepartureError::PurgeDue)
        );
        assert!(load_departure(&db, "alice").unwrap().is_some());
        assert_eq!(restore_events(&db).len(), 1);
        assert_eq!(restore_departure(&db, "alice", "holder", end - 1), Ok(true));
        assert_eq!(restore_events(&db).len(), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    /// With #551's tombstone: a purged account stays departed; restore
    /// refuses it, and nothing of the purge is undone.
    #[test]
    fn a_purged_account_cannot_be_restored() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        assert_eq!(run_due_purges(&db, end).unwrap().len(), 1);
        assert_eq!(
            restore_departure(&db, "alice", "admin", end + DAY),
            Err(DepartureError::PurgeDue)
        );
        assert!(load_departure(&db, "alice").unwrap().unwrap().departed(end));
        assert!(load_account_devices(&db, "alice").unwrap().is_empty());
        assert!(restore_events(&db).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Codex P2 on #559: a restore whose `now` is still in grace but that
    /// reaches the database after the purge has started is refused, and the
    /// purge still finishes.
    #[test]
    fn a_restore_after_the_purge_started_is_refused() {
        let (root, db) = temp_db();
        let end = departed_alice(&db);
        assert_eq!(
            advance_purge(&db, "alice", end).unwrap(),
            Some(PurgeStage::Started)
        );
        assert_eq!(
            restore_departure(&db, "alice", "admin", end - 1),
            Err(DepartureError::PurgeDue)
        );
        assert!(load_departure(&db, "alice").unwrap().is_some());
        assert!(restore_events(&db).is_empty());
        let purged = run_due_purges(&db, end).unwrap();
        assert_eq!(purged.len(), 1);
        assert_eq!(purged[0].grants_removed, 2);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn restore_admin(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
    ) -> (StatusCode, serde_json::Value) {
        body(
            restore_departure_admin(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.into()),
            )
            .await,
        )
        .await
    }

    async fn restore_own(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        password: &str,
    ) -> (StatusCode, serde_json::Value) {
        body(
            restore_own_departure(
                State(lab.state.clone()),
                headers.clone(),
                ApiPath(account.into()),
                Json(HolderBody {
                    password: password.into(),
                }),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn admin_restores_a_departed_account_over_http() {
        let lab = lab(None, 1_000);
        let (admin_id, admin_key) = lab.pair(7, &[StationPermission::StationAdmin]);
        let (crew_id, crew_key) = lab.pair(8, &[StationPermission::StationStatusRead]);
        let admin = lab.login(&admin_id, &admin_key);
        store_grant(
            &lab.db,
            &crew_id,
            "alice",
            &[AccountPermission::ContextRead],
            1_000,
        )
        .unwrap();

        assert_eq!(
            restore_admin(&lab, &admin, "alice").await,
            (StatusCode::NOT_FOUND, json!({ "error": "no_departure" }))
        );
        assert_eq!(
            restore_admin(&lab, &admin, "bad name").await.0,
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            put_dep(&lab, &admin, "alice", 2_000, Some(7)).await.0,
            StatusCode::OK
        );
        assert_eq!(
            restore_admin(&lab, &admin, "alice").await,
            (
                StatusCode::CONFLICT,
                json!({ "error": "departure_not_passed" })
            )
        );

        lab.clock.store(2_000, Ordering::SeqCst);
        let admin = lab.login(&admin_id, &admin_key);
        let crew = lab.login(&crew_id, &crew_key);
        // Without station_admin: 403, and nothing changes.
        assert_eq!(
            restore_admin(&lab, &crew, "alice").await.0,
            StatusCode::FORBIDDEN
        );
        assert!(load_departure(&lab.db, "alice").unwrap().is_some());
        let allowed = |headers: &HeaderMap| {
            lab.state
                .auth
                .authenticate(headers, lab.now())
                .unwrap()
                .require_account("alice", AccountPermission::ContextRead)
                .is_ok()
        };
        assert!(!allowed(&crew));
        assert_eq!(
            restore_admin(&lab, &admin, "alice").await,
            (
                StatusCode::OK,
                json!({ "account_id": "alice", "restored": true })
            )
        );
        // The same token works for the account again: the grant came back.
        assert!(allowed(&crew));
        let events = restore_events(&lab.db);
        assert_eq!(events.len(), 1);
        assert!(events[0].0.contains(&admin_id), "{:?}", events[0]);

        // At the end of grace the purge is due: 409, the departure stays.
        assert_eq!(
            put_dep(&lab, &admin, "alice", 2_000, Some(7)).await.0,
            StatusCode::OK
        );
        lab.clock.store(2_000 + 7 * DAY, Ordering::SeqCst);
        let admin = lab.login(&admin_id, &admin_key);
        assert_eq!(
            restore_admin(&lab, &admin, "alice").await,
            (StatusCode::CONFLICT, json!({ "error": "purge_due" }))
        );
        assert!(load_departure(&lab.db, "alice").unwrap().is_some());
    }

    #[tokio::test]
    async fn the_holder_restores_with_their_mail_credential() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (admin_id, admin_key) = lab.pair(9, &[StationPermission::StationAdmin]);
        let (crew_id, crew_key) = lab.pair(10, &[]);
        let (other_id, other_key) = lab.pair(11, &[]);
        store_grant(
            &lab.db,
            &crew_id,
            "alice",
            &[AccountPermission::ContextRead],
            1_000,
        )
        .unwrap();
        let admin = lab.login(&admin_id, &admin_key);
        assert_eq!(
            put_dep(&lab, &admin, "alice", 2_000, Some(7)).await.0,
            StatusCode::OK
        );
        let crew = lab.login(&crew_id, &crew_key);
        // Before departure the holder cancels; restore says so.
        assert_eq!(
            restore_own(&lab, &crew, "alice", "pw").await,
            (
                StatusCode::CONFLICT,
                json!({ "error": "departure_not_passed" })
            )
        );

        lab.clock.store(2_000, Ordering::SeqCst);
        let crew = lab.login(&crew_id, &crew_key);
        let other = lab.login(&other_id, &other_key);
        // A wrong password changes nothing.
        assert_eq!(
            restore_own(&lab, &crew, "alice", "wrong").await,
            (
                StatusCode::FORBIDDEN,
                json!({ "error": "account_credential_rejected" })
            )
        );
        assert!(load_departure(&lab.db, "alice").unwrap().is_some());
        // No credential at all: 401.
        assert_eq!(
            restore_own(&lab, &HeaderMap::new(), "alice", "pw").await.0,
            StatusCode::UNAUTHORIZED
        );
        // The credential is the authority, not the old grant: a device that
        // held none restores too. Its own access still needs a grant.
        assert_eq!(
            restore_own(&lab, &other, "alice", "pw").await,
            (
                StatusCode::OK,
                json!({ "account_id": "alice", "restored": true })
            )
        );
        assert_eq!(
            load_account_grants(&lab.db, &crew_id, 2_000).unwrap().len(),
            1
        );
        assert!(load_account_grants(&lab.db, &other_id, 2_000)
            .unwrap()
            .is_empty());
        let events = restore_events(&lab.db);
        assert_eq!(events.len(), 1);
        assert!(
            events[0].0.starts_with("account_holder:") && events[0].0.contains(&other_id),
            "{:?}",
            events[0]
        );
        // Restored, so nothing is left to restore.
        assert_eq!(
            restore_own(&lab, &crew, "alice", "pw").await,
            (StatusCode::NOT_FOUND, json!({ "error": "no_departure" }))
        );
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

    fn add(
        lab: &Lab,
        headers: &HeaderMap,
        account: &str,
        password: &str,
    ) -> impl std::future::Future<Output = Response> + Send + 'static {
        // As the route reads it, so the account name goes through serde.
        let body: AddBody =
            serde_json::from_value(json!({ "account": account, "password": password })).unwrap();
        add_own(State(lab.state.clone()), headers.clone(), Json(body))
    }

    /// Credential checks that run at once share the device's count, across
    /// the routes that check one; another device has its own.
    #[tokio::test]
    async fn credential_checks_at_once_share_the_devices_count() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(41, &[]);
        let (other_id, other_key) = lab.pair(42, &[]);
        let crew = lab.login(&crew_id, &crew_key);
        let other = lab.login(&other_id, &other_key);
        let mut running = Vec::new();
        for n in 0..20 {
            if n % 2 == 0 {
                running.push(tokio::spawn(add(&lab, &crew, "alice", "guess")));
            } else {
                running.push(tokio::spawn(holder_list(
                    State(lab.state.clone()),
                    crew.clone(),
                    ApiPath("alice".into()),
                    Json(HolderBody {
                        password: "guess".into(),
                    }),
                )));
            }
        }
        let mut statuses = Vec::new();
        for task in running {
            statuses.push(task.await.unwrap().status());
        }
        let count = |want: StatusCode| statuses.iter().filter(|s| **s == want).count();
        assert_eq!(count(StatusCode::FORBIDDEN), ACCOUNT_FAILURE_LIMIT);
        assert_eq!(
            count(StatusCode::TOO_MANY_REQUESTS),
            20 - ACCOUNT_FAILURE_LIMIT
        );
        assert_eq!(
            add(&lab, &crew, "alice", "pw").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            add(&lab, &other, "alice", "pw").await.status(),
            StatusCode::CREATED
        );
        lab.clock
            .store(1_000 + ACCOUNT_FAILURE_WINDOW, Ordering::SeqCst);
        let crew = lab.login(&crew_id, &crew_key);
        assert_eq!(
            add(&lab, &crew, "alice", "pw").await.status(),
            StatusCode::CREATED
        );
    }

    /// Only a rejected credential stays counted: neither accepted ones nor
    /// an unreachable mail store use the count up.
    #[tokio::test]
    async fn accepted_and_unavailable_checks_are_not_counted() {
        let addr = fake_imap("alice", "pw").await;
        let mut lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(43, &[]);
        let crew = lab.login(&crew_id, &crew_key);
        for _ in 0..=ACCOUNT_FAILURE_LIMIT {
            assert_eq!(
                add(&lab, &crew, "alice", "pw").await.status(),
                StatusCode::CREATED
            );
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let gone = closed.local_addr().unwrap();
        drop(closed);
        lab.state.verifier = Some(ImapVerifier { addr: gone });
        for _ in 0..=ACCOUNT_FAILURE_LIMIT {
            assert_eq!(
                add(&lab, &crew, "alice", "pw").await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert!(lab.state.failures.lock().unwrap().is_empty());
    }

    /// One account has one spelling, whatever case a request uses.
    #[tokio::test]
    async fn account_names_are_stored_and_compared_in_lowercase() {
        let addr = fake_imap("alice", "pw").await;
        let lab = lab(Some(ImapVerifier { addr }), 1_000);
        let (crew_id, crew_key) = lab.pair(44, &[]);
        let (admin_id, admin_key) = lab.pair(45, &[StationPermission::StationAdmin]);
        let crew = lab.login(&crew_id, &crew_key);
        let admin = lab.login(&admin_id, &admin_key);
        let (status, added) = body(add(&lab, &crew, "Alice", "pw").await).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(added["account_id"], "alice");
        assert_eq!(
            add(&lab, &crew, "ALICE", "pw").await.status(),
            StatusCode::CREATED
        );
        let grants = load_account_grants(&lab.db, &crew_id, 1_000).unwrap();
        assert_eq!(grants.len(), 1);
        assert_eq!(json!(grants)[0]["account_id"], "alice");
        // The admin's departure for "aLice" is alice's, and ends her grant.
        let (status, set) = put_dep(&lab, &admin, "aLice", 2_000, Some(7)).await;
        assert_eq!(
            (status, &set["account_id"]),
            (StatusCode::OK, &json!("alice"))
        );
        assert!(load_departure(&lab.db, "alice").unwrap().is_some());
        assert!(load_account_grants(&lab.db, &crew_id, 2_000)
            .unwrap()
            .is_empty());
        let (_, removed) = body(
            remove_own(
                State(lab.state.clone()),
                crew.clone(),
                ApiPath("AlicE".into()),
            )
            .await,
        )
        .await;
        assert_eq!(removed["removed"], true);
    }

    /// Rows stored with another spelling are read in lowercase from the
    /// next open on, and a row already in that spelling wins.
    #[test]
    fn rows_stored_in_another_case_are_normalized() {
        let (root, db) = temp_db();
        drop(open(&db).unwrap());
        let connection = Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "INSERT INTO device_account_grants VALUES\n\
                     ('dev-1', 'Alice', '[\"context_read\"]', 1),\n\
                     ('dev-2', 'Alice', '[\"context_read\"]', 1),\n\
                     ('dev-2', 'alice', '[\"sent_evidence_read\"]', 2);\n\
                 INSERT INTO account_departures VALUES ('BOB', 50, 7, NULL, 'admin', 1);\n\
                 INSERT INTO account_purges VALUES ('BOB', 50, 7, 60, 60, 'done', 0);",
            )
            .unwrap();
        drop(connection);
        let one = load_account_grants(&db, "dev-1", 10).unwrap();
        assert_eq!(
            json!(one),
            json!([{ "account_id": "alice", "permissions": ["context_read"] }])
        );
        let two = load_account_grants(&db, "dev-2", 10).unwrap();
        assert_eq!(
            json!(two),
            json!([{ "account_id": "alice", "permissions": ["sent_evidence_read"] }])
        );
        assert_eq!(
            load_departure(&db, "bob")
                .unwrap()
                .unwrap()
                .departure_at_unix,
            50
        );
        let connection = open(&db).unwrap();
        let purges: Vec<String> = connection
            .prepare("SELECT account_id FROM account_purges")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(purges, ["bob"]);
        drop(connection);
        let _ = std::fs::remove_dir_all(root);
    }

    /// #894 review N1 (Adama): the delivery-approval settings, items and
    /// evidence saved under `Alice` before the routes took `AccountId` are
    /// found under `alice`. A lowercase settings row wins; evidence rows are
    /// all kept.
    #[test]
    fn delivery_approval_rows_in_another_case_are_normalized() {
        let (root, db) = temp_db();
        {
            let connection = Connection::open(&db).unwrap();
            crate::delivery_approval::store::initialize(&connection).unwrap();
            connection
                .execute_batch(&format!(
                    "INSERT INTO delivery_approval_rules VALUES ('Alice', 'old'), ('Carol', 'kept'),\n\
                         ('carol', 'lowercase wins');\n\
                     INSERT INTO delivery_approval_address_book VALUES ('Alice', 'x@c.test', 1);\n\
                     INSERT INTO delivery_approval_items VALUES ('Alice', '{fp}', '{{}}');\n\
                     INSERT INTO delivery_approval_evidence (account_id, fingerprint, to_state, at_unix)\n\
                         VALUES ('Alice', '{fp}', 'waiting', 1), ('alice', '{fp}', 'approved', 2);\n\
                     INSERT INTO delivery_approval_policy_evidence\n\
                         (account_id, kind, old_json, new_json, actor, newly_approved_json, at_unix)\n\
                         VALUES ('Alice', 'rules', '{{}}', '{{}}', 'dev', '[]', 1);",
                    fp = "ab".repeat(16)
                ))
                .unwrap();
        }
        drop(open(&db).unwrap());
        let connection = Connection::open(&db).unwrap();
        let all = |sql: &str| -> Vec<String> {
            connection
                .prepare(sql)
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        };
        assert_eq!(
            all("SELECT account_id || '=' || rules_json FROM delivery_approval_rules ORDER BY 1"),
            ["alice=old", "carol=lowercase wins"]
        );
        for table in [
            "delivery_approval_address_book",
            "delivery_approval_items",
            "delivery_approval_policy_evidence",
        ] {
            assert_eq!(
                all(&format!("SELECT account_id FROM {table}")),
                ["alice"],
                "{table}"
            );
        }
        assert_eq!(
            all("SELECT account_id FROM delivery_approval_evidence ORDER BY seq"),
            ["alice", "alice"]
        );
        drop(connection);
        let _ = std::fs::remove_dir_all(root);
    }
}
