//! ADR-013 crew-device pairing and device-key access tokens.
//!
//! - An admin (a `station_admin` credential, or the Station console through
//!   the `oceanmail-device-pairing` tool) creates a one-time pairing code.
//! - A device sends the code and its own Ed25519 public key. The Station
//!   stores public material only: device id, public key, label, permissions.
//! - The device gets short-lived access tokens by signing a fresh Station
//!   challenge. Tokens live only in memory; a Station restart means devices
//!   re-prove possession.
//! - Every request re-reads the device row, so revocation or a permission
//!   change takes effect on the next request, not at token expiry.
//! - Code first, approval after (ADR-013 owner amendment 2026-12-23,
//!   station #769). A code carries no permissions. A newly paired device is
//!   *waiting*: it names the access it wants, and until an admin approves it
//!   it can only read its own waiting state, change its request or cancel.
//!   An admin sets its permissions when approving; `station_admin` only when
//!   the admin names it. A device not approved in time is removed.
//! - The Station's own display (the loopback listener, no sign-in) can make
//!   codes, as can an admin device or the console.
//! - What an approved pairing gets (ADR-013 owner amendment D, station
//!   #770): [`DEFAULT_PAIRING_PERMISSIONS`], mail and the dashboard views of
//!   the accounts signed in on it, are ticked in advance when an admin
//!   approves it. Vessel-wide views and `station_admin` only when the admin
//!   ticks them. The admin can untick a default then or later.

use crate::admin_pin::{check_pin, risky_admin, PinError};
use crate::auth::{private_response, AuthError, LabAuth, RequestContext, StationPermission};
use crate::pairing_pake as pake;
use axum::{
    extract::{ConnectInfo, Path as ApiPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Extension, Json, Router,
};
use ed25519_dalek::{Signature, VerifyingKey};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

/// What an admin's approval gives a pairing unless the admin unticks it
/// (ADR-013 owner amendment D, station #770): mail on the accounts signed
/// in on the device, and those accounts' dashboard views. Never a
/// vessel-wide view or `station_admin`.
pub const DEFAULT_PAIRING_PERMISSIONS: [StationPermission; 2] = [
    StationPermission::PersonalMail,
    StationPermission::OwnDashboard,
];

pub const ACCESS_TOKEN_SECONDS: i64 = 3600;
/// Default lifetime of a pairing code (`OCEANMAIL_PAIRING_CODE_SECONDS`).
pub const PAIRING_CODE_SECONDS: i64 = 300;
/// The longest `OCEANMAIL_PAIRING_CODE_SECONDS` may set. The pairing page
/// keeps a key saved for a code this long (`PENDING_MS` in
/// `pairing_ui/app.js`), so a lost answer can still be resumed.
pub const PAIRING_CODE_SECONDS_MAX: i64 = 3600;
/// Default days a paired device may wait for approval before it is removed
/// (`OCEANMAIL_PAIRING_WAIT_DAYS`).
pub const PAIRING_WAIT_DAYS: i64 = 7;
/// Codes that may be pending (unused, unexpired, not cancelled) at once.
pub const MAX_PENDING_PAIRING_CODES: u32 = 8;
/// Devices that may wait for approval at once.
pub const MAX_WAITING_DEVICES: u32 = 32;
/// Who made a code on the Station's own display (loopback, no sign-in).
pub const STATION_DISPLAY: &str = "station-display";
pub const CHALLENGE_SECONDS: i64 = 60;
/// Failed pairing attempts from one network peer within the window before
/// that peer is refused until the window passes.
pub const PAIR_PEER_FAILURE_LIMIT: u32 = 10;
/// Failed pairing attempts from all peers within the window before every
/// pending code is invalidated (fail closed against distributed guessing).
pub const PAIR_GLOBAL_FAILURE_LIMIT: u32 = 100;
const PAIR_FAILURE_WINDOW: i64 = 600;
const MAX_TOKENS_PER_DEVICE: usize = 8;
/// Outstanding challenges per device. A token request names its challenge,
/// so a new challenge does not cancel one a legitimate device is answering.
const MAX_CHALLENGES_PER_DEVICE: usize = 8;
const TOKEN_DOMAIN: &[u8] = b"oceanmail-station-device-token-v1\0";
/// Crockford base32 without I, L, O, U.
const CODE_ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
const CODE_LEN: usize = 10;
const SLOT_LEN: usize = 2;
/// Exchanges started and not yet finished, across all codes (station #782).
pub const MAX_OPEN_EXCHANGES: usize = 32;

pub fn initialize_device_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS paired_devices (\n\
             device_id TEXT PRIMARY KEY NOT NULL,\n\
             public_key_hex TEXT NOT NULL UNIQUE,\n\
             label TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL,\n\
             pairing_id TEXT NOT NULL,\n\
             paired_at_unix INTEGER NOT NULL,\n\
             revoked_at_unix INTEGER,\n\
             approved_at_unix INTEGER,\n\
             requested_permissions_json TEXT NOT NULL DEFAULT '[]',\n\
             pairing_defaults_v1 INTEGER\n\
         );\n\
         CREATE TABLE IF NOT EXISTS device_pairing_codes (\n\
             pairing_id TEXT PRIMARY KEY NOT NULL,\n\
             code_w TEXT NOT NULL,\n\
             slot TEXT NOT NULL DEFAULT '',\n\
             permissions_json TEXT NOT NULL,\n\
             created_by TEXT NOT NULL,\n\
             created_at_unix INTEGER NOT NULL,\n\
             expires_at_unix INTEGER NOT NULL,\n\
             used_at_unix INTEGER,\n\
             cancelled_at_unix INTEGER\n\
         );\n\
         CREATE TABLE IF NOT EXISTS device_events (\n\
             event_id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             device_id TEXT,\n\
             pairing_id TEXT,\n\
             at_unix INTEGER NOT NULL,\n\
             event_type TEXT NOT NULL,\n\
             actor TEXT NOT NULL,\n\
             detail TEXT\n\
         );",
    )?;
    // Databases from before station #769: every device there was paired
    // with its permissions already set, so it counts as approved.
    add_column(
        connection,
        "paired_devices",
        "approved_at_unix",
        "ALTER TABLE paired_devices ADD COLUMN approved_at_unix INTEGER;\n\
         UPDATE paired_devices SET approved_at_unix = paired_at_unix;",
    )?;
    add_column(
        connection,
        "paired_devices",
        "requested_permissions_json",
        "ALTER TABLE paired_devices ADD COLUMN requested_permissions_json TEXT NOT NULL DEFAULT '[]';",
    )?;
    add_column(
        connection,
        "device_pairing_codes",
        "cancelled_at_unix",
        "ALTER TABLE device_pairing_codes ADD COLUMN cancelled_at_unix INTEGER;",
    )?;
    // Station #782: a code is kept as its SPAKE2 scalar `w`, found by its
    // slot. Codes from before have only a hash: they end here (a code lives
    // minutes, and the Station restarts for the upgrade), and the hashes go.
    add_column(
        connection,
        "device_pairing_codes",
        "code_w",
        "ALTER TABLE device_pairing_codes RENAME COLUMN code_sha256 TO code_w;\n\
         ALTER TABLE device_pairing_codes ADD COLUMN slot TEXT NOT NULL DEFAULT '';\n\
         UPDATE device_pairing_codes SET code_w = '',\n\
         expires_at_unix = MIN(expires_at_unix, created_at_unix);",
    )?;
    // Station #770: before it, an approved device's account grants
    // authorized mail and the account's views by themselves. Such a device
    // keeps them: it gets the pairing defaults once. The column only marks
    // that this was done.
    add_column(
        connection,
        "paired_devices",
        "pairing_defaults_v1",
        "ALTER TABLE paired_devices ADD COLUMN pairing_defaults_v1 INTEGER;\n\
         UPDATE paired_devices SET permissions_json = (\n\
             SELECT json_group_array(value) FROM (\n\
                 SELECT value FROM json_each(paired_devices.permissions_json)\n\
                 UNION SELECT 'personal_mail' UNION SELECT 'own_dashboard'))\n\
         WHERE approved_at_unix IS NOT NULL AND json_valid(permissions_json)\n\
           AND json_type(permissions_json) = 'array';",
    )
}

fn has_column(connection: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let names = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names.iter().any(|name| name == column))
}

/// Run `sql` in one transaction when `table` lacks `column`. Another process
/// may add it first; that is not an error.
fn add_column(
    connection: &Connection,
    table: &str,
    column: &str,
    sql: &str,
) -> rusqlite::Result<()> {
    if has_column(connection, table, column)? {
        return Ok(());
    }
    let result = connection.execute_batch(&format!("BEGIN IMMEDIATE;\n{sql}\nCOMMIT;"));
    if result.is_err() {
        let _ = connection.execute_batch("ROLLBACK;");
        if has_column(connection, table, column)? {
            return Ok(());
        }
    }
    result
}

/// Pairing limits. The two lifetimes are tunable; the caps are not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairingLimits {
    pub code_seconds: i64,
    pub waiting_seconds: i64,
}

impl Default for PairingLimits {
    fn default() -> Self {
        Self {
            code_seconds: PAIRING_CODE_SECONDS,
            waiting_seconds: PAIRING_WAIT_DAYS * 86_400,
        }
    }
}

impl PairingLimits {
    /// `OCEANMAIL_PAIRING_CODE_SECONDS` (60 to 3600) and
    /// `OCEANMAIL_PAIRING_WAIT_DAYS` (1 to 90); unset means the default.
    pub fn from_values(
        code_seconds: Option<&str>,
        wait_days: Option<&str>,
    ) -> Result<Self, String> {
        fn bounded(
            name: &str,
            value: Option<&str>,
            min: i64,
            max: i64,
            default: i64,
        ) -> Result<i64, String> {
            match value {
                None => Ok(default),
                Some(text) => match text.trim().parse::<i64>() {
                    Ok(n) if (min..=max).contains(&n) => Ok(n),
                    _ => Err(format!("{name} must be a whole number from {min} to {max}")),
                },
            }
        }
        Ok(Self {
            code_seconds: bounded(
                "OCEANMAIL_PAIRING_CODE_SECONDS",
                code_seconds,
                60,
                PAIRING_CODE_SECONDS_MAX,
                PAIRING_CODE_SECONDS,
            )?,
            waiting_seconds: bounded(
                "OCEANMAIL_PAIRING_WAIT_DAYS",
                wait_days,
                1,
                90,
                PAIRING_WAIT_DAYS,
            )? * 86_400,
        })
    }

    pub fn from_env() -> Result<Self, String> {
        let code = std::env::var("OCEANMAIL_PAIRING_CODE_SECONDS").ok();
        let wait = std::env::var("OCEANMAIL_PAIRING_WAIT_DAYS").ok();
        Self::from_values(code.as_deref(), wait.as_deref())
    }
}

