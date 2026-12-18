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
//! - A newly paired device has no permissions unless the pairing code was
//!   created with explicit ones. Role and device trust grant nothing.
//!
//! The listener is still loopback-only in this slice; the TLS LAN listener
//! is a separate change (ADR-013 §1).

use crate::auth::{private_response, AuthError, LabAuth, RequestContext, StationPermission};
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

pub const ACCESS_TOKEN_SECONDS: i64 = 3600;
pub const PAIRING_CODE_SECONDS: i64 = 300;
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

pub fn initialize_device_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS paired_devices (\n\
             device_id TEXT PRIMARY KEY NOT NULL,\n\
             public_key_hex TEXT NOT NULL UNIQUE,\n\
             label TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL,\n\
             pairing_id TEXT NOT NULL,\n\
             paired_at_unix INTEGER NOT NULL,\n\
             revoked_at_unix INTEGER\n\
         );\n\
         CREATE TABLE IF NOT EXISTS device_pairing_codes (\n\
             pairing_id TEXT PRIMARY KEY NOT NULL,\n\
             code_sha256 TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL,\n\
             created_by TEXT NOT NULL,\n\
             created_at_unix INTEGER NOT NULL,\n\
             expires_at_unix INTEGER NOT NULL,\n\
             used_at_unix INTEGER\n\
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
    )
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

fn code_hash(normalized: &str) -> String {
    hex(&Sha256::digest(normalized.as_bytes()))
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
    /// Shown once to the admin; only its SHA-256 is stored.
    pub code: String,
    pub expires_at_unix: i64,
    pub permissions: Vec<StationPermission>,
    /// SHA-256 of the Station CA the device must pin (TLS LAN listener).
    pub ca_sha256: Option<String>,
}

/// Create a one-time code. Used by the admin API and the console tool.
pub fn create_pairing_code(
    db_path: &Path,
    permissions: &[StationPermission],
    created_by: &str,
    now: i64,
) -> rusqlite::Result<PairingCode> {
    let connection = open(db_path)?;
    let code = new_code();
    let pairing_id = uuid::Uuid::new_v4().to_string();
    let expires = now + PAIRING_CODE_SECONDS;
    let permissions = dedup(permissions);
    connection.execute(
        "INSERT INTO device_pairing_codes(pairing_id, code_sha256, permissions_json, created_by,\n\
         created_at_unix, expires_at_unix) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            pairing_id,
            code_hash(&code),
            serde_json::to_string(&permissions).expect("permissions serialize"),
            created_by,
            now,
            expires
        ],
    )?;
    log_event(
        &connection,
        None,
        Some(&pairing_id),
        now,
        "pairing_code_created",
        created_by,
        None,
    )?;
    Ok(PairingCode {
        pairing_id,
        code: display_code(&code),
        expires_at_unix: expires,
        permissions,
        ca_sha256: None,
    })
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
}

fn row_to_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<(DeviceRecord, String)> {
    let permissions_json: String = row.get(3)?;
    Ok((
        DeviceRecord {
            device_id: row.get(0)?,
            public_key_hex: row.get(1)?,
            label: row.get(2)?,
            permissions: Vec::new(),
            paired_at_unix: row.get(4)?,
            revoked_at_unix: row.get(5)?,
        },
        permissions_json,
    ))
}

fn finish_device((mut device, json): (DeviceRecord, String)) -> Option<DeviceRecord> {
    // Unparseable stored permissions fail closed (device unusable), never open.
    device.permissions = serde_json::from_str(&json).ok()?;
    Some(device)
}

const DEVICE_COLUMNS: &str =
    "device_id, public_key_hex, label, permissions_json, paired_at_unix, revoked_at_unix";

