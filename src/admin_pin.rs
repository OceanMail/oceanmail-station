//! The administrator PIN (station #876, owner answer Q73, ADR-013 section D).
//!
//! A paired device that holds `station_admin` signs in with its device key.
//! For a risky action it also sends the Station's administrator PIN, in the
//! [`PIN_HEADER`] header of the request that makes the change, so a phone
//! left unlocked is not enough. There is no separate "unlock" call that a
//! later request could ride on.
//!
//! - One PIN per Station, set and reset only on the Station console
//!   (`oceanmail-device-pairing set-pin`). No route sets or shows it.
//! - Without a PIN, risky actions from a device are refused
//!   (`403 pin_required`).
//! - Only a salted PBKDF2-HMAC-SHA256 hash is kept. A PIN is short, so the
//!   hash slows a thief of the database down; it does not stop one. The
//!   limit on guesses protects the routes.
//! - Wrong PINs count for the Station as a whole, in its database: neither a
//!   second device nor a restart gives more guesses. From the
//!   [`FREE_FAILURES`]+1st wrong PIN in a row each one starts a wait, which
//!   doubles up to [`MAX_WAIT_SECONDS`]. During a wait no PIN is checked. A
//!   right PIN, or a new one from the console, clears the count.
//!
//! Laboratory runtime credentials (loopback, lab mode only) are not paired
//! devices and are not asked for a PIN.

use crate::auth::{private_response, AuthError, LabAuth, RequestContext, StationPermission};
use crate::devices::log_event;
use aws_lc_rs::pbkdf2;
use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::json;
use std::{num::NonZeroU32, path::Path};

/// The request header that carries the PIN.
pub const PIN_HEADER: &str = "x-oceanmail-admin-pin";
pub const PIN_MIN_DIGITS: usize = 6;
pub const PIN_MAX_DIGITS: usize = 12;
/// Wrong PINs in a row that start no wait.
pub const FREE_FAILURES: i64 = 4;
/// The first wait; each further wrong PIN doubles it.
pub const FIRST_WAIT_SECONDS: i64 = 60;
pub const MAX_WAIT_SECONDS: i64 = 3600;
/// PBKDF2 rounds for a PIN set now. Each stored hash keeps its own count,
/// so this can be raised later.
const ITERATIONS: NonZeroU32 = NonZeroU32::new(600_000).unwrap();
const SALT_LEN: usize = 16;
const HASH_LEN: usize = 32;

pub fn initialize_admin_pin_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS station_admin_pin (\n\
             id INTEGER PRIMARY KEY CHECK (id = 1),\n\
             salt BLOB NOT NULL,\n\
             iterations INTEGER NOT NULL,\n\
             hash BLOB NOT NULL,\n\
             set_at_unix INTEGER NOT NULL,\n\
             failures INTEGER NOT NULL DEFAULT 0,\n\
             wait_from_unix INTEGER NOT NULL DEFAULT 0,\n\
             wait_seconds INTEGER NOT NULL DEFAULT 0\n\
         );",
    )
}

fn open(db_path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(db_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    crate::devices::initialize_device_schema(&connection)?;
    initialize_admin_pin_schema(&connection)?;
    Ok(connection)
}

/// Why a PIN can't be set.
#[derive(Debug, PartialEq, Eq)]
pub enum SetPinError {
    /// Not [`PIN_MIN_DIGITS`] to [`PIN_MAX_DIGITS`] digits.
    Format,
    /// One digit repeated, or a straight run such as 123456 or 987654.
    TooSimple,
    Storage,
}

impl From<rusqlite::Error> for SetPinError {
    fn from(_: rusqlite::Error) -> Self {
        SetPinError::Storage
    }
}

impl std::fmt::Display for SetPinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SetPinError::Format => write!(
                f,
                "the PIN must be {PIN_MIN_DIGITS} to {PIN_MAX_DIGITS} digits"
            ),
            SetPinError::TooSimple => write!(
                f,
                "that PIN is too easy to guess: not one digit repeated, and not a run like 123456"
            ),
            SetPinError::Storage => write!(f, "could not store the PIN"),
        }
    }
}

impl std::error::Error for SetPinError {}

fn well_formed(pin: &str) -> bool {
    (PIN_MIN_DIGITS..=PIN_MAX_DIGITS).contains(&pin.len())
        && pin.bytes().all(|c| c.is_ascii_digit())
}

/// Every digit is the one before it plus the same step of -1, 0 or 1.
fn too_simple(pin: &str) -> bool {
    [-1i16, 0, 1].iter().any(|step| {
        pin.as_bytes()
            .windows(2)
            .all(|pair| i16::from(pair[1]) - i16::from(pair[0]) == *step)
    })
}