/// Remove devices that waited past their time without approval.
fn sweep_waiting(connection: &Connection, limits: PairingLimits, now: i64) -> rusqlite::Result<()> {
    let cutoff = now - limits.waiting_seconds;
    let stale: Vec<String> = {
        let mut statement = connection.prepare(
            "SELECT device_id FROM paired_devices\n\
             WHERE approved_at_unix IS NULL AND revoked_at_unix IS NULL AND paired_at_unix <= ?1",
        )?;
        let rows = statement
            .query_map(params![cutoff], |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    for device_id in stale {
        connection.execute(
            "DELETE FROM paired_devices WHERE device_id = ?1 AND approved_at_unix IS NULL",
            params![device_id],
        )?;
        log_event(
            connection,
            Some(&device_id),
            None,
            now,
            "device_waiting_expired",
            "station",
            None,
        )?;
    }
    Ok(())
}

fn open(db_path: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(db_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    initialize_device_schema(&connection)?;
    Ok(connection)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).expect("operating system random source");
    bytes
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex<const N: usize>(value: &str) -> Option<[u8; N]> {
    if value.len() != N * 2 || !value.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Uppercase, drop separators; reject anything outside the alphabet.
pub fn normalize_code(value: &str) -> Option<String> {
    let code: String = value
        .chars()
        .filter(|c| *c != '-' && *c != ' ')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (code.len() == CODE_LEN && code.bytes().all(|c| CODE_ALPHABET.contains(&c))).then_some(code)
}

/// The first two characters of a normalized code: sent in the clear by
/// the exchange so the Station knows which pending code is meant. The other
/// eight (40 bits) are never sent.
fn code_slot(normalized: &str) -> &str {
    &normalized[..SLOT_LEN]
}

/// A slot as a device sends it, normalized, or `None` if no code could
/// have it.
fn normalize_slot(value: &str) -> Option<String> {
    let slot = value.to_ascii_uppercase();
    (slot.len() == SLOT_LEN && slot.bytes().all(|c| CODE_ALPHABET.contains(&c))).then_some(slot)
}

/// Forget the scalar of every code that was cancelled or whose lifetime is
/// over: it is worth what the code is, and nothing needs it any more.
fn forget_spent_codes(connection: &Connection, now: i64) -> rusqlite::Result<()> {
    connection.execute(
        "UPDATE device_pairing_codes SET code_w = ''\n\
         WHERE code_w != '' AND (cancelled_at_unix IS NOT NULL OR expires_at_unix <= ?1)",
        params![now],
    )?;
    Ok(())
}

fn new_code() -> String {
    // 32-symbol alphabet: the low 5 bits of each random byte are uniform.
    let raw: [u8; CODE_LEN] = random_bytes();
    raw.iter()
        .map(|b| CODE_ALPHABET[(b & 0x1f) as usize] as char)
        .collect()
}

fn display_code(code: &str) -> String {
    format!("{}-{}", &code[..5], &code[5..])
}

/// Fingerprint an admin compares with the one the device shows: SHA-256 of
/// the raw 32-byte Ed25519 public key, lowercase hex, in 16 groups of four
/// separated by spaces. `None` if the stored key is not 64 hex characters.
pub fn key_fingerprint(public_key_hex: &str) -> Option<String> {
    Some(fingerprint_of(&unhex(
        &public_key_hex.to_ascii_lowercase(),
    )?))
}

/// `key_fingerprint` of a key already in raw form; cannot fail.
fn fingerprint_of(key: &[u8; 32]) -> String {
    hex(&Sha256::digest(key))
        .as_bytes()
        .chunks(4)
        .map(|group| std::str::from_utf8(group).expect("hex is ASCII"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// The Station listener that accepted a request. `main.rs` adds it to each
/// listener's router as an `Extension`, so the pairing source comes from the
/// listener itself and not from the peer address (station #192).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerKind {
    /// The plain-HTTP listener (`OCEANMAIL_BIND`, loopback only).
    Loopback,
    /// The TLS LAN listener (`OCEANMAIL_LAN_TLS_BIND`).
    LanTls,
}

/// Where a pairing request came from: a Station listener and the peer that
/// connected to it, or a caller in this process (tests) with neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairOrigin {
    listener: Option<ListenerKind>,
    peer: Option<IpAddr>,
}

impl PairOrigin {
    /// A caller in this process with no network peer.
    pub const IN_PROCESS: Self = Self {
        listener: None,
        peer: None,
    };

    /// A request a listener accepted. The peer is canonicalised once here
    /// (an IPv4-mapped IPv6 address becomes IPv4), so the lockout key and the
    /// `device_paired` record agree on dual-stack binds.
    pub fn network(listener: ListenerKind, peer: IpAddr) -> Self {
        Self {
            listener: Some(listener),
            peer: Some(peer.to_canonical()),
        }
    }

    fn source(self) -> &'static str {
        match self.listener {
            None => "in_process",
            Some(ListenerKind::Loopback) => "loopback",
            Some(ListenerKind::LanTls) => "lan_tls",
        }
    }
}

fn valid_label(label: &str) -> bool {
    !label.trim().is_empty() && label.len() <= 64 && !label.chars().any(char::is_control)
}

pub(crate) fn log_event(
    connection: &Connection,
    device_id: Option<&str>,
    pairing_id: Option<&str>,
    at: i64,
    event_type: &str,
    actor: &str,
    detail: Option<&str>,
) -> rusqlite::Result<()> {
    connection.execute(
        "INSERT INTO device_events(device_id, pairing_id, at_unix, event_type, actor, detail)\n\
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![device_id, pairing_id, at, event_type, actor, detail],
    )?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct PairingCode {
    pub pairing_id: String,
    /// Shown once, to whoever made it. The Station keeps only its SPAKE2
    /// scalar, for the code's lifetime (station #782).
    pub code: String,
    pub expires_at_unix: i64,
    /// SHA-256 of the Station CA the device must pin (TLS LAN listener).
    pub ca_sha256: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CodeError {
    /// `MAX_PENDING_PAIRING_CODES` are already pending.
    Busy,
    Storage,
}

impl From<rusqlite::Error> for CodeError {
    fn from(_: rusqlite::Error) -> Self {
        CodeError::Storage
    }
}

/// Create a one-time code. It carries no permissions: the device asks for
/// access once paired, and an admin approves it (station #769). Used by the
/// Station display, the admin API and the console tool.
pub fn create_pairing_code(
    db_path: &Path,
    created_by: &str,
    now: i64,
    limits: PairingLimits,
) -> Result<PairingCode, CodeError> {
    let mut connection = open(db_path)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let pending: u32 = tx.query_row(
        "SELECT COUNT(*) FROM device_pairing_codes\n\
         WHERE used_at_unix IS NULL AND cancelled_at_unix IS NULL AND expires_at_unix > ?1",
        params![now],
        |row| row.get(0),
    )?;
    if pending >= MAX_PENDING_PAIRING_CODES {
        return Err(CodeError::Busy);
    }
    forget_spent_codes(&tx, now)?;
    // No two live codes share a slot (station #782). At most a few dozen
    // of the 1024 slots are taken, so this ends after a try or two.
    let code = loop {
        let code = new_code();
        let taken: bool = tx
            .query_row(
                "SELECT 1 FROM device_pairing_codes WHERE slot = ?1 AND code_w != ''",
                params![code_slot(&code)],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !taken {
            break code;
        }
    };
    let pairing_id = uuid::Uuid::new_v4().to_string();
    let expires = now + limits.code_seconds;
    let w = hex(&pake::scalar_be(&pake::code_scalar(&code)));
    tx.execute(
        "INSERT INTO device_pairing_codes(pairing_id, code_w, slot, permissions_json, created_by,\n\
         created_at_unix, expires_at_unix) VALUES (?1, ?2, ?3, '[]', ?4, ?5, ?6)",
        params![pairing_id, w, code_slot(&code), created_by, now, expires],
    )?;
    log_event(
        &tx,
        None,
        Some(&pairing_id),
        now,
        "pairing_code_created",
        created_by,
        None,
    )?;
    tx.commit()?;
    Ok(PairingCode {
        pairing_id,
        code: display_code(&code),
        expires_at_unix: expires,
        ca_sha256: None,
    })
}

/// What has become of a code, for whoever shows it: `waiting_for_device`,
/// `paired` (with the device's name, which the display shows beside the
/// code), `cancelled` or `expired`. `None` for an unknown pairing id.
pub fn pairing_code_status(
    db_path: &Path,
    pairing_id: &str,
    now: i64,
) -> rusqlite::Result<Option<serde_json::Value>> {
    let connection = open(db_path)?;
    /// expires, used, cancelled, device id, device label
    type CodeRow = (
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
        Option<String>,
    );
    let row: Option<CodeRow> = connection
        .query_row(
            "SELECT c.expires_at_unix, c.used_at_unix, c.cancelled_at_unix, d.device_id, d.label\n\
             FROM device_pairing_codes c LEFT JOIN paired_devices d ON d.pairing_id = c.pairing_id\n\
             WHERE c.pairing_id = ?1",
            params![pairing_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .optional()?;
    Ok(row.map(|(expires, used, cancelled, device_id, label)| {
        let state = if used.is_some() {
            "paired"
        } else if cancelled.is_some() {
            "cancelled"
        } else if expires <= now {
            "expired"
        } else {
            "waiting_for_device"
        };
        json!({
            "pairing_id": pairing_id,
            "state": state,
            "expires_at_unix": expires,
            "device_id": device_id,
            "device_label": label,
        })
    }))
}

/// Cancel a pending code. False if it was already used, cancelled or expired.
pub fn cancel_pairing_code(
    db_path: &Path,
    pairing_id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let connection = open(db_path)?;
    let changed = connection.execute(
        "UPDATE device_pairing_codes SET cancelled_at_unix = ?2, expires_at_unix = ?2, code_w = ''\n\
         WHERE pairing_id = ?1 AND used_at_unix IS NULL AND cancelled_at_unix IS NULL\n\
         AND expires_at_unix > ?2",
        params![pairing_id, now],
    )?;
    if changed > 0 {
        log_event(
            &connection,
            None,
            Some(pairing_id),
            now,
            "pairing_code_cancelled",
            actor,
            None,
        )?;
    }
    Ok(changed > 0)
}

fn dedup(permissions: &[StationPermission]) -> Vec<StationPermission> {
    let mut out: Vec<StationPermission> = Vec::new();
    for p in permissions {
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DeviceRecord {
    pub device_id: String,
    pub public_key_hex: String,
    pub label: String,
    pub permissions: Vec<StationPermission>,
    pub paired_at_unix: i64,
    pub revoked_at_unix: Option<i64>,
    /// `None` while the device waits for an admin (station #769).
    pub approved_at_unix: Option<i64>,
    /// The access the device asked for. It grants nothing by itself.
    pub requested_permissions: Vec<StationPermission>,
}

impl DeviceRecord {
    pub fn waiting(&self) -> bool {
        self.approved_at_unix.is_none()
    }
}

fn row_to_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<(DeviceRecord, String)> {
    let permissions_json: String = row.get(3)?;
    let requested_json: String = row.get(7)?;
    Ok((
        DeviceRecord {
            device_id: row.get(0)?,
            public_key_hex: row.get(1)?,
            label: row.get(2)?,
            permissions: Vec::new(),
            paired_at_unix: row.get(4)?,
            revoked_at_unix: row.get(5)?,
            approved_at_unix: row.get(6)?,
            // A request that does not parse asks for nothing.
            requested_permissions: serde_json::from_str(&requested_json).unwrap_or_default(),
        },
        permissions_json,
    ))
}

fn finish_device((mut device, json): (DeviceRecord, String)) -> Option<DeviceRecord> {
    // Unparseable stored permissions fail closed (device unusable), never open.
    device.permissions = serde_json::from_str(&json).ok()?;
    Some(device)
}

const DEVICE_COLUMNS: &str = "device_id, public_key_hex, label, permissions_json, paired_at_unix, \
     revoked_at_unix, approved_at_unix, requested_permissions_json";
/// Columns of `DEVICE_COLUMNS`; the next index is free for a query's own.
const DEVICE_COLUMN_COUNT: usize = 8;

/// A code that can still pair or resume: not cancelled, within its
/// lifetime, scalar kept. Found by its slot; no two such codes share one.
struct LiveCode {
    pairing_id: String,
    created_by: String,
    w: [u8; 32],
    used: bool,
    expires_at_unix: i64,
}

fn live_code(
    connection: &Connection,
    column: &str,
    value: &str,
    now: i64,
) -> Result<Option<LiveCode>, PairError> {
    let row: Option<(String, String, String, Option<i64>, i64)> = connection
        .query_row(
            &format!(
                "SELECT pairing_id, created_by, code_w, used_at_unix, expires_at_unix\n\
                 FROM device_pairing_codes WHERE {column} = ?1 AND code_w != ''\n\
                 AND cancelled_at_unix IS NULL AND expires_at_unix > ?2"
            ),
            params![value, now],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(|_| PairError::Storage)?;
    let Some((pairing_id, created_by, w, used, expires_at_unix)) = row else {
        return Ok(None);
    };
    Ok(Some(LiveCode {
        pairing_id,
        created_by,
        w: unhex(&w).ok_or(PairError::Storage)?,
        used: used.is_some(),
        expires_at_unix,
    }))
}

/// The live device the pairing `pairing_id` made for `key_hex`, if any
/// (station #146). A revoked device is never resumed.
fn resumed_pairing(
    tx: &rusqlite::Transaction<'_>,
    pairing_id: &str,
    key_hex: &str,
) -> Result<Option<DeviceRecord>, PairError> {
    let row = tx
        .query_row(
            &format!(
                "SELECT {DEVICE_COLUMNS} FROM paired_devices\n\
                 WHERE pairing_id = ?1 AND public_key_hex = ?2 AND revoked_at_unix IS NULL"
            ),
            params![pairing_id, key_hex],
            row_to_device,
        )
        .optional()
        .map_err(|_| PairError::Storage)?;
    // Stored permissions that do not parse fail closed, as for any device.
    match row {
        None => Ok(None),
        Some(row) => finish_device(row).map(Some).ok_or(PairError::Storage),
    }
}

/// Log a resumed pairing and commit, returning the device it resumed.
fn commit_resume(
    tx: rusqlite::Transaction<'_>,
    device: DeviceRecord,
    origin: PairOrigin,
    method: &str,
    now: i64,
) -> Result<DeviceRecord, PairError> {
    log_event(
        &tx,
        Some(&device.device_id),
        None,
        now,
        "device_pair_resumed",
        "pairing_code",
        Some(&json!({ "source": origin.source(), "method": method }).to_string()),
    )
    .map_err(|_| PairError::Storage)?;
    tx.commit().map_err(|_| PairError::Storage)?;
    Ok(device)
}

pub fn load_device(db_path: &Path, device_id: &str) -> rusqlite::Result<Option<DeviceRecord>> {
    let connection = open(db_path)?;
    let row = connection
        .query_row(
            &format!("SELECT {DEVICE_COLUMNS} FROM paired_devices WHERE device_id = ?1"),
            params![device_id],
            row_to_device,
        )
        .optional()?;
    Ok(row.and_then(finish_device))
}

pub fn list_devices(db_path: &Path) -> rusqlite::Result<Vec<DeviceRecord>> {
    let connection = open(db_path)?;
    let mut statement = connection.prepare(&format!(
        "SELECT {DEVICE_COLUMNS} FROM paired_devices ORDER BY paired_at_unix, device_id"
    ))?;
    let rows = statement
        .query_map([], row_to_device)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows.into_iter().filter_map(finish_device).collect())
}

/// Every device as an admin sees it, for `GET /api/v1/devices` and the
/// console `list`: the device record plus
/// - `key_fingerprint`, `null` when the stored key does not parse;
/// - `pairing`: `source`, `peer` and `code_created_by` from the device's
///   `device_paired` event, `null` when there is none with a `source`
///   (devices paired before station #141).
///
/// Unlike `list_devices`, a device whose stored permissions do not parse is
/// listed, with `"permissions": null`. It stays unusable: `load_device`, and
/// so every token and request check, still refuses it.
pub fn list_devices_with_fingerprints(db_path: &Path) -> rusqlite::Result<Vec<serde_json::Value>> {
    let connection = open(db_path)?;
    let mut statement = connection.prepare(&format!(
        "SELECT {DEVICE_COLUMNS},\n\
         (SELECT detail FROM device_events AS e\n\
          WHERE e.device_id = d.device_id AND e.event_type = 'device_paired'\n\
          ORDER BY e.event_id LIMIT 1)\n\
         FROM paired_devices AS d ORDER BY paired_at_unix, device_id"
    ))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row_to_device(row)?,
                row.get::<_, Option<String>>(DEVICE_COLUMN_COUNT)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|((device, permissions_json), paired_detail)| {
            let permissions: Option<Vec<StationPermission>> =
                serde_json::from_str(&permissions_json).ok();
            let mut value = serde_json::to_value(&device).expect("device record serializes");
            value["permissions"] = json!(permissions);
            value["key_fingerprint"] = json!(key_fingerprint(&device.public_key_hex));
            value["pairing"] = pairing_record(paired_detail.as_deref());
            value
        })
        .collect())
}

/// The pairing source fields of a `device_paired` event's detail, or `null`.
fn pairing_record(detail: Option<&str>) -> serde_json::Value {
    let Some(detail) = detail.and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
    else {
        return serde_json::Value::Null;
    };
    if !detail["source"].is_string() {
        return serde_json::Value::Null;
    }
    json!({
        "source": detail["source"],
        "peer": detail["peer"],
        "code_created_by": detail["code_created_by"],
    })
}

pub fn revoke_device(
    db_path: &Path,
    device_id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let mut connection = open(db_path)?;
    // Revocation, grant removal and the event are one transaction.
    let connection = connection.transaction()?;
    let changed = connection.execute(
        "UPDATE paired_devices SET revoked_at_unix = ?2\n\
         WHERE device_id = ?1 AND revoked_at_unix IS NULL",
        params![device_id, now],
    )?;
    if changed > 0 {
        // A revoked device keeps no account grants.
        crate::account_grants::initialize_account_grant_schema(&connection)?;
        connection.execute(
            "DELETE FROM device_account_grants WHERE device_id = ?1",
            params![device_id],
        )?;
        log_event(
            &connection,
            Some(device_id),
            None,
            now,
            "device_revoked",
            actor,
            None,
        )?;
    }
    connection.commit()?;
    Ok(changed > 0)
}

pub fn set_device_permissions(
    db_path: &Path,
    device_id: &str,
    permissions: &[StationPermission],
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let connection = open(db_path)?;
    let permissions = dedup(permissions);
    let json = serde_json::to_string(&permissions).expect("permissions serialize");
    let changed = connection.execute(
        "UPDATE paired_devices SET permissions_json = ?2\n\
         WHERE device_id = ?1 AND revoked_at_unix IS NULL AND approved_at_unix IS NOT NULL",
        params![device_id, json],
    )?;
    if changed > 0 {
        log_event(
            &connection,
            Some(device_id),
            None,
            now,
            "device_permissions_set",
            actor,
            Some(&json),
        )?;
    }
    Ok(changed > 0)
}

/// Devices waiting for approval, oldest first, as an admin sees them:
/// name, requested access, key fingerprint, pairing record and when the
/// device will be removed if nobody approves it. Stale ones are removed
/// first.
pub fn list_waiting_devices(
    db_path: &Path,
    limits: PairingLimits,
    now: i64,
) -> rusqlite::Result<Vec<serde_json::Value>> {
    let connection = open(db_path)?;
    sweep_waiting(&connection, limits, now)?;
    let mut statement = connection.prepare(&format!(
        "SELECT {DEVICE_COLUMNS},\n\
         (SELECT detail FROM device_events AS e\n\
          WHERE e.device_id = d.device_id AND e.event_type = 'device_paired'\n\
          ORDER BY e.event_id LIMIT 1)\n\
         FROM paired_devices AS d\n\
         WHERE approved_at_unix IS NULL AND revoked_at_unix IS NULL\n\
         ORDER BY paired_at_unix, device_id"
    ))?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row_to_device(row)?,
                row.get::<_, Option<String>>(DEVICE_COLUMN_COUNT)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .map(|((device, _), paired_detail)| {
            json!({
                "device_id": device.device_id,
                "label": device.label,
                "requested_permissions": device.requested_permissions,
                // Ticked in advance on the approval screen (station #770).
                "default_permissions": DEFAULT_PAIRING_PERMISSIONS,
                "paired_at_unix": device.paired_at_unix,
                "removed_at_unix": device.paired_at_unix + limits.waiting_seconds,
                "key_fingerprint": key_fingerprint(&device.public_key_hex),
                "pairing": pairing_record(paired_detail.as_deref()),
            })
        })
        .collect())
}

/// Approve a waiting device with the permissions the admin set. These need
/// not match the request: `station_admin` is given only when named here.
/// An approval that names none gives [`DEFAULT_PAIRING_PERMISSIONS`] (see
/// the `approve` route); an empty list gives nothing.
/// False if the device is not waiting (unknown, approved, revoked or past
/// its waiting time).
pub fn approve_device(
    db_path: &Path,
    device_id: &str,
    permissions: &[StationPermission],
    actor: &str,
    limits: PairingLimits,
    now: i64,
) -> rusqlite::Result<bool> {
    let connection = open(db_path)?;
    sweep_waiting(&connection, limits, now)?;
    let permissions = dedup(permissions);
    let json = serde_json::to_string(&permissions).expect("permissions serialize");
    let changed = connection.execute(
        "UPDATE paired_devices SET permissions_json = ?2, approved_at_unix = ?3\n\
         WHERE device_id = ?1 AND approved_at_unix IS NULL AND revoked_at_unix IS NULL",
        params![device_id, json, now],
    )?;
    if changed > 0 {
        log_event(
            &connection,
            Some(device_id),
            None,
            now,
            "device_approved",
            actor,
            Some(&json),
        )?;
    }
    Ok(changed > 0)
}

/// Remove a waiting device and its pairing: by an admin who refuses it
/// (`device_refused`), or by the device itself (`device_pairing_withdrawn`).
fn remove_waiting(
    db_path: &Path,
    device_id: &str,
    event_type: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let connection = open(db_path)?;
    let changed = connection.execute(
        "DELETE FROM paired_devices\n\
         WHERE device_id = ?1 AND approved_at_unix IS NULL AND revoked_at_unix IS NULL",
        params![device_id],
    )?;
    if changed > 0 {
        log_event(
            &connection,
            Some(device_id),
            None,
            now,
            event_type,
            actor,
            None,
        )?;
    }
    Ok(changed > 0)
}

/// An admin refuses a waiting device: its pairing is removed.
pub fn refuse_device(
    db_path: &Path,
    device_id: &str,
    actor: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    remove_waiting(db_path, device_id, "device_refused", actor, now)
}

/// A waiting device withdraws its own pairing.
pub fn withdraw_waiting_device(
    db_path: &Path,
    device_id: &str,
    now: i64,
) -> rusqlite::Result<bool> {
    let actor = format!("device:{device_id}");
    remove_waiting(db_path, device_id, "device_pairing_withdrawn", &actor, now)
}

/// A waiting device names (or changes) the access it wants. False once it
/// is no longer waiting.
pub fn request_access(
    db_path: &Path,
    device_id: &str,
    permissions: &[StationPermission],
    now: i64,
) -> rusqlite::Result<bool> {
    let connection = open(db_path)?;
    let permissions = dedup(permissions);
    let json = serde_json::to_string(&permissions).expect("permissions serialize");
    let changed = connection.execute(
        "UPDATE paired_devices SET requested_permissions_json = ?2\n\
         WHERE device_id = ?1 AND approved_at_unix IS NULL AND revoked_at_unix IS NULL",
        params![device_id, json],
    )?;
    if changed > 0 {
        log_event(
            &connection,
            Some(device_id),
            None,
            now,
            "device_access_requested",
            &format!("device:{device_id}"),
            Some(&json),
        )?;
    }
    Ok(changed > 0)
}

#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    Rejected,
    Invalid,
    /// `MAX_WAITING_DEVICES` already wait for approval; the code stays usable.
    Busy,
    Storage,
}

#[derive(Default)]
struct Ephemeral {
    /// device_id -> outstanding (challenge, expires), oldest first
    challenges: HashMap<String, Vec<([u8; 32], i64)>>,
    /// token -> (device_id, expires)
    tokens: Vec<([u8; 32], String, i64)>,
    /// (peer, time) of failed pairing attempts; None = in-process caller
    pair_failures: Vec<(Option<IpAddr>, i64)>,
    /// Exchanges started and not finished, oldest first (station #782).
    exchanges: Vec<OpenExchange>,
}

/// A started exchange: what the device's `cA` must be, and what to pair.
struct OpenExchange {
    exchange_id: [u8; 16],
    pairing_id: String,
    key: [u8; 32],
    label: String,
    c_a: [u8; 32],
    c_b: [u8; 32],
    /// The code's own end: an exchange lives no longer than its code.
    expires_at_unix: i64,
}

/// The Station's answer to the first step of the exchange.
#[derive(Debug, Serialize)]
pub struct ExchangeStarted {
    pub exchange_id: String,
    pub pairing_id: String,
    /// The Station's share, 64 hex.
    #[serde(rename = "pB")]
    pub p_b: String,
}

/// A device key (64 hex, a valid Ed25519 key that is not weak) and a label.
fn valid_key(public_key_hex: &str, label: &str) -> Result<[u8; 32], PairError> {
    let key_bytes: [u8; 32] =
        unhex(&public_key_hex.to_ascii_lowercase()).ok_or(PairError::Invalid)?;
    let key = VerifyingKey::from_bytes(&key_bytes).map_err(|_| PairError::Invalid)?;
    if key.is_weak() || !valid_label(label) {
        return Err(PairError::Invalid);
    }
    Ok(key_bytes)
}

#[derive(Clone)]
pub struct DeviceRegistry {
    db_path: PathBuf,
    station_id: String,
    limits: PairingLimits,
    ephemeral: Arc<Mutex<Ephemeral>>,
    /// Held while one administrator PIN is checked and counted (station
    /// #876). Both listeners share this registry, so they share the lock.
    pin_check: Arc<Mutex<()>>,
}

/// The signed message: domain || station_id || 0 || device_id || 0 || challenge.
pub fn token_message(station_id: &str, device_id: &str, challenge: &[u8; 32]) -> Vec<u8> {
    let mut message = TOKEN_DOMAIN.to_vec();
    message.extend_from_slice(station_id.as_bytes());
    message.push(0);
    message.extend_from_slice(device_id.as_bytes());
    message.push(0);
    message.extend_from_slice(challenge);
    message
}

impl DeviceRegistry {
    pub fn new(db_path: PathBuf, station_id: String) -> rusqlite::Result<Self> {
        open(&db_path)?;
        Ok(Self {
            db_path,
            station_id,
            limits: PairingLimits::default(),
            ephemeral: Arc::new(Mutex::new(Ephemeral::default())),
            pin_check: Arc::new(Mutex::new(())),
        })
    }

    /// [`check_pin`], one at a time. Blocks for as long as the hash takes.
    pub(crate) fn check_admin_pin(
        &self,
        pin: Option<&str>,
        device_id: &str,
        actor: &str,
        now: i64,
    ) -> Result<(), PinError> {
        let _one = self.pin_check.lock().unwrap_or_else(|e| e.into_inner());
        check_pin(&self.db_path, pin, device_id, actor, now)
    }

    pub fn with_limits(mut self, limits: PairingLimits) -> Self {
        self.limits = limits;
        self
    }

    pub fn limits(&self) -> PairingLimits {
        self.limits
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Ephemeral> {
        // A poisoned lock only means another request panicked; the data is
        // still a consistent set of independent entries.
        self.ephemeral.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn peer_failures(eph: &Ephemeral, peer: Option<IpAddr>) -> u32 {
        eph.pair_failures.iter().filter(|(p, _)| *p == peer).count() as u32
    }

    /// True if this peer has used up its failed attempts for the window.
    fn peer_locked(&self, peer: Option<IpAddr>, now: i64) -> bool {
        let mut eph = self.lock();
        eph.pair_failures
            .retain(|(_, t)| now - *t < PAIR_FAILURE_WINDOW);
        Self::peer_failures(&eph, peer) >= PAIR_PEER_FAILURE_LIMIT
    }

    fn note_pair_failure(
        &self,
        connection: &Connection,
        peer: Option<IpAddr>,
        now: i64,
    ) -> rusqlite::Result<()> {
        let (peer_tripped, global_tripped) = {
            let mut eph = self.lock();
            eph.pair_failures
                .retain(|(_, t)| now - *t < PAIR_FAILURE_WINDOW);
            eph.pair_failures.push((peer, now));
            let peer_tripped = Self::peer_failures(&eph, peer) == PAIR_PEER_FAILURE_LIMIT;
            let global_tripped = eph.pair_failures.len() as u32 >= PAIR_GLOBAL_FAILURE_LIMIT;
            if global_tripped {
                eph.pair_failures.clear();
            }
            (peer_tripped, global_tripped)
        };
        if peer_tripped {
            let detail = peer.map(|p| p.to_string());
            log_event(
                connection,
                None,
                None,
                now,
                "pairing_peer_locked_out",
                "station",
                detail.as_deref(),
            )?;
        }
        if global_tripped {
            connection.execute(
                "UPDATE device_pairing_codes SET expires_at_unix = ?1\n\
                 WHERE used_at_unix IS NULL AND expires_at_unix > ?1",
                params![now],
            )?;
            log_event(
                connection,
                None,
                None,
                now,
                "pending_codes_invalidated_after_failures",
                "station",
                None,
            )?;
        }
        Ok(())
    }

    /// The browser pairing page's way (station #782): the code itself, in
    /// TLS. The page comes from the Station it pairs with, so it cannot
    /// prove that Station by itself; native clients use [`Self::pair_start`]
    /// and [`Self::pair_finish`].
    pub fn pair(
        &self,
        origin: PairOrigin,
        code: &str,
        public_key_hex: &str,
        label: &str,
        now: i64,
    ) -> Result<DeviceRecord, PairError> {
        let key_bytes = valid_key(public_key_hex, label)?;
        let peer = origin.peer;
        // A locked-out peer may still resume a pairing it already made
        // (station #146): the lockout stops guessing new codes, and a resume
        // needs a used code and the key it was used with. Nothing else gets
        // through, and a miss while locked counts no further failure.
        let locked = self.peer_locked(peer, now);
        let mut connection = open(&self.db_path).map_err(|_| PairError::Storage)?;
        forget_spent_codes(&connection, now).map_err(|_| PairError::Storage)?;
        // Read the code inside the write transaction: two requests with one
        // code must not both see it unused (Codex P2 on #821).
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| PairError::Storage)?;
        let proven = match normalize_code(code) {
            None => None,
            Some(normalized) => {
                let w = pake::scalar_be(&pake::code_scalar(&normalized));
                live_code(&tx, "slot", code_slot(&normalized), now)?
                    .filter(|live| bool::from(live.w.ct_eq(&w)))
            }
        };
        let Some(live) = proven else {
            drop(tx);
            return self.rejected(&connection, locked, peer, now);
        };
        let result = self.complete(
            tx,
            &live,
            &key_bytes,
            label,
            origin,
            locked,
            "browser_code",
            now,
        );
        match result {
            Err(PairError::Rejected) => self.rejected(&connection, locked, peer, now),
            other => other,
        }
    }

    /// Count a failed attempt (unless the peer is already locked out) and
    /// refuse it. Wrong, used and expired codes are indistinguishable.
    fn rejected<T>(
        &self,
        connection: &Connection,
        locked: bool,
        peer: Option<IpAddr>,
        now: i64,
    ) -> Result<T, PairError> {
        if !locked {
            self.note_pair_failure(connection, peer, now)
                .map_err(|_| PairError::Storage)?;
        }
        Err(PairError::Rejected)
    }

    /// The first step of the exchange (station #782): the device names the
    /// code by its slot and sends its share `pA`; the Station answers with
    /// its share `pB` and the pairing id. Nothing is paired yet. An unknown
    /// slot and a refused point count as failed attempts.
    #[allow(clippy::too_many_arguments)]
    pub fn pair_start(
        &self,
        origin: PairOrigin,
        slot: &str,
        public_key_hex: &str,
        label: &str,
        p_a_hex: &str,
        ca_sha256: &[u8; 32],
        now: i64,
    ) -> Result<ExchangeStarted, PairError> {
        let key_bytes = valid_key(public_key_hex, label)?;
        let peer = origin.peer;
        let locked = self.peer_locked(peer, now);
        let connection = open(&self.db_path).map_err(|_| PairError::Storage)?;
        forget_spent_codes(&connection, now).map_err(|_| PairError::Storage)?;
        let p_a: Option<[u8; 32]> =
            unhex(&p_a_hex.to_ascii_lowercase()).filter(|p| pake::decode_point(p).is_some());
        let live = match (normalize_slot(slot), p_a) {
            (Some(slot), Some(_)) => live_code(&connection, "slot", &slot, now)?,
            _ => None,
        };
        let (Some(live), Some(p_a)) = (live, p_a) else {
            return self.rejected(&connection, locked, peer, now);
        };
        let w = pake::scalar_from_be(&live.w).ok_or(PairError::Storage)?;
        let secret = pake::random_scalar();
        let p_b = pake::share(pake::Role::Station, &secret, &w);
        // The AAD has the label as the device sent it; it is trimmed when
        // stored.
        let label = label.to_string();
        let keys = pake::Exchange {
            role: pake::Role::Station,
            secret: &secret,
            w: &w,
            device_key: &key_bytes,
            ca_sha256,
            p_a: &p_a,
            p_b: &p_b,
            aad: &pake::aad(&live.pairing_id, &label),
        }
        .keys()
        .ok_or(PairError::Storage)?;
        let exchange_id: [u8; 16] = random_bytes();
        let mut eph = self.lock();
        eph.exchanges.retain(|e| e.expires_at_unix > now);
        if eph.exchanges.len() >= MAX_OPEN_EXCHANGES {
            eph.exchanges.remove(0);
        }
        eph.exchanges.push(OpenExchange {
            exchange_id,
            pairing_id: live.pairing_id.clone(),
            key: key_bytes,
            label,
            c_a: keys.c_a,
            c_b: keys.c_b,
            expires_at_unix: live.expires_at_unix,
        });
        Ok(ExchangeStarted {
            exchange_id: hex(&exchange_id),
            pairing_id: live.pairing_id,
            p_b: hex(&p_b),
        })
    }

    /// The second step: the device's confirmation `cA`. Only when it checks
    /// out is the device paired (or its pairing resumed), and only then does
    /// the Station give its own confirmation `cB`. An exchange takes one
    /// `cA`; a wrong one, or an unknown exchange, counts as a failed attempt.
    pub fn pair_finish(
        &self,
        origin: PairOrigin,
        exchange_id_hex: &str,
        c_a_hex: &str,
        now: i64,
    ) -> Result<(DeviceRecord, [u8; 32]), PairError> {
        let peer = origin.peer;
        let locked = self.peer_locked(peer, now);
        let mut connection = open(&self.db_path).map_err(|_| PairError::Storage)?;
        forget_spent_codes(&connection, now).map_err(|_| PairError::Storage)?;
        let exchange = {
            let id: Option<[u8; 16]> = unhex(&exchange_id_hex.to_ascii_lowercase());
            let mut eph = self.lock();
            eph.exchanges.retain(|e| e.expires_at_unix > now);
            id.and_then(|id| {
                let index = eph
                    .exchanges
                    .iter()
                    .position(|e| bool::from(e.exchange_id.ct_eq(&id)))?;
                Some(eph.exchanges.remove(index))
            })
        };
        let c_a: Option<[u8; 32]> = unhex(&c_a_hex.to_ascii_lowercase());
        let Some(exchange) =
            exchange.filter(|e| c_a.is_some_and(|c_a| pake::confirmation_matches(&e.c_a, &c_a)))
        else {
            return self.rejected(&connection, locked, peer, now);
        };
        // The device knows the code. The code may have been cancelled, or
        // ended by the failure cap, since the exchange started.
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| PairError::Storage)?;
        let Some(live) = live_code(&tx, "pairing_id", &exchange.pairing_id, now)? else {
            return Err(PairError::Rejected);
        };
        let result = self.complete(
            tx,
            &live,
            &exchange.key,
            &exchange.label,
            origin,
            locked,
            "spake2",
            now,
        );
        match result {
            Ok(device) => Ok((device, exchange.c_b)),
            Err(PairError::Rejected) => self.rejected(&connection, locked, peer, now),
            Err(other) => Err(other),
        }
    }

    /// Pair `key` with a code its sender has proven, or resume the pairing
    /// that code already made for this key. A used code with another key is
    /// `Rejected`, and so is a new pairing from a locked-out peer.
    #[allow(clippy::too_many_arguments)]
    fn complete(
        &self,
        tx: rusqlite::Transaction<'_>,
        live: &LiveCode,
        key_bytes: &[u8; 32],
        label: &str,
        origin: PairOrigin,
        locked: bool,
        method: &str,
        now: i64,
    ) -> Result<DeviceRecord, PairError> {
        let key_hex = hex(key_bytes);
        let pairing_id = &live.pairing_id;
        if live.used {
            // Station #146: the browser stores its key before it pairs, so a
            // device whose answer was lost (or whose browser could not save
            // the device id) asks again with the same code and the same key.
            // While the code is still within its lifetime, that gets the
            // device the code already made, not a refusal.
            return match resumed_pairing(&tx, pairing_id, &key_hex)? {
                Some(device) => commit_resume(tx, device, origin, method, now),
                None => Err(PairError::Rejected),
            };
        }
        if locked {
            return Err(PairError::Rejected);
        }
        // Remove devices past their waiting time first: one of them may hold
        // this key, and it must not block pairing again (Codex P2 on #785).
        sweep_waiting(&tx, self.limits, now).map_err(|_| PairError::Storage)?;
        let duplicate: bool = tx
            .query_row(
                "SELECT 1 FROM paired_devices WHERE public_key_hex = ?1",
                params![key_hex],
                |_| Ok(()),
            )
            .optional()
            .map_err(|_| PairError::Storage)?
            .is_some();
        if duplicate {
            return Err(PairError::Invalid);
        }
        // A new device waits for approval; cap how many may wait. A full
        // queue leaves the code usable once an admin has caught up.
        let waiting: u32 = tx
            .query_row(
                "SELECT COUNT(*) FROM paired_devices\n\
                 WHERE approved_at_unix IS NULL AND revoked_at_unix IS NULL",
                [],
                |row| row.get(0),
            )
            .map_err(|_| PairError::Storage)?;
        if waiting >= MAX_WAITING_DEVICES {
            tx.commit().map_err(|_| PairError::Storage)?;
            return Err(PairError::Busy);
        }
        let device_id = uuid::Uuid::new_v4().to_string();
        // Callers read `live` in this transaction; the guard keeps a code
        // single use even if one did not.
        let claimed = tx
            .execute(
                "UPDATE device_pairing_codes SET used_at_unix = ?2\n\
                 WHERE pairing_id = ?1 AND used_at_unix IS NULL",
                params![pairing_id, now],
            )
            .map_err(|_| PairError::Storage)?;
        if claimed != 1 {
            return Err(PairError::Rejected);
        }
        tx.execute(
            "INSERT INTO paired_devices(device_id, public_key_hex, label, permissions_json,\n\
             pairing_id, paired_at_unix) VALUES (?1, ?2, ?3, '[]', ?4, ?5)",
            params![device_id, key_hex, label.trim(), pairing_id, now],
        )
        .map_err(|_| PairError::Storage)?;
        // Which key was paired, how, where the request came from, and who
        // made the code (`station-console` is the console tool). Same
        // transaction as the device row: no pairing without this record.
        let detail = json!({
            "key_fingerprint": fingerprint_of(key_bytes),
            "method": method,
            "source": origin.source(),
            "peer": origin.peer.map(|address| address.to_string()),
            "code_created_by": live.created_by,
        })
        .to_string();
        log_event(
            &tx,
            Some(&device_id),
            Some(pairing_id),
            now,
            "device_paired",
            "pairing_code",
            Some(&detail),
        )
        .map_err(|_| PairError::Storage)?;
        tx.commit().map_err(|_| PairError::Storage)?;
        Ok(DeviceRecord {
            device_id,
            public_key_hex: key_hex,
            label: label.trim().to_string(),
            permissions: Vec::new(),
            paired_at_unix: now,
            revoked_at_unix: None,
            approved_at_unix: None,
            requested_permissions: Vec::new(),
        })
    }

    /// A device that may log in: not revoked, and approved or still within
    /// its waiting time.
    fn active_device(&self, device_id: &str, now: i64) -> Option<DeviceRecord> {
        load_device(&self.db_path, device_id)
            .ok()
            .flatten()
            .filter(|d| d.revoked_at_unix.is_none())
            .filter(|d| !d.waiting() || now < d.paired_at_unix + self.limits.waiting_seconds)
    }

    /// Up to MAX_CHALLENGES_PER_DEVICE outstanding challenges per device; the
    /// oldest is dropped when a new one would exceed the bound.
    pub fn challenge(&self, device_id: &str, now: i64) -> Option<([u8; 32], i64)> {
        self.active_device(device_id, now)?;
        let challenge: [u8; 32] = random_bytes();
        let expires = now + CHALLENGE_SECONDS;
        let mut eph = self.lock();
        eph.challenges.retain(|_, list| {
            list.retain(|(_, exp)| *exp > now);
            !list.is_empty()
        });
        let list = eph.challenges.entry(device_id.to_string()).or_default();
        if list.len() >= MAX_CHALLENGES_PER_DEVICE {
            list.remove(0);
        }
        list.push((challenge, expires));
        Some((challenge, expires))
    }

    /// Verify the signed challenge and issue an access token.
    pub fn issue_token(
        &self,
        device_id: &str,
        challenge: &[u8; 32],
        signature: &[u8; 64],
        now: i64,
    ) -> Option<([u8; 32], i64)> {
        // Consume the challenge first: one verification attempt per challenge.
        let stored = {
            let mut eph = self.lock();
            let list = eph.challenges.get_mut(device_id)?;
            let index = list
                .iter()
                .position(|(value, _)| bool::from(value.ct_eq(challenge)))?;
            let stored = list.remove(index);
            if list.is_empty() {
                eph.challenges.remove(device_id);
            }
            stored
        };
        if stored.1 <= now {
            return None;
        }
        let device = self.active_device(device_id, now)?;
        let key_bytes: [u8; 32] = unhex(&device.public_key_hex)?;
        let key = VerifyingKey::from_bytes(&key_bytes).ok()?;
        let signature = Signature::from_bytes(signature);
        key.verify_strict(
            &token_message(&self.station_id, device_id, challenge),
            &signature,
        )
        .ok()?;
        let token: [u8; 32] = random_bytes();
        let expires = now + ACCESS_TOKEN_SECONDS;
        let mut eph = self.lock();
        eph.tokens.retain(|(_, _, exp)| *exp > now);
        let mine = eph.tokens.iter().filter(|(_, d, _)| d == device_id).count();
        if mine >= MAX_TOKENS_PER_DEVICE {
            if let Some(oldest) = eph.tokens.iter().position(|(_, d, _)| d == device_id) {
                eph.tokens.remove(oldest);
            }
        }
        eph.tokens.push((token, device_id.to_string(), expires));
        Some((token, expires))
    }

    pub fn drop_tokens(&self, device_id: &str) {
        let mut eph = self.lock();
        eph.tokens.retain(|(_, d, _)| d != device_id);
        eph.challenges.remove(device_id);
    }

    fn token_device(&self, token: &[u8; 32], now: i64) -> Option<(DeviceRecord, i64)> {
        let found = {
            let eph = self.lock();
            let mut found = None;
            // Scan all entries with constant-time comparison.
            for (t, device_id, expires) in eph.tokens.iter() {
                if bool::from(t.ct_eq(token)) && now < *expires {
                    found = Some((device_id.clone(), *expires));
                }
            }
            found
        };
        let (device_id, expires) = found?;
        Some((self.active_device(&device_id, now)?, expires))
    }

    /// A waiting device's own token: the only routes it reaches are its
    /// waiting state, its request and its withdrawal (station #769).
    pub fn authenticate_waiting(&self, token: &[u8; 32], now: i64) -> Option<DeviceRecord> {
        self.token_device(token, now)
            .map(|(device, _)| device)
            .filter(DeviceRecord::waiting)
    }

    /// Token -> context, re-reading the device row on every call. A device
    /// still waiting for approval gets none: every other route refuses it.
    pub fn authenticate(&self, token: &[u8; 32], now: i64) -> Option<RequestContext> {
        let (device, expires) = self.token_device(token, now)?;
        if device.waiting() {
            return None;
        }
        let device_id = device.device_id.clone();
        // Fail closed: if grants cannot be read, the request fails.
        let grants =
            crate::account_grants::load_account_grants(&self.db_path, &device_id, now).ok()?;
        Some(RequestContext::for_device(
            self.station_id.clone(),
            device.device_id,
            device.permissions,
            grants,
            expires,
        ))
    }
}

// ---------------------------------------------------------------- HTTP

#[derive(Clone)]
pub struct DeviceApiState {
    pub auth: LabAuth,
    pub registry: DeviceRegistry,
    pub db_path: PathBuf,
    pub ca_sha256: Option<String>,
}

pub fn build_device_router(state: DeviceApiState) -> Router {
    Router::new()
        .route("/api/v1/devices", get(list))
        .route("/api/v1/devices/pairings", post(create_pairing))
        .route(
            "/api/v1/devices/pairings/{pairing_id}",
            get(pairing_status).delete(cancel_pairing),
        )
        .route("/api/v1/devices/pair/start", post(pair_start))
        .route("/api/v1/devices/pair/finish", post(pair_finish))
        .route("/api/v1/devices/pair/browser", post(pair))
        .route("/api/v1/devices/waiting", get(waiting))
        .route("/api/v1/devices/{device_id}/approve", post(approve))
        .route("/api/v1/devices/{device_id}/refuse", post(refuse))
        .route(
            "/api/v1/pairing/request",
            get(own_request).put(change_request).delete(withdraw),
        )
        .route("/api/v1/devices/{device_id}/challenge", post(challenge))
        .route("/api/v1/devices/{device_id}/token", post(token))
        .route("/api/v1/devices/{device_id}/permissions", put(permissions))
        .route("/api/v1/devices/{device_id}/revoke", post(revoke))
        .with_state(state)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    private_response(json!({ "error": code }), status)
}

fn unavailable() -> Response {
    error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable")
}

fn admin(state: &DeviceApiState, headers: &HeaderMap) -> Result<String, AuthError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context.require_station(StationPermission::StationAdmin)?;
    Ok(context.actor())
}

/// Who may make, read and cancel codes: the Station's own display (a
/// request to the loopback listener with no `Authorization` header, so no
/// sign-in), or an admin device on either listener.
fn display_or_admin(
    state: &DeviceApiState,
    listener: ListenerKind,
    headers: &HeaderMap,
) -> Result<String, AuthError> {
    if listener == ListenerKind::Loopback
        && !headers.contains_key(axum::http::header::AUTHORIZATION)
    {
        return Ok(STATION_DISPLAY.to_string());
    }
    admin(state, headers)
}

/// The body is an empty object: a code carries no permissions (station
/// #769), so a request that names some is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePairing {}

async fn create_pairing(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    headers: HeaderMap,
    Json(CreatePairing {}): Json<CreatePairing>,
) -> Response {
    let actor = match display_or_admin(&state, listener, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match create_pairing_code(
        &state.db_path,
        &actor,
        crate::now_unix(),
        state.registry.limits,
    ) {
        Ok(mut code) => {
            code.ca_sha256 = state.ca_sha256.clone();
            private_response(code, StatusCode::CREATED)
        }
        Err(CodeError::Busy) => error(StatusCode::TOO_MANY_REQUESTS, "too_many_pending_codes"),
        Err(CodeError::Storage) => unavailable(),
    }
}

async fn pairing_status(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    ApiPath(pairing_id): ApiPath<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = display_or_admin(&state, listener, &headers) {
        return err.into_response();
    }
    match pairing_code_status(&state.db_path, &pairing_id, crate::now_unix()) {
        Ok(Some(status)) => private_response(status, StatusCode::OK),
        Ok(None) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

async fn cancel_pairing(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    ApiPath(pairing_id): ApiPath<String>,
    headers: HeaderMap,
) -> Response {
    let actor = match display_or_admin(&state, listener, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match cancel_pairing_code(&state.db_path, &pairing_id, &actor, crate::now_unix()) {
        Ok(true) => private_response(
            json!({ "pairing_id": pairing_id, "cancelled": true }),
            StatusCode::OK,
        ),
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairBody {
    code: String,
    public_key: String,
    label: String,
}

/// The device's answer once paired, or resumed.
fn paired_view(state: &DeviceApiState, device: &DeviceRecord) -> serde_json::Value {
    json!({
        "device_id": device.device_id,
        "station_id": state.registry.station_id,
        "label": device.label,
        "permissions": device.permissions,
        "state": if device.waiting() { "waiting_for_approval" } else { "approved" },
    })
}

fn pair_error(err: PairError) -> Response {
    match err {
        // Wrong, used and expired codes are indistinguishable, and so are
        // an unknown slot, a refused point and a wrong confirmation.
        PairError::Rejected => error(StatusCode::FORBIDDEN, "pairing_rejected"),
        PairError::Invalid => error(StatusCode::BAD_REQUEST, "invalid_request"),
        PairError::Busy => error(StatusCode::TOO_MANY_REQUESTS, "too_many_waiting_devices"),
        PairError::Storage => unavailable(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairStartBody {
    slot: String,
    public_key: String,
    label: String,
    #[serde(rename = "pA")]
    p_a: String,
}

/// The exchange binds the Station's CA, so it needs one: a Station without
/// the TLS LAN listener has none, and only the browser way is left there.
async fn pair_start(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    ConnectInfo(crate::lan_tls::PeerAddr(peer)): ConnectInfo<crate::lan_tls::PeerAddr>,
    Json(body): Json<PairStartBody>,
) -> Response {
    let Some((ca_hex, ca)) = state
        .ca_sha256
        .as_deref()
        .and_then(|ca_hex| Some((ca_hex, unhex::<32>(ca_hex)?)))
    else {
        return error(StatusCode::SERVICE_UNAVAILABLE, "no_station_ca");
    };
    match state.registry.pair_start(
        PairOrigin::network(listener, peer.ip()),
        &body.slot,
        &body.public_key,
        &body.label,
        &body.p_a,
        &ca,
        crate::now_unix(),
    ) {
        Ok(started) => private_response(
            json!({
                "exchange_id": started.exchange_id,
                "pairing_id": started.pairing_id,
                "ca_sha256": ca_hex,
                "pB": started.p_b,
            }),
            StatusCode::OK,
        ),
        Err(err) => pair_error(err),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairFinishBody {
    exchange_id: String,
    #[serde(rename = "cA")]
    c_a: String,
}

async fn pair_finish(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    ConnectInfo(crate::lan_tls::PeerAddr(peer)): ConnectInfo<crate::lan_tls::PeerAddr>,
    Json(body): Json<PairFinishBody>,
) -> Response {
    match state.registry.pair_finish(
        PairOrigin::network(listener, peer.ip()),
        &body.exchange_id,
        &body.c_a,
        crate::now_unix(),
    ) {
        Ok((device, c_b)) => {
            let mut view = paired_view(&state, &device);
            view["cB"] = json!(hex(&c_b));
            private_response(view, StatusCode::CREATED)
        }
        Err(err) => pair_error(err),
    }
}

/// The browser pairing page's route: the code itself, inside TLS
/// (station #782, see `DEVICE_PAIRING.md`). Both extractors are required: a
/// request without its listener tag or peer address is refused (500) rather
/// than recorded as `in_process`.
async fn pair(
    State(state): State<DeviceApiState>,
    Extension(listener): Extension<ListenerKind>,
    ConnectInfo(crate::lan_tls::PeerAddr(peer)): ConnectInfo<crate::lan_tls::PeerAddr>,
    Json(body): Json<PairBody>,
) -> Response {
    match state.registry.pair(
        PairOrigin::network(listener, peer.ip()),
        &body.code,
        &body.public_key,
        &body.label,
        crate::now_unix(),
    ) {
        Ok(device) => private_response(paired_view(&state, &device), StatusCode::CREATED),
        Err(err) => pair_error(err),
    }
}

async fn challenge(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
) -> Response {
    match state.registry.challenge(&device_id, crate::now_unix()) {
        Some((challenge, expires)) => private_response(
            json!({ "challenge": hex(&challenge), "expires_at_unix": expires }),
            StatusCode::OK,
        ),
        None => AuthError::Unauthorized.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    challenge: String,
    signature: String,
}

async fn token(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    Json(body): Json<TokenBody>,
) -> Response {
    let (Some(challenge), Some(signature)) = (
        unhex::<32>(&body.challenge.to_ascii_lowercase()),
        unhex::<64>(&body.signature.to_ascii_lowercase()),
    ) else {
        return AuthError::Unauthorized.into_response();
    };
    match state
        .registry
        .issue_token(&device_id, &challenge, &signature, crate::now_unix())
    {
        Some((token, expires)) => private_response(
            json!({ "access_token": hex(&token), "token_type": "Bearer", "expires_at_unix": expires }),
            StatusCode::OK,
        ),
        None => AuthError::Unauthorized.into_response(),
    }
}

async fn list(State(state): State<DeviceApiState>, headers: HeaderMap) -> Response {
    if let Err(err) = admin(&state, &headers) {
        return err.into_response();
    }
    match list_devices_with_fingerprints(&state.db_path) {
        Ok(devices) => private_response(json!({ "devices": devices }), StatusCode::OK),
        Err(_) => unavailable(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionsBody {
    permissions: Vec<StationPermission>,
}

/// `POST /api/v1/devices/{id}/approve`. Without `permissions` the pairing
/// gets [`DEFAULT_PAIRING_PERMISSIONS`], as ticked in advance (station
/// #770); `[]` unticks them all.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveBody {
    permissions: Option<Vec<StationPermission>>,
}

/// A risky action: a paired device also sends the administrator PIN.
async fn permissions(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    headers: HeaderMap,
    Json(body): Json<PermissionsBody>,
) -> Response {
    let actor = match risky_admin(&state.auth, &headers, crate::now_unix).await {
        Ok((context, _)) => context.actor(),
        Err(err) => return err.into_response(),
    };
    match set_device_permissions(
        &state.db_path,
        &device_id,
        &body.permissions,
        &actor,
        crate::now_unix(),
    ) {
        Ok(true) => private_response(json!({ "device_id": device_id }), StatusCode::OK),
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

async fn waiting(State(state): State<DeviceApiState>, headers: HeaderMap) -> Response {
    if let Err(err) = admin(&state, &headers) {
        return err.into_response();
    }
    match list_waiting_devices(&state.db_path, state.registry.limits, crate::now_unix()) {
        Ok(devices) => private_response(json!({ "devices": devices }), StatusCode::OK),
        Err(_) => unavailable(),
    }
}

async fn approve(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    headers: HeaderMap,
    Json(body): Json<ApproveBody>,
) -> Response {
    let permissions = body
        .permissions
        .unwrap_or_else(|| DEFAULT_PAIRING_PERMISSIONS.to_vec());
    // A new administrator is a risky action: it needs the PIN.
    let actor = if permissions.contains(&StationPermission::StationAdmin) {
        match risky_admin(&state.auth, &headers, crate::now_unix).await {
            Ok((context, _)) => context.actor(),
            Err(err) => return err.into_response(),
        }
    } else {
        match admin(&state, &headers) {
            Ok(actor) => actor,
            Err(err) => return err.into_response(),
        }
    };
    match approve_device(
        &state.db_path,
        &device_id,
        &permissions,
        &actor,
        state.registry.limits,
        crate::now_unix(),
    ) {
        Ok(true) => private_response(
            json!({ "device_id": device_id, "approved": true }),
            StatusCode::OK,
        ),
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

async fn refuse(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    headers: HeaderMap,
) -> Response {
    let actor = match admin(&state, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match refuse_device(&state.db_path, &device_id, &actor, crate::now_unix()) {
        Ok(true) => {
            state.registry.drop_tokens(&device_id);
            private_response(
                json!({ "device_id": device_id, "refused": true }),
                StatusCode::OK,
            )
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

/// The waiting device behind a request's bearer token. `None` is a 401.
fn waiting_device(state: &DeviceApiState, headers: &HeaderMap) -> Option<DeviceRecord> {
    let token = crate::auth::bearer_token(headers).ok()?;
    state
        .registry
        .authenticate_waiting(&token, crate::now_unix())
}

fn waiting_view(state: &DeviceApiState, device: &DeviceRecord) -> serde_json::Value {
    json!({
        "device_id": device.device_id,
        "label": device.label,
        "state": "waiting_for_approval",
        "requested_permissions": device.requested_permissions,
        "removed_at_unix": device.paired_at_unix + state.registry.limits.waiting_seconds,
    })
}

async fn own_request(State(state): State<DeviceApiState>, headers: HeaderMap) -> Response {
    match waiting_device(&state, &headers) {
        Some(device) => private_response(waiting_view(&state, &device), StatusCode::OK),
        None => AuthError::Unauthorized.into_response(),
    }
}

async fn change_request(
    State(state): State<DeviceApiState>,
    headers: HeaderMap,
    Json(body): Json<PermissionsBody>,
) -> Response {
    let Some(device) = waiting_device(&state, &headers) else {
        return AuthError::Unauthorized.into_response();
    };
    let now = crate::now_unix();
    match request_access(&state.db_path, &device.device_id, &body.permissions, now) {
        Ok(true) => match load_device(&state.db_path, &device.device_id) {
            Ok(Some(device)) => private_response(waiting_view(&state, &device), StatusCode::OK),
            _ => unavailable(),
        },
        // Approved, refused or removed between the token check and now.
        Ok(false) => AuthError::Unauthorized.into_response(),
        Err(_) => unavailable(),
    }
}

async fn withdraw(State(state): State<DeviceApiState>, headers: HeaderMap) -> Response {
    let Some(device) = waiting_device(&state, &headers) else {
        return AuthError::Unauthorized.into_response();
    };
    match withdraw_waiting_device(&state.db_path, &device.device_id, crate::now_unix()) {
        Ok(true) => {
            state.registry.drop_tokens(&device.device_id);
            private_response(
                json!({ "device_id": device.device_id, "withdrawn": true }),
                StatusCode::OK,
            )
        }
        Ok(false) => AuthError::Unauthorized.into_response(),
        Err(_) => unavailable(),
    }
}

async fn revoke(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    headers: HeaderMap,
) -> Response {
    let actor = match admin(&state, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match revoke_device(&state.db_path, &device_id, &actor, crate::now_unix()) {
        Ok(true) => {
            state.registry.drop_tokens(&device_id);
            private_response(
                json!({ "device_id": device_id, "revoked": true }),
                StatusCode::OK,
            )
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "not_found"),
        Err(_) => unavailable(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn setup() -> (PathBuf, PathBuf, DeviceRegistry) {
        let root = std::env::temp_dir().join(format!("oceanmail-devices-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        let registry = DeviceRegistry::new(db.clone(), "station-a".into()).unwrap();
        (root, db, registry)
    }

    fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    fn pub_hex(k: &SigningKey) -> String {
        hex(k.verifying_key().as_bytes())
    }

    fn login(reg: &DeviceRegistry, device_id: &str, k: &SigningKey, now: i64) -> Option<[u8; 32]> {
        let (challenge, _) = reg.challenge(device_id, now)?;
        let sig = k.sign(&token_message("station-a", device_id, &challenge));
        reg.issue_token(device_id, &challenge, &sig.to_bytes(), now)
            .map(|t| t.0)
    }

    fn waiting_pair(
        reg: &DeviceRegistry,
        db: &Path,
        seed: u8,
        label: &str,
        now: i64,
    ) -> DeviceRecord {
        let code = create_pairing_code(db, "t", now, reg.limits()).unwrap();
        reg.pair(
            PairOrigin::IN_PROCESS,
            &code.code,
            &pub_hex(&key(seed)),
            label,
            now,
        )
        .unwrap()
    }

    fn events(db: &Path, event_type: &str) -> i64 {
        Connection::open(db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_events WHERE event_type = ?1",
                params![event_type],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Station #769: the display sees the device's name beside its code once
    /// it pairs; a cancelled code vanishes; each code pairs one device.
    #[test]
    fn a_code_shows_its_device_and_can_be_cancelled() {
        let (root, db, reg) = setup();
        let limits = PairingLimits::default();
        let first = create_pairing_code(&db, STATION_DISPLAY, 100, limits).unwrap();
        let second = create_pairing_code(&db, STATION_DISPLAY, 100, limits).unwrap();
        assert_ne!(first.code, second.code, "two taps, two codes");
        let state = |id: &str, now| pairing_code_status(&db, id, now).unwrap().unwrap();
        assert_eq!(state(&first.pairing_id, 101)["state"], "waiting_for_device");
        assert_eq!(state(&first.pairing_id, 101)["device_label"], json!(null));
        let d = reg
            .pair(
                PairOrigin::IN_PROCESS,
                &first.code,
                &pub_hex(&key(1)),
                "Galley tablet",
                102,
            )
            .unwrap();
        let shown = state(&first.pairing_id, 103);
        assert_eq!(shown["state"], "paired");
        assert_eq!(shown["device_label"], "Galley tablet");
        assert_eq!(shown["device_id"], d.device_id.as_str());

        // Cancel the second: it can no longer pair, and says so.
        assert!(cancel_pairing_code(&db, &second.pairing_id, STATION_DISPLAY, 104).unwrap());
        assert!(!cancel_pairing_code(&db, &second.pairing_id, STATION_DISPLAY, 104).unwrap());
        assert!(
            !cancel_pairing_code(&db, &first.pairing_id, STATION_DISPLAY, 104).unwrap(),
            "used"
        );
        assert_eq!(state(&second.pairing_id, 105)["state"], "cancelled");
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &second.code,
                &pub_hex(&key(2)),
                "b",
                105
            ),
            Err(PairError::Rejected)
        );
        let third = create_pairing_code(&db, STATION_DISPLAY, 100, limits).unwrap();
        assert_eq!(
            state(&third.pairing_id, 100 + limits.code_seconds)["state"],
            "expired"
        );
        assert!(pairing_code_status(&db, "no-such-code", 105)
            .unwrap()
            .is_none());
        assert_eq!(events(&db, "pairing_code_cancelled"), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn pending_codes_are_capped_and_the_lifetime_is_tunable() {
        let (root, db, _) = setup();
        let limits = PairingLimits::from_values(Some("120"), None).unwrap();
        let mut codes = Vec::new();
        for _ in 0..MAX_PENDING_PAIRING_CODES {
            codes.push(create_pairing_code(&db, "t", 100, limits).unwrap());
        }
        assert_eq!(codes[0].expires_at_unix, 220);
        assert_eq!(
            create_pairing_code(&db, "t", 100, limits).unwrap_err(),
            CodeError::Busy
        );
        // A cancelled or expired code frees its place.
        assert!(cancel_pairing_code(&db, &codes[0].pairing_id, "t", 101).unwrap());
        create_pairing_code(&db, "t", 101, limits).unwrap();
        assert_eq!(
            create_pairing_code(&db, "t", 101, limits).unwrap_err(),
            CodeError::Busy
        );
        create_pairing_code(&db, "t", 221, limits).unwrap();

        assert_eq!(
            PairingLimits::from_values(None, None).unwrap(),
            PairingLimits::default()
        );
        assert_eq!(
            PairingLimits::from_values(None, Some("2"))
                .unwrap()
                .waiting_seconds,
            2 * 86_400
        );
        for (code, wait) in [
            (Some("59"), None),
            (Some("3601"), None),
            (Some("x"), None),
            (None, Some("0")),
            (None, Some("91")),
        ] {
            assert!(
                PairingLimits::from_values(code, wait).is_err(),
                "{code:?} {wait:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The device names what it wants; the admin decides. `station_admin`
    /// only when the admin names it, whatever the device asked for.
    #[test]
    fn a_waiting_device_asks_and_the_admin_sets_its_permissions() {
        let (root, db, reg) = setup();
        let limits = reg.limits();
        let d = waiting_pair(&reg, &db, 1, "Nav tablet", 100);
        let asked = [
            StationPermission::StationAdmin,
            StationPermission::StationStatusRead,
        ];
        assert!(request_access(&db, &d.device_id, &asked, 101).unwrap());
        let listed = list_waiting_devices(&db, limits, 102).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["label"], "Nav tablet");
        assert_eq!(
            listed[0]["requested_permissions"],
            json!(["station_admin", "station_status_read"])
        );
        assert_eq!(listed[0]["removed_at_unix"], 100 + limits.waiting_seconds);
        assert!(listed[0]["key_fingerprint"].is_string());

        assert!(approve_device(
            &db,
            &d.device_id,
            &[StationPermission::StationStatusRead],
            "admin",
            limits,
            103
        )
        .unwrap());
        let approved = load_device(&db, &d.device_id).unwrap().unwrap();
        assert_eq!(
            approved.permissions,
            vec![StationPermission::StationStatusRead]
        );
        assert_eq!(approved.approved_at_unix, Some(103));
        // No longer waiting: not listed, not approvable again, its request
        // is frozen.
        assert!(list_waiting_devices(&db, limits, 104).unwrap().is_empty());
        assert!(!approve_device(&db, &d.device_id, &asked, "admin", limits, 104).unwrap());
        assert!(!request_access(&db, &d.device_id, &asked, 104).unwrap());
        assert!(!refuse_device(&db, &d.device_id, "admin", 104).unwrap());
        assert_eq!(events(&db, "device_access_requested"), 1);
        assert_eq!(events(&db, "device_approved"), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn refusing_or_withdrawing_removes_the_pairing() {
        let (root, db, reg) = setup();
        let refused = waiting_pair(&reg, &db, 1, "a", 100);
        let withdrawn = waiting_pair(&reg, &db, 2, "b", 100);
        let token = login(&reg, &refused.device_id, &key(1), 101).unwrap();
        assert!(refuse_device(&db, &refused.device_id, "admin", 102).unwrap());
        assert!(withdraw_waiting_device(&db, &withdrawn.device_id, 102).unwrap());
        for id in [&refused.device_id, &withdrawn.device_id] {
            assert!(load_device(&db, id).unwrap().is_none());
            assert!(reg.challenge(id, 103).is_none());
        }
        assert!(reg.authenticate_waiting(&token, 103).is_none());
        // The key is free again: the device can pair with a new code.
        waiting_pair(&reg, &db, 1, "a again", 104);
        assert_eq!(events(&db, "device_refused"), 1);
        assert_eq!(events(&db, "device_pairing_withdrawn"), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_device_not_approved_in_time_is_removed() {
        let (root, db, reg) = setup();
        let limits = reg.limits();
        let d = waiting_pair(&reg, &db, 1, "a", 100);
        let token = login(&reg, &d.device_id, &key(1), 101).unwrap();
        let end = 100 + limits.waiting_seconds;
        assert!(reg.authenticate_waiting(&token, 102).is_some());
        assert!(reg.challenge(&d.device_id, end - 1).is_some());
        // Past its time it can neither log in nor be approved, even before
        // anything sweeps it away.
        assert!(reg.challenge(&d.device_id, end).is_none());
        assert!(!approve_device(&db, &d.device_id, &[], "admin", limits, end).unwrap());
        assert!(list_waiting_devices(&db, limits, end).unwrap().is_empty());
        assert!(load_device(&db, &d.device_id).unwrap().is_none());
        assert_eq!(events(&db, "device_waiting_expired"), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// Codex P2 on #785: a device past its waiting time does not block its
    /// key from pairing again, even if nothing has swept it yet.
    #[test]
    fn a_key_whose_wait_ran_out_can_pair_again() {
        let (root, db, reg) = setup();
        let old = waiting_pair(&reg, &db, 1, "a", 100);
        let end = 100 + reg.limits().waiting_seconds;
        let again = waiting_pair(&reg, &db, 1, "a again", end);
        assert_ne!(again.device_id, old.device_id);
        assert!(again.waiting());
        assert!(load_device(&db, &old.device_id).unwrap().is_none());
        // Still within its time, the same key is a duplicate.
        let code = create_pairing_code(&db, "t", end, reg.limits()).unwrap();
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &code.code,
                &pub_hex(&key(1)),
                "b",
                end + 1
            ),
            Err(PairError::Invalid)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn waiting_devices_are_capped_and_a_full_queue_keeps_the_code() {
        let (root, db, reg) = setup();
        for seed in 0..MAX_WAITING_DEVICES {
            waiting_pair(&reg, &db, seed as u8 + 1, "w", 100);
        }
        let code = create_pairing_code(&db, "t", 100, reg.limits()).unwrap();
        let k = pub_hex(&key(200));
        assert_eq!(
            reg.pair(PairOrigin::IN_PROCESS, &code.code, &k, "late", 101),
            Err(PairError::Busy)
        );
        assert_eq!(
            pairing_code_status(&db, &code.pairing_id, 101)
                .unwrap()
                .unwrap()["state"],
            "waiting_for_device"
        );
        let first = list_waiting_devices(&db, reg.limits(), 102).unwrap()[0]["device_id"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(refuse_device(&db, &first, "admin", 102).unwrap());
        assert!(reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &k, "late", 103)
            .unwrap()
            .waiting());
        let _ = std::fs::remove_dir_all(root);
    }

    /// A database from before #769 has every device approved already.
    #[test]
    fn devices_from_before_the_approval_step_stay_approved() {
        let root = std::env::temp_dir().join(format!("oceanmail-devices-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        let old = Connection::open(&db).unwrap();
        old.execute_batch(
            "CREATE TABLE paired_devices (device_id TEXT PRIMARY KEY NOT NULL,\n\
             public_key_hex TEXT NOT NULL UNIQUE, label TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL, pairing_id TEXT NOT NULL,\n\
             paired_at_unix INTEGER NOT NULL, revoked_at_unix INTEGER);\n\
             CREATE TABLE device_pairing_codes (pairing_id TEXT PRIMARY KEY NOT NULL,\n\
             code_sha256 TEXT NOT NULL, permissions_json TEXT NOT NULL, created_by TEXT NOT NULL,\n\
             created_at_unix INTEGER NOT NULL, expires_at_unix INTEGER NOT NULL,\n\
             used_at_unix INTEGER);",
        )
        .unwrap();
        old.execute(
            "INSERT INTO paired_devices VALUES ('old', ?1, 'Old', '[\"station_admin\"]', 'p', 50, NULL)",
            params![pub_hex(&key(9))],
        )
        .unwrap();
        old.execute(
            "INSERT INTO device_pairing_codes VALUES ('c', 'aa', '[]', 't', 60, 360, NULL)",
            [],
        )
        .unwrap();
        drop(old);
        let reg = DeviceRegistry::new(db.clone(), "station-a".into()).unwrap();
        let device = load_device(&db, "old").unwrap().unwrap();
        assert_eq!(device.approved_at_unix, Some(50));
        // Station #770: an approved device keeps what its account grants
        // gave it, so it gets the pairing defaults once.
        let mut permissions = device.permissions.clone();
        permissions.sort_by_key(|p| format!("{p:?}"));
        assert_eq!(
            permissions,
            vec![
                StationPermission::OwnDashboard,
                StationPermission::PersonalMail,
                StationPermission::StationAdmin
            ]
        );
        // Station #782: a code from before has only a hash; it ends, and the
        // hash goes.
        let code: (String, String, i64) = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT code_w, slot, expires_at_unix FROM device_pairing_codes",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(code, (String::new(), String::new(), 60));
        let token = login(&reg, "old", &key(9), 1_000_000).unwrap();
        assert!(reg.authenticate(&token, 1_000_001).is_some());
        // Opening again changes nothing.
        DeviceRegistry::new(db.clone(), "station-a".into()).unwrap();
        assert_eq!(
            load_device(&db, "old").unwrap().unwrap().approved_at_unix,
            Some(50)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn code_format_and_normalization() {
        for _ in 0..50 {
            let code = new_code();
            assert_eq!(
                normalize_code(&display_code(&code)).as_deref(),
                Some(code.as_str())
            );
        }
        assert_eq!(normalize_code("abcde-fghjk").as_deref(), Some("ABCDEFGHJK"));
        assert!(
            normalize_code("ABCDE-FGHIK").is_none(),
            "I is not in the alphabet"
        );
        assert!(normalize_code("ABCDE").is_none());
    }

    #[test]
    fn full_flow_new_device_waits_and_has_only_the_permissions_approved() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "test", 100, PairingLimits::default()).unwrap();
        let k = key(1);
        let device = reg
            .pair(
                PairOrigin::IN_PROCESS,
                &code.code.to_lowercase(),
                &pub_hex(&k),
                "Galley tablet",
                110,
            )
            .unwrap();
        assert!(device.permissions.is_empty());
        assert!(device.waiting());
        // A waiting device logs in, but only for its own waiting routes.
        let token = login(&reg, &device.device_id, &k, 120).unwrap();
        assert!(reg.authenticate(&token, 121).is_none());
        assert_eq!(
            reg.authenticate_waiting(&token, 121).map(|d| d.device_id),
            Some(device.device_id.clone())
        );
        assert!(approve_device(
            &db,
            &device.device_id,
            &[],
            "device:admin",
            PairingLimits::default(),
            121
        )
        .unwrap());
        // Approved with nothing: it has no permissions, whatever it asked.
        let ctx = reg.authenticate(&token, 121).unwrap();
        assert!(reg.authenticate_waiting(&token, 121).is_none());
        assert_eq!(
            ctx.require_station(StationPermission::StationStatusRead),
            Err(AuthError::Forbidden)
        );
        // Token expires after one hour.
        assert!(reg
            .authenticate(&token, 120 + ACCESS_TOKEN_SECONDS)
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn key_fingerprint_is_grouped_sha256_of_the_raw_key() {
        // SHA-256 of 32 zero bytes, a published test value.
        let expected = "6668 7aad f862 bd77 6c8f c18b 8e9f 8e20 \
                        0897 1485 6ee2 33b3 902a 591d 0d5f 2925";
        assert_eq!(key_fingerprint(&"00".repeat(32)).as_deref(), Some(expected));
        let upper = pub_hex(&key(1)).to_ascii_uppercase();
        let fingerprint = key_fingerprint(&upper).unwrap();
        assert_eq!(
            Some(&fingerprint),
            key_fingerprint(&pub_hex(&key(1))).as_ref()
        );
        let groups: Vec<&str> = fingerprint.split(' ').collect();
        assert_eq!(groups.len(), 16);
        assert!(groups.iter().all(|g| g.len() == 4
            && g.bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))));
        assert_ne!(fingerprint, key_fingerprint(&pub_hex(&key(2))).unwrap());
        assert!(key_fingerprint("zz").is_none());
        assert!(key_fingerprint(&"0".repeat(63)).is_none());
    }

    fn paired_detail(db: &Path, device_id: &str) -> serde_json::Value {
        let detail: String = open(db)
            .unwrap()
            .query_row(
                "SELECT detail FROM device_events\n\
                 WHERE event_type = 'device_paired' AND device_id = ?1",
                params![device_id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str(&detail).unwrap()
    }

    #[test]
    fn pairing_event_stores_fingerprint_and_source() {
        let (root, db, reg) = setup();
        let net = |listener, peer: &str| PairOrigin::network(listener, peer.parse().unwrap());
        // The source is the listener that took the request, never the peer
        // address: a loopback peer on the TLS listener is `lan_tls`.
        let cases: [(PairOrigin, &str, &str, serde_json::Value); 9] = [
            (
                PairOrigin::IN_PROCESS,
                "station-console",
                "in_process",
                json!(null),
            ),
            (
                net(ListenerKind::Loopback, "127.0.0.1"),
                "station-console",
                "loopback",
                json!("127.0.0.1"),
            ),
            (
                net(ListenerKind::LanTls, "192.168.4.23"),
                "device:admin-1",
                "lan_tls",
                json!("192.168.4.23"),
            ),
            (
                net(ListenerKind::LanTls, "127.0.0.1"),
                "station-console",
                "lan_tls",
                json!("127.0.0.1"),
            ),
            // IPv6 peers. An IPv4-mapped address is stored in IPv4 form.
            (
                net(ListenerKind::Loopback, "::1"),
                "station-console",
                "loopback",
                json!("::1"),
            ),
            (
                net(ListenerKind::Loopback, "::ffff:127.0.0.1"),
                "station-console",
                "loopback",
                json!("127.0.0.1"),
            ),
            (
                net(ListenerKind::LanTls, "fd00:6f63:6561:6e::23"),
                "device:admin-1",
                "lan_tls",
                json!("fd00:6f63:6561:6e::23"),
            ),
            (
                net(ListenerKind::LanTls, "fe80::1"),
                "device:admin-1",
                "lan_tls",
                json!("fe80::1"),
            ),
            (
                net(ListenerKind::LanTls, "::ffff:192.168.4.23"),
                "device:admin-1",
                "lan_tls",
                json!("192.168.4.23"),
            ),
        ];
        for (seed, (origin, created_by, source, stored_peer)) in cases.into_iter().enumerate() {
            let k = key(seed as u8 + 1);
            let code = create_pairing_code(&db, created_by, 100, PairingLimits::default()).unwrap();
            let device = reg
                .pair(origin, &code.code, &pub_hex(&k), "a", 101)
                .unwrap();
            let detail = paired_detail(&db, &device.device_id);
            assert_eq!(
                detail,
                json!({
                    "key_fingerprint": key_fingerprint(&pub_hex(&k)).unwrap(),
                    "method": "browser_code",
                    "source": source,
                    "peer": stored_peer,
                    "code_created_by": created_by,
                })
            );
        }
        // A rejected pairing writes no device_paired event.
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                "00000-00000",
                &pub_hex(&key(9)),
                "x",
                102
            ),
            Err(PairError::Rejected)
        );
        let paired: i64 = open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_events WHERE event_type = 'device_paired'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(paired, 9);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn console_list_shows_each_device_fingerprint() {
        let (root, db, reg) = setup();
        let k = key(1);
        let code =
            create_pairing_code(&db, "station-console", 100, PairingLimits::default()).unwrap();
        let device = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        // A stored key that no longer parses is listed with a null fingerprint.
        open(&db)
            .unwrap()
            .execute(
                "INSERT INTO paired_devices(device_id, public_key_hex, label, permissions_json,\n\
                 pairing_id, paired_at_unix) VALUES ('broken', 'not-hex', 'b', '[]', 'p', 102)",
                [],
            )
            .unwrap();
        let listed = list_devices_with_fingerprints(&db).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["device_id"], json!(device.device_id));
        assert_eq!(listed[0]["public_key_hex"], json!(pub_hex(&k)));
        assert_eq!(
            listed[0]["key_fingerprint"],
            json!(key_fingerprint(&pub_hex(&k)).unwrap())
        );
        assert_eq!(listed[1]["device_id"], json!("broken"));
        assert_eq!(listed[1]["key_fingerprint"], json!(null));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn admin_list_shows_fingerprint_pairing_source_and_unparseable_permissions() {
        let (root, db, reg) = setup();
        let k = key(1);
        let code =
            create_pairing_code(&db, "device:admin-1", 100, PairingLimits::default()).unwrap();
        let origin = PairOrigin::network(ListenerKind::LanTls, "192.168.4.23".parse().unwrap());
        let device = reg
            .pair(origin, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        // Paired before station #141: no `device_paired` source recorded.
        // Its stored permissions also no longer parse.
        let connection = open(&db).unwrap();
        connection
            .execute(
                "INSERT INTO paired_devices(device_id, public_key_hex, label, permissions_json,\n\
                 pairing_id, paired_at_unix) VALUES ('legacy', ?1, 'b', 'not json', 'p', 102)",
                params![pub_hex(&key(2))],
            )
            .unwrap();
        log_event(
            &connection,
            Some("legacy"),
            Some("p"),
            102,
            "device_paired",
            "pairing_code",
            None,
        )
        .unwrap();

        let listed = list_devices_with_fingerprints(&db).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["device_id"], json!(device.device_id));
        assert_eq!(listed[0]["permissions"], json!([]));
        assert_eq!(
            listed[0]["key_fingerprint"],
            json!(key_fingerprint(&pub_hex(&k)).unwrap())
        );
        assert_eq!(
            listed[0]["pairing"],
            json!({
                "source": "lan_tls",
                "peer": "192.168.4.23",
                "code_created_by": "device:admin-1",
            })
        );
        assert_eq!(listed[1]["device_id"], json!("legacy"));
        assert_eq!(listed[1]["permissions"], json!(null));
        assert_eq!(
            listed[1]["key_fingerprint"],
            json!(key_fingerprint(&pub_hex(&key(2))).unwrap())
        );
        assert_eq!(listed[1]["pairing"], json!(null));
        // Listed, but still unusable: no challenge for it.
        assert!(load_device(&db, "legacy").unwrap().is_none());
        assert!(reg.challenge("legacy", 103).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mapped_and_plain_ipv4_peers_share_one_lockout() {
        let (root, db, reg) = setup();
        let mapped =
            PairOrigin::network(ListenerKind::LanTls, "::ffff:192.168.1.66".parse().unwrap());
        let plain = PairOrigin::network(ListenerKind::LanTls, "192.168.1.66".parse().unwrap());
        assert_eq!(mapped, plain);
        for i in 0..PAIR_PEER_FAILURE_LIMIT {
            assert_eq!(
                reg.pair(
                    mapped,
                    "00000-00000",
                    &pub_hex(&key(9)),
                    "x",
                    101 + i as i64
                ),
                Err(PairError::Rejected)
            );
        }
        let code = create_pairing_code(&db, "t", 120, PairingLimits::default()).unwrap();
        assert_eq!(
            reg.pair(plain, &code.code, &pub_hex(&key(1)), "a", 121),
            Err(PairError::Rejected)
        );
        let locked_peer: String = open(&db)
            .unwrap()
            .query_row(
                "SELECT detail FROM device_events WHERE event_type = 'pairing_peer_locked_out'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(locked_peer, "192.168.1.66");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn codes_are_single_use_expire_and_store_only_their_scalar() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let normalized = normalize_code(&code.code).unwrap();
        let (stored, slot): (String, String) = Connection::open(&db)
            .unwrap()
            .query_row("SELECT code_w, slot FROM device_pairing_codes", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert!(!stored.contains(&normalized));
        assert_eq!(
            stored,
            hex(&pake::scalar_be(&pake::code_scalar(&normalized)))
        );
        assert_eq!(slot, normalized[..2]);
        let d = reg
            .pair(
                PairOrigin::IN_PROCESS,
                &code.code,
                &pub_hex(&key(1)),
                "a",
                101,
            )
            .unwrap();
        assert!(d.permissions.is_empty() && d.waiting(), "{d:?}");
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &code.code,
                &pub_hex(&key(2)),
                "b",
                102
            ),
            Err(PairError::Rejected)
        );
        let late = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &late.code,
                &pub_hex(&key(3)),
                "c",
                100 + PAIRING_CODE_SECONDS
            ),
            Err(PairError::Rejected)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Station #146: the same code with the same key, within the code's
    /// lifetime, gets the device it already made (the browser lost the
    /// answer or could not save the device id). Nothing else resumes: not
    /// another key, not after the code expires, not a revoked device; and a
    /// resume counts as no failure.
    #[test]
    fn same_code_and_key_resume_the_pairing_and_nothing_else_does() {
        let (root, db, reg) = setup();
        let peer = || PairOrigin::network(ListenerKind::LanTls, "192.168.4.23".parse().unwrap());
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let first = reg
            .pair(peer(), &code.code, &pub_hex(&key(1)), "phone", 101)
            .unwrap();
        for _ in 0..PAIR_PEER_FAILURE_LIMIT + 1 {
            let again = reg
                .pair(peer(), &code.code, &pub_hex(&key(1)), "other name", 102)
                .unwrap();
            assert_eq!(again, first, "same device, label and permissions");
        }
        let resumed: i64 = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_events\n\
                 WHERE event_type = 'device_pair_resumed' AND device_id = ?1",
                params![first.device_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(resumed, i64::from(PAIR_PEER_FAILURE_LIMIT) + 1);
        assert_eq!(list_devices(&db).unwrap().len(), 1);

        assert_eq!(
            reg.pair(peer(), &code.code, &pub_hex(&key(2)), "b", 103),
            Err(PairError::Rejected),
            "another key with a used code"
        );
        assert_eq!(
            reg.pair(
                peer(),
                &code.code,
                &pub_hex(&key(1)),
                "phone",
                100 + PAIRING_CODE_SECONDS
            ),
            Err(PairError::Rejected),
            "after the code's lifetime"
        );
        let code2 = create_pairing_code(&db, "t", 200, PairingLimits::default()).unwrap();
        let d2 = reg
            .pair(peer(), &code2.code, &pub_hex(&key(3)), "tablet", 201)
            .unwrap();
        assert!(revoke_device(&db, &d2.device_id, "t", 202).unwrap());
        assert_eq!(
            reg.pair(peer(), &code2.code, &pub_hex(&key(3)), "tablet", 203),
            Err(PairError::Rejected),
            "a revoked device"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn one_peer_is_locked_out_without_harming_other_peers() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let noisy = PairOrigin::network(ListenerKind::LanTls, "192.168.1.66".parse().unwrap());
        let honest = PairOrigin::network(ListenerKind::LanTls, "192.168.1.20".parse().unwrap());
        for i in 0..PAIR_PEER_FAILURE_LIMIT {
            assert_eq!(
                reg.pair(noisy, "00000-00000", &pub_hex(&key(9)), "x", 101 + i as i64),
                Err(PairError::Rejected)
            );
        }
        // The noisy peer is refused even with the right code...
        assert_eq!(
            reg.pair(noisy, &code.code, &pub_hex(&key(1)), "a", 120),
            Err(PairError::Rejected)
        );
        // ...but the pending code still works for everyone else.
        reg.pair(honest, &code.code, &pub_hex(&key(1)), "a", 121)
            .unwrap();
        // The lockout ends with the window.
        let later = create_pairing_code(&db, "t", 800, PairingLimits::default()).unwrap();
        reg.pair(noisy, &later.code, &pub_hex(&key(2)), "b", 801)
            .unwrap();
        let connection = open(&db).unwrap();
        let locked: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM device_events WHERE event_type = 'pairing_peer_locked_out'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(locked, 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_locked_out_peer_can_still_resume_its_own_pairing() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let phone = PairOrigin::network(ListenerKind::LanTls, "192.168.1.30".parse().unwrap());
        let first = reg
            .pair(phone, &code.code, &pub_hex(&key(1)), "phone", 101)
            .unwrap();
        // The answer was lost; the retries then lock the peer out.
        for i in 0..PAIR_PEER_FAILURE_LIMIT {
            assert_eq!(
                reg.pair(phone, "00000-00000", &pub_hex(&key(9)), "x", 102 + i as i64),
                Err(PairError::Rejected)
            );
        }
        let again = reg
            .pair(phone, &code.code, &pub_hex(&key(1)), "phone", 130)
            .unwrap();
        assert_eq!(again.device_id, first.device_id);
        // Only the resume gets through: a new code, or the used code with
        // another key, is still refused while the peer is locked out.
        let fresh = create_pairing_code(&db, "t", 131, PairingLimits::default()).unwrap();
        assert_eq!(
            reg.pair(phone, &fresh.code, &pub_hex(&key(2)), "b", 132),
            Err(PairError::Rejected)
        );
        assert_eq!(
            reg.pair(phone, &code.code, &pub_hex(&key(2)), "b", 133),
            Err(PairError::Rejected)
        );
        assert_eq!(list_devices(&db).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn many_failing_peers_invalidate_pending_codes() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        for i in 0..PAIR_GLOBAL_FAILURE_LIMIT {
            let peer = PairOrigin::network(
                ListenerKind::LanTls,
                format!("10.0.{}.{}", i / 200, i % 200 + 1).parse().unwrap(),
            );
            assert_eq!(
                reg.pair(peer, "00000-00000", &pub_hex(&key(9)), "x", 101),
                Err(PairError::Rejected)
            );
        }
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &code.code,
                &pub_hex(&key(1)),
                "a",
                102
            ),
            Err(PairError::Rejected)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_new_challenge_does_not_cancel_an_outstanding_one() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let k = key(1);
        let device = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        let (first, _) = reg.challenge(&device.device_id, 102).unwrap();
        // Someone else asks for challenges for the same device id.
        for _ in 0..(MAX_CHALLENGES_PER_DEVICE - 1) {
            reg.challenge(&device.device_id, 103).unwrap();
        }
        let signature = k
            .sign(&token_message(&reg.station_id, &device.device_id, &first))
            .to_bytes();
        assert!(reg
            .issue_token(&device.device_id, &first, &signature, 104)
            .is_some());
        // Each challenge is still single use.
        assert!(reg
            .issue_token(&device.device_id, &first, &signature, 105)
            .is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn invalid_keys_labels_and_duplicates_are_rejected() {
        let (root, db, reg) = setup();
        let c1 = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        assert_eq!(
            reg.pair(PairOrigin::IN_PROCESS, &c1.code, "zz", "a", 101),
            Err(PairError::Invalid)
        );
        assert_eq!(
            reg.pair(PairOrigin::IN_PROCESS, &c1.code, &hex(&[0u8; 32]), "a", 101),
            Err(PairError::Invalid),
            "weak key"
        );
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &c1.code,
                &pub_hex(&key(1)),
                "bad\nlabel",
                101
            ),
            Err(PairError::Invalid)
        );
        reg.pair(
            PairOrigin::IN_PROCESS,
            &c1.code,
            &pub_hex(&key(1)),
            "a",
            101,
        )
        .unwrap();
        let c2 = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        assert_eq!(
            reg.pair(
                PairOrigin::IN_PROCESS,
                &c2.code,
                &pub_hex(&key(1)),
                "again",
                102
            ),
            Err(PairError::Invalid)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn token_needs_the_right_key_fresh_single_use_challenge_and_station() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let k = key(1);
        let d = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        let id = d.device_id.as_str();

        let (ch, _) = reg.challenge(id, 110).unwrap();
        let wrong = key(2).sign(&token_message("station-a", id, &ch));
        assert!(reg.issue_token(id, &ch, &wrong.to_bytes(), 110).is_none());
        // The challenge was consumed by the failed attempt.
        let right = k.sign(&token_message("station-a", id, &ch));
        assert!(reg.issue_token(id, &ch, &right.to_bytes(), 110).is_none());

        let (ch, _) = reg.challenge(id, 120).unwrap();
        let other_station = k.sign(&token_message("station-b", id, &ch));
        assert!(reg
            .issue_token(id, &ch, &other_station.to_bytes(), 120)
            .is_none());

        let (ch, exp) = reg.challenge(id, 130).unwrap();
        let sig = k.sign(&token_message("station-a", id, &ch));
        assert!(
            reg.issue_token(id, &ch, &sig.to_bytes(), exp).is_none(),
            "expired challenge"
        );

        assert!(login(&reg, id, &k, 140).is_some());
        assert!(reg.challenge("unknown-device", 140).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn revocation_and_permission_changes_apply_on_next_request() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let k = key(1);
        let d = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        let token = login(&reg, &d.device_id, &k, 110).unwrap();
        // A waiting device's permissions are set by approving it.
        assert!(!set_device_permissions(&db, &d.device_id, &[], "admin", 110).unwrap());
        assert!(approve_device(
            &db,
            &d.device_id,
            &[],
            "admin",
            PairingLimits::default(),
            110
        )
        .unwrap());

        assert!(set_device_permissions(
            &db,
            &d.device_id,
            &[StationPermission::StationStatusRead],
            "admin",
            111
        )
        .unwrap());
        let ctx = reg.authenticate(&token, 112).unwrap();
        assert_eq!(
            ctx.require_station(StationPermission::StationStatusRead),
            Ok(())
        );

        // Revoked through the database alone (console tool): no restart, no
        // token purge needed.
        assert!(revoke_device(&db, &d.device_id, "console", 113).unwrap());
        assert!(reg.authenticate(&token, 114).is_none());
        assert!(reg.challenge(&d.device_id, 114).is_none());
        assert!(!set_device_permissions(&db, &d.device_id, &[], "admin", 115).unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Station #770: an approval ticks the pairing defaults in advance; the
    /// admin can untick them then or later, and a removed default stops the
    /// account access it gave on the next request.
    #[tokio::test]
    async fn approval_gives_the_pairing_defaults_and_a_removed_default_applies_next_request() {
        use crate::auth::AccountPermission::{ContextRead, SentEvidenceRead};
        let (root, db, reg) = setup();
        let limits = PairingLimits::default();
        let state = DeviceApiState {
            auth: LabAuth::from_runtime_file("station-a".into(), None)
                .unwrap()
                .with_devices(reg.clone()),
            registry: reg.clone(),
            db_path: db.clone(),
            ca_sha256: None,
        };
        let now = crate::now_unix();
        // An admin device, approved from the console.
        let admin_dev = waiting_pair(&reg, &db, 1, "admin", now);
        assert!(approve_device(
            &db,
            &admin_dev.device_id,
            &[StationPermission::StationAdmin],
            "console",
            limits,
            now
        )
        .unwrap());
        let admin_token = login(&reg, &admin_dev.device_id, &key(1), now).unwrap();
        let mut admin_headers = HeaderMap::new();
        admin_headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", hex(&admin_token)).parse().unwrap(),
        );

        // The waiting list shows the defaults ticked in advance, never a
        // vessel-wide view or station_admin.
        let crew = waiting_pair(&reg, &db, 2, "crew", now);
        let none = waiting_pair(&reg, &db, 3, "none", now);
        let waiting = list_waiting_devices(&db, limits, now).unwrap();
        assert_eq!(
            waiting[0]["default_permissions"],
            json!(["personal_mail", "own_dashboard"])
        );

        // Approved as ticked: no `permissions` gives the defaults...
        let approve_with = |id: &str, permissions: Option<Vec<StationPermission>>| {
            approve(
                State(state.clone()),
                ApiPath(id.to_string()),
                admin_headers.clone(),
                Json(ApproveBody { permissions }),
            )
        };
        assert_eq!(
            approve_with(&crew.device_id, None).await.status(),
            StatusCode::OK
        );
        assert_eq!(
            load_device(&db, &crew.device_id)
                .unwrap()
                .unwrap()
                .permissions,
            DEFAULT_PAIRING_PERMISSIONS.to_vec()
        );
        // ...and an empty list, every default unticked, gives nothing.
        assert_eq!(
            approve_with(&none.device_id, Some(vec![])).await.status(),
            StatusCode::OK
        );
        assert!(load_device(&db, &none.device_id)
            .unwrap()
            .unwrap()
            .permissions
            .is_empty());

        // alice signs in on both devices.
        for d in [&crew.device_id, &none.device_id] {
            crate::account_grants::store_grant(
                &db,
                d,
                "alice",
                &[ContextRead, SentEvidenceRead],
                now,
            )
            .unwrap();
        }
        let crew_token = login(&reg, &crew.device_id, &key(2), now).unwrap();
        let none_token = login(&reg, &none.device_id, &key(3), now).unwrap();
        let allows = |token: &[u8; 32], permission| {
            reg.authenticate(token, now)
                .unwrap()
                .require_account("alice", permission)
                .is_ok()
        };
        assert!(allows(&crew_token, ContextRead));
        assert!(allows(&crew_token, SentEvidenceRead));
        // Without the defaults, alice's grant authorizes nothing there.
        assert!(!allows(&none_token, ContextRead));
        assert!(!allows(&none_token, SentEvidenceRead));

        // The admin removes the dashboard default: the next request has no
        // dashboard view of alice, and mail stays.
        assert!(set_device_permissions(
            &db,
            &crew.device_id,
            &[StationPermission::PersonalMail],
            "admin",
            now
        )
        .unwrap());
        assert!(allows(&crew_token, ContextRead));
        assert!(!allows(&crew_token, SentEvidenceRead));
        // And mail too.
        assert!(set_device_permissions(&db, &crew.device_id, &[], "admin", now).unwrap());
        assert!(!allows(&crew_token, ContextRead));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn corrupt_stored_permissions_fail_closed() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let k = key(1);
        let d = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        let token = login(&reg, &d.device_id, &k, 110).unwrap();
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE paired_devices SET permissions_json = '[\"all\"]'",
                [],
            )
            .unwrap();
        assert!(reg.authenticate(&token, 111).is_none());
        let _ = std::fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod exchange_tests;