/// The live device a used, unexpired pairing code made for `key_hex`, if
/// any (station #146). A revoked device is never resumed.
fn resumed_pairing(
    tx: &rusqlite::Transaction<'_>,
    code_hash: &str,
    key_hex: &str,
    now: i64,
) -> Result<Option<DeviceRecord>, PairError> {
    let row = tx
        .query_row(
            "SELECT d.device_id, d.public_key_hex, d.label, d.permissions_json,\n\
             d.paired_at_unix, d.revoked_at_unix\n\
             FROM device_pairing_codes c JOIN paired_devices d ON d.pairing_id = c.pairing_id\n\
             WHERE c.code_sha256 = ?1 AND c.used_at_unix IS NOT NULL\n\
             AND c.expires_at_unix > ?2 AND d.public_key_hex = ?3\n\
             AND d.revoked_at_unix IS NULL",
            params![code_hash, now, key_hex],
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
    now: i64,
) -> Result<DeviceRecord, PairError> {
    log_event(
        &tx,
        Some(&device.device_id),
        None,
        now,
        "device_pair_resumed",
        "pairing_code",
        Some(&json!({ "source": origin.source() }).to_string()),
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
            Ok((row_to_device(row)?, row.get::<_, Option<String>>(6)?))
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
         WHERE device_id = ?1 AND revoked_at_unix IS NULL",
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

#[derive(Debug, PartialEq, Eq)]
pub enum PairError {
    Rejected,
    Invalid,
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
}

#[derive(Clone)]
pub struct DeviceRegistry {
    db_path: PathBuf,
    station_id: String,
    ephemeral: Arc<Mutex<Ephemeral>>,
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
            ephemeral: Arc::new(Mutex::new(Ephemeral::default())),
        })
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

    pub fn pair(
        &self,
        origin: PairOrigin,
        code: &str,
        public_key_hex: &str,
        label: &str,
        now: i64,
    ) -> Result<DeviceRecord, PairError> {
        let key_bytes: [u8; 32] =
            unhex(&public_key_hex.to_ascii_lowercase()).ok_or(PairError::Invalid)?;
        let key = VerifyingKey::from_bytes(&key_bytes).map_err(|_| PairError::Invalid)?;
        if key.is_weak() || !valid_label(label) {
            return Err(PairError::Invalid);
        }
        let peer = origin.peer;
        // A locked-out peer may still resume a pairing it already made
        // (station #146): the lockout stops guessing new codes, and a resume
        // needs a used code and the key it was used with. Nothing else gets
        // through, and a miss while locked counts no further failure.
        let locked = self.peer_locked(peer, now);
        let mut connection = open(&self.db_path).map_err(|_| PairError::Storage)?;
        let Some(normalized) = normalize_code(code) else {
            if !locked {
                self.note_pair_failure(&connection, peer, now)
                    .map_err(|_| PairError::Storage)?;
            }
            return Err(PairError::Rejected);
        };
        let hash = code_hash(&normalized);
        let tx = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| PairError::Storage)?;
        if locked {
            let key_hex = hex(&key_bytes);
            return match resumed_pairing(&tx, &hash, &key_hex, now)? {
                Some(device) => commit_resume(tx, device, origin, now),
                None => Err(PairError::Rejected),
            };
        }
        let found: Option<(String, String, String)> = tx
            .query_row(
                "SELECT pairing_id, permissions_json, created_by FROM device_pairing_codes\n\
                 WHERE code_sha256 = ?1 AND used_at_unix IS NULL AND expires_at_unix > ?2",
                params![hash, now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(|_| PairError::Storage)?;
        let key_hex = hex(&key_bytes);
        let Some((pairing_id, permissions_json, code_created_by)) = found else {
            // Station #146: the browser stores its key before it pairs, so a
            // device whose answer was lost (or whose browser could not save
            // the device id) asks again with the same code and the same key.
            // While the code is still within its lifetime, that gets the
            // device the code already made, not a refusal. A different key
            // with a used code is refused as before.
            if let Some(device) = resumed_pairing(&tx, &hash, &key_hex, now)? {
                return commit_resume(tx, device, origin, now);
            }
            drop(tx);
            self.note_pair_failure(&connection, peer, now)
                .map_err(|_| PairError::Storage)?;
            return Err(PairError::Rejected);
        };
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
        let permissions: Vec<StationPermission> =
            serde_json::from_str(&permissions_json).map_err(|_| PairError::Storage)?;
        let device_id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "UPDATE device_pairing_codes SET used_at_unix = ?2 WHERE pairing_id = ?1",
            params![pairing_id, now],
        )
        .map_err(|_| PairError::Storage)?;
        tx.execute(
            "INSERT INTO paired_devices(device_id, public_key_hex, label, permissions_json,\n\
             pairing_id, paired_at_unix) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                device_id,
                key_hex,
                label.trim(),
                permissions_json,
                pairing_id,
                now
            ],
        )
        .map_err(|_| PairError::Storage)?;
        // Which key was paired, where the request came from, and who made the
        // code (`station-console` is the console tool). Same transaction as
        // the device row: no pairing without this record.
        let detail = json!({
            "key_fingerprint": fingerprint_of(&key_bytes),
            "source": origin.source(),
            "peer": peer.map(|address| address.to_string()),
            "code_created_by": code_created_by,
        })
        .to_string();
        log_event(
            &tx,
            Some(&device_id),
            Some(&pairing_id),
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
            permissions,
            paired_at_unix: now,
            revoked_at_unix: None,
        })
    }

    fn active_device(&self, device_id: &str) -> Option<DeviceRecord> {
        load_device(&self.db_path, device_id)
            .ok()
            .flatten()
            .filter(|d| d.revoked_at_unix.is_none())
    }

    /// Up to MAX_CHALLENGES_PER_DEVICE outstanding challenges per device; the
    /// oldest is dropped when a new one would exceed the bound.
    pub fn challenge(&self, device_id: &str, now: i64) -> Option<([u8; 32], i64)> {
        self.active_device(device_id)?;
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
        let device = self.active_device(device_id)?;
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

    /// Token -> context, re-reading the device row on every call.
    pub fn authenticate(&self, token: &[u8; 32], now: i64) -> Option<RequestContext> {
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
        let device = self.active_device(&device_id)?;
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
        .route("/api/v1/devices/pair", post(pair))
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreatePairing {
    #[serde(default)]
    permissions: Vec<StationPermission>,
}

async fn create_pairing(
    State(state): State<DeviceApiState>,
    headers: HeaderMap,
    Json(body): Json<CreatePairing>,
) -> Response {
    let actor = match admin(&state, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    match create_pairing_code(&state.db_path, &body.permissions, &actor, crate::now_unix()) {
        Ok(mut code) => {
            code.ca_sha256 = state.ca_sha256.clone();
            private_response(code, StatusCode::CREATED)
        }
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

/// Both extractors are required: a request without its listener tag or peer
/// address is refused (500) rather than recorded as `in_process`.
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
        Ok(device) => private_response(
            json!({
                "device_id": device.device_id,
                "station_id": state.registry.station_id,
                "label": device.label,
                "permissions": device.permissions,
            }),
            StatusCode::CREATED,
        ),
        // Wrong, used and expired codes are indistinguishable.
        Err(PairError::Rejected) => error(StatusCode::FORBIDDEN, "pairing_rejected"),
        Err(PairError::Invalid) => error(StatusCode::BAD_REQUEST, "invalid_request"),
        Err(PairError::Storage) => unavailable(),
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

async fn permissions(
    State(state): State<DeviceApiState>,
    ApiPath(device_id): ApiPath<String>,
    headers: HeaderMap,
    Json(body): Json<PermissionsBody>,
) -> Response {
    let actor = match admin(&state, &headers) {
        Ok(actor) => actor,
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
    fn full_flow_new_device_has_no_permissions_by_default() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, &[], "test", 100).unwrap();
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
        let token = login(&reg, &device.device_id, &k, 120).unwrap();
        let ctx = reg.authenticate(&token, 121).unwrap();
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
            let code = create_pairing_code(&db, &[], created_by, 100).unwrap();
            let device = reg
                .pair(origin, &code.code, &pub_hex(&k), "a", 101)
                .unwrap();
            let detail = paired_detail(&db, &device.device_id);
            assert_eq!(
                detail,
                json!({
                    "key_fingerprint": key_fingerprint(&pub_hex(&k)).unwrap(),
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
        let code = create_pairing_code(&db, &[], "station-console", 100).unwrap();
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
        let code = create_pairing_code(&db, &[], "device:admin-1", 100).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 120).unwrap();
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
    fn codes_are_single_use_expire_and_store_only_a_hash() {
        let (root, db, reg) = setup();
        let code =
            create_pairing_code(&db, &[StationPermission::StationStatusRead], "t", 100).unwrap();
        let stored: String = Connection::open(&db)
            .unwrap()
            .query_row("SELECT code_sha256 FROM device_pairing_codes", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(!stored.contains(&normalize_code(&code.code).unwrap()));
        let d = reg
            .pair(
                PairOrigin::IN_PROCESS,
                &code.code,
                &pub_hex(&key(1)),
                "a",
                101,
            )
            .unwrap();
        assert_eq!(d.permissions, vec![StationPermission::StationStatusRead]);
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
        let late = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let code =
            create_pairing_code(&db, &[StationPermission::StationStatusRead], "t", 100).unwrap();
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
        let code2 = create_pairing_code(&db, &[], "t", 200).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let later = create_pairing_code(&db, &[], "t", 800).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let fresh = create_pairing_code(&db, &[], "t", 131).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let c1 = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let c2 = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
        let k = key(1);
        let d = reg
            .pair(PairOrigin::IN_PROCESS, &code.code, &pub_hex(&k), "a", 101)
            .unwrap();
        let token = login(&reg, &d.device_id, &k, 110).unwrap();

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

    #[test]
    fn corrupt_stored_permissions_fail_closed() {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, &[], "t", 100).unwrap();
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