/// Set or replace the PIN and clear the count of wrong ones. Console only:
/// no route calls this.
pub fn set_pin(db_path: &Path, pin: &str, actor: &str, now: i64) -> Result<(), SetPinError> {
    if !well_formed(pin) {
        return Err(SetPinError::Format);
    }
    if too_simple(pin) {
        return Err(SetPinError::TooSimple);
    }
    let mut salt = [0u8; SALT_LEN];
    getrandom::fill(&mut salt).map_err(|_| SetPinError::Storage)?;
    let mut hash = [0u8; HASH_LEN];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        ITERATIONS,
        &salt,
        pin.as_bytes(),
        &mut hash,
    );
    let mut connection = open(db_path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT OR REPLACE INTO station_admin_pin(id, salt, iterations, hash, set_at_unix)\n\
         VALUES (1, ?1, ?2, ?3, ?4)",
        params![salt, ITERATIONS.get(), hash, now],
    )?;
    log_event(&tx, None, None, now, "admin_pin_set", actor, None)?;
    tx.commit()?;
    Ok(())
}

/// Remove the PIN: risky actions are then refused from every device. False
/// if none was set. Console only.
pub fn clear_pin(db_path: &Path, actor: &str, now: i64) -> rusqlite::Result<bool> {
    let mut connection = open(db_path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let cleared = tx.execute("DELETE FROM station_admin_pin", [])? > 0;
    if cleared {
        log_event(&tx, None, None, now, "admin_pin_cleared", actor, None)?;
    }
    tx.commit()?;
    Ok(cleared)
}

/// What the console shows: whether a PIN is set, since when, the wrong ones
/// in a row and the wait that is left.
pub fn pin_status(db_path: &Path, now: i64) -> rusqlite::Result<serde_json::Value> {
    let stored = read(&open(db_path)?)?;
    Ok(json!({
        "pin_set": stored.is_some(),
        "set_at_unix": stored.as_ref().map(|s| s.set_at_unix),
        "wrong_pins_in_a_row": stored.as_ref().map_or(0, |s| s.failures),
        "retry_after_seconds": stored.as_ref().map_or(0, |s| s.wait_left(now)),
    }))
}

struct Stored {
    salt: Vec<u8>,
    iterations: u32,
    hash: Vec<u8>,
    set_at_unix: i64,
    failures: i64,
    wait_from_unix: i64,
    wait_seconds: i64,
}

impl Stored {
    /// Seconds of the wait still to run. A clock set back to before the wait
    /// began never makes it longer than it was.
    fn wait_left(&self, now: i64) -> i64 {
        (self.wait_from_unix + self.wait_seconds - now).clamp(0, self.wait_seconds)
    }
}

fn read(connection: &Connection) -> rusqlite::Result<Option<Stored>> {
    connection
        .query_row(
            "SELECT salt, iterations, hash, set_at_unix, failures, wait_from_unix, wait_seconds\n\
             FROM station_admin_pin WHERE id = 1",
            [],
            |row| {
                Ok(Stored {
                    salt: row.get(0)?,
                    iterations: row.get(1)?,
                    hash: row.get(2)?,
                    set_at_unix: row.get(3)?,
                    failures: row.get(4)?,
                    wait_from_unix: row.get(5)?,
                    wait_seconds: row.get(6)?,
                })
            },
        )
        .optional()
}

/// The wait that starts with the `failures`th wrong PIN in a row.
fn wait_after(failures: i64) -> i64 {
    let doublings = failures - FREE_FAILURES - 1;
    if doublings < 0 {
        return 0;
    }
    // Six doublings pass the cap already; more must not overflow.
    (FIRST_WAIT_SECONDS << doublings.min(6)).min(MAX_WAIT_SECONDS)
}

/// Why a risky action was refused over its PIN.
#[derive(Debug, PartialEq, Eq)]
pub enum PinError {
    /// No PIN in the request, or none set on the Station.
    Required,
    /// A wrong PIN. The wait it started, or 0.
    Rejected {
        retry_after_seconds: i64,
    },
    /// A wait is running: the PIN was not looked at.
    Locked {
        retry_after_seconds: i64,
    },
    Storage,
}

impl From<rusqlite::Error> for PinError {
    fn from(_: rusqlite::Error) -> Self {
        PinError::Storage
    }
}

impl IntoResponse for PinError {
    fn into_response(self) -> Response {
        let (status, body) = match self {
            PinError::Required => (StatusCode::FORBIDDEN, json!({ "error": "pin_required" })),
            PinError::Rejected {
                retry_after_seconds,
            } => (
                StatusCode::FORBIDDEN,
                json!({ "error": "pin_rejected", "retry_after_seconds": retry_after_seconds }),
            ),
            PinError::Locked {
                retry_after_seconds,
            } => (
                StatusCode::TOO_MANY_REQUESTS,
                json!({ "error": "pin_locked", "retry_after_seconds": retry_after_seconds }),
            ),
            PinError::Storage => (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({ "error": "service_unavailable" }),
            ),
        };
        private_response(body, status)
    }
}

/// Check one PIN and count it. Callers hold the registry's PIN lock, so two
/// requests can't both use the last free guess.
pub(crate) fn check_pin(
    db_path: &Path,
    presented: Option<&str>,
    device_id: &str,
    actor: &str,
    now: i64,
) -> Result<(), PinError> {
    let mut connection = open(db_path)?;
    let Some(stored) = read(&connection)? else {
        return Err(PinError::Required);
    };
    let presented = presented.ok_or(PinError::Required)?;
    let left = stored.wait_left(now);
    if left > 0 {
        if now < stored.wait_from_unix {
            // The clock was set back: count the same wait from now, so it
            // ends on time instead of when the old time comes round again.
            connection.execute(
                "UPDATE station_admin_pin SET wait_from_unix = ?1 WHERE salt = ?2",
                params![now, stored.salt],
            )?;
        }
        return Err(PinError::Locked {
            retry_after_seconds: left,
        });
    }
    let iterations = NonZeroU32::new(stored.iterations).ok_or(PinError::Storage)?;
    // A PIN of the wrong shape can't be right; it still counts.
    let right = well_formed(presented)
        && pbkdf2::verify(
            pbkdf2::PBKDF2_HMAC_SHA256,
            iterations,
            &stored.salt,
            presented.as_bytes(),
            &stored.hash,
        )
        .is_ok();
    // The console may have replaced the PIN meanwhile. The salt names the
    // one checked: a right answer to an old PIN is no answer, and a wrong
    // one doesn't count against the new.
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if right {
        let current = tx.execute(
            "UPDATE station_admin_pin SET failures = 0, wait_from_unix = 0, wait_seconds = 0\n\
             WHERE salt = ?1",
            params![stored.salt],
        )? > 0;
        tx.commit()?;
        return if current {
            Ok(())
        } else {
            Err(PinError::Rejected {
                retry_after_seconds: 0,
            })
        };
    }
    let failures = stored.failures.saturating_add(1);
    let wait = wait_after(failures);
    tx.execute(
        "UPDATE station_admin_pin SET failures = ?1, wait_from_unix = ?2, wait_seconds = ?3\n\
         WHERE salt = ?4",
        params![failures, now, wait, stored.salt],
    )?;
    log_event(
        &tx,
        Some(device_id),
        None,
        now,
        "admin_pin_rejected",
        actor,
        Some(&json!({ "wrong_pins_in_a_row": failures, "retry_after_seconds": wait }).to_string()),
    )?;
    tx.commit()?;
    Err(PinError::Rejected {
        retry_after_seconds: wait,
    })
}

/// The PIN a request carries. A header sent twice or not as text is an empty
/// PIN, which is wrong; only a missing one is missing.
fn presented_pin(headers: &HeaderMap) -> Option<String> {
    let mut values = headers.get_all(PIN_HEADER).iter();
    let first = values.next()?;
    if values.next().is_some() {
        return Some(String::new());
    }
    Some(first.to_str().unwrap_or_default().to_string())
}

/// Why an administrator's risky action was refused.
#[derive(Debug)]
pub enum RiskyError {
    Auth(AuthError),
    Pin(PinError),
}

impl From<AuthError> for RiskyError {
    fn from(err: AuthError) -> Self {
        RiskyError::Auth(err)
    }
}

impl IntoResponse for RiskyError {
    fn into_response(self) -> Response {
        match self {
            RiskyError::Auth(err) => err.into_response(),
            RiskyError::Pin(err) => err.into_response(),
        }
    }
}

fn admin(auth: &LabAuth, headers: &HeaderMap, now: i64) -> Result<RequestContext, AuthError> {
    let context = auth.authenticate(headers, now)?;
    context.require_station(StationPermission::StationAdmin)?;
    Ok(context)
}

/// The gate for a risky action: `station_admin`, and the PIN when the caller
/// is a paired device. Returns the caller and the time to record. The
/// permission is checked first, so a device without it never reaches the
/// PIN, and again afterwards, because checking the PIN takes a moment in
/// which the device may have been revoked.
pub async fn risky_admin(
    auth: &LabAuth,
    headers: &HeaderMap,
    clock: impl Fn() -> i64,
) -> Result<(RequestContext, i64), RiskyError> {
    let now = clock();
    let context = admin(auth, headers, now)?;
    let Some(device_id) = context.paired_device_id() else {
        return Ok((context, now));
    };
    let registry = auth.devices().ok_or(RiskyError::Pin(PinError::Storage))?;
    let (registry, device_id) = (registry.clone(), device_id.to_string());
    let (pin, actor) = (presented_pin(headers), context.actor());
    // Off the async threads: the hash is slow on purpose. It also runs to
    // its end, and is counted, if the client hangs up.
    tokio::task::spawn_blocking(move || {
        registry.check_admin_pin(pin.as_deref(), &device_id, &actor, now)
    })
    .await
    .unwrap_or(Err(PinError::Storage))
    .map_err(RiskyError::Pin)?;
    let now = clock();
    Ok((admin(auth, headers, now)?, now))
}

#[cfg(test)]
mod tests;
