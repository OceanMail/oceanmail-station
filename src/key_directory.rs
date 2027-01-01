//! The Server's key directory as this Station keeps it (station #812,
//! ADR-016 §2 and §7): which sealing key another Station has.
//!
//! The Server signs one record per change (`oceanmail-server`
//! `docs/KEY_DIRECTORY.md`, v1 and v2). A v2 record also carries the
//! Station's Ed25519 signing key (station #833, ADR-022 decision 4). A record
//! is trusted for its signature
//! alone, so it does not matter who handed it over: the Wharf, another
//! Station or a file. The directory's public key comes from the operator,
//! out of band, like the fingerprint of the Server's Station CA.
//!
//! - [`SignedRecord::verify`] checks the signature over the bytes as served,
//!   and only then reads them.
//! - [`KeyDirectory::add`] keeps, per call sign, the record with the highest
//!   serial. Two different records with one serial mean that the directory is
//!   broken or its key is misused: both are kept as evidence, and neither
//!   counts until a higher serial comes.
//! - [`KeyDirectory::sealing_key`] gives a key, or [`NoKey`] with the reason.
//!   Without a key the sender seals to the Server only (ADR-016 §3). It never
//!   goes back to an older record.
//! - The serial decides, not the version: a v1 record with a higher serial
//!   replaces a v2 one, and its Station then has no signing key. A record of
//!   a version this Station doesn't know is refused, but its serial still
//!   counts (rule 1), so it leaves its Station with no key.
//!
//! Records hold no secret and no personal data. Each is checked again when
//! it is read back, so a changed database row gives no key, and neither does
//! a record from a directory key this Station no longer has. That guards
//! against a damaged row, not against someone who can write the Station
//! database: a row deleted, or moved to another call sign, is not seen.
//! Whoever can write it controls the Station anyway.
//!
//! `oceanmail-station-wharf keys` fetches them ([`crate::wharf_client::control`]).
//! Nothing in the daemon seals to one yet.

use ed25519_dalek::{Signature, VerifyingKey};
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

const FORMAT: &str = "oceanmail-station-key-record";
/// The versions this Station reads. A record of another version still
/// counts by its serial ([`BadRecord::UnsupportedVersion`]).
const V1: u64 = 1;
const V2: u64 = 2;
const SEALING_ALG: &str = "x25519";
const SIGNING_ALG: &str = "ed25519";
/// Signed in front of the record, so that the directory key can sign nothing
/// that reads as something else.
const SIGNATURE_CONTEXT: &[u8] = b"OceanMail station key record v1\0";
/// A v1 record is about 600 bytes, a v2 one about 750. A longer one is
/// refused unread.
pub const MAX_RECORD_BYTES: usize = 4096;

/// The directory's Ed25519 public key, given to this Station at setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectoryKey(VerifyingKey);

impl DirectoryKey {
    /// The key as `oceanmail-server key-directory show` prints it: base64url
    /// of 32 bytes.
    pub fn parse(text: &str) -> Option<Self> {
        let bytes: [u8; 32] = unb64(text.trim())?.try_into().ok()?;
        let key = VerifyingKey::from_bytes(&bytes).ok()?;
        (!key.is_weak()).then_some(Self(key))
    }

    /// First 16 bytes of the SHA-256 of the raw key, in hex.
    pub fn id(&self) -> String {
        short_id(self.0.as_bytes())
    }
}

/// A record as the directory serves it. All three fields are text; the first
/// two are base64url without padding.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedRecord {
    pub record: String,
    pub signature: String,
    pub directory_key_id: String,
}

/// Why a record is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadRecord {
    /// Signed by another directory key than this Station's.
    OtherDirectoryKey,
    /// Not base64url, or too long.
    Encoding,
    /// The signature is not the directory's.
    Signature,
    /// Signed by the directory, but not a well-formed v1 or v2 record.
    Format,
    /// Signed by the directory, but of a version this Station doesn't know.
    /// [`KeyDirectory::add`] still keeps its serial (rule 1): it replaces
    /// every lower serial of its Station, and gives no key.
    UnsupportedVersion,
}

impl fmt::Display for BadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OtherDirectoryKey => "signed by another directory key",
            Self::Encoding => "not base64url, or too long",
            Self::Signature => "the signature is wrong",
            Self::Format => "not a well-formed v1 or v2 Station key record",
            Self::UnsupportedVersion => "a Station key record version this Station does not know",
        })
    }
}

/// What a checked record says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyRecord {
    pub call_sign: String,
    /// Per Station, from 1, only increasing.
    pub serial: i64,
    pub content: Content,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Content {
    Key(SealingKey),
    /// Withdraws every lower serial of this Station.
    Revocation,
}

/// A Station's key to seal to. Times are Unix seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SealingKey {
    /// X25519.
    pub public: [u8; 32],
    /// First 16 bytes of the SHA-256 of the key, in hex.
    pub key_id: String,
    pub not_before: i64,
    /// The first second in which the key no longer counts.
    pub not_after: i64,
    /// The Station's signing key, from a v2 record; `None` from a v1 one.
    /// The record's validity covers it too.
    pub signing_key: Option<StationSigningKey>,
}

/// A Station's Ed25519 signing key, as a v2 record publishes it: what its
/// signatures are checked against (the gateway API's push, `GATEWAY_API.md`
/// 5.2). The directory checks only that it is 32 bytes, not all zero, and not
/// the sealing key. Use [`StationSigningKey::verifying_key`] to check a
/// signature: it also refuses a key that is not a usable curve point.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StationSigningKey {
    pub public: [u8; 32],
    /// First 16 bytes of the SHA-256 of the key, in hex.
    pub key_id: String,
}

impl StationSigningKey {
    /// The key to check this Station's signatures with. `None` for a key that
    /// does not decompress or has small order (`KEY_DIRECTORY.md`, record v2).
    pub fn verifying_key(&self) -> Option<VerifyingKey> {
        let key = VerifyingKey::from_bytes(&self.public).ok()?;
        (!key.is_weak()).then_some(key)
    }
}

/// What every version shares: enough to count a record's serial (rule 1).
#[derive(Deserialize)]
struct Head {
    format: String,
    v: u64,
    call_sign: String,
    serial: i64,
}

/// The rest of a v1 or v2 record, after its [`Head`].
#[derive(Deserialize)]
struct Wire {
    kind: String,
    key_id: Option<String>,
    sealing_key: Option<WireKey>,
    tls_cert_sha256: Option<String>,
    not_before: String,
    not_after: Option<String>,
    directory_key_id: String,
    /// v2 only. Outer `None`: the field is absent; `Some(None)`: `null`.
    #[serde(default, deserialize_with = "present")]
    signing_key_id: Option<Option<String>>,
    /// v2 only, as `signing_key_id`.
    #[serde(default, deserialize_with = "present")]
    signing_key: Option<Option<WireKey>>,
}

/// A field that is there, `null` or not, as opposed to one that is absent.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// A record that checks out: its serial counts. `content` is `None` for a
/// version this Station doesn't know.
struct Checked {
    call_sign: String,
    serial: i64,
    content: Option<Content>,
}

#[derive(Deserialize)]
struct WireKey {
    alg: String,
    public_key: String,
}

impl SignedRecord {
    /// Rule 1 of `KEY_DIRECTORY.md`: the directory key's id, the signature
    /// over the bytes as served, then the shape, strict both ways. A record
    /// of a version this Station doesn't know is
    /// [`BadRecord::UnsupportedVersion`].
    pub fn verify(&self, directory: &DirectoryKey) -> Result<KeyRecord, BadRecord> {
        let checked = self.check(directory)?;
        Ok(KeyRecord {
            call_sign: checked.call_sign,
            serial: checked.serial,
            content: checked.content.ok_or(BadRecord::UnsupportedVersion)?,
        })
    }

    /// As [`SignedRecord::verify`], but a signed record of an unknown
    /// version that names its call sign and serial checks out, with no
    /// content, so that its serial counts.
    fn check(&self, directory: &DirectoryKey) -> Result<Checked, BadRecord> {
        let id = directory.id();
        if self.directory_key_id != id {
            return Err(BadRecord::OtherDirectoryKey);
        }
        if self.record.len() > MAX_RECORD_BYTES.div_ceil(3) * 4 {
            return Err(BadRecord::Encoding);
        }
        let bytes = unb64(&self.record).ok_or(BadRecord::Encoding)?;
        let signature: [u8; 64] = unb64(&self.signature)
            .and_then(|s| s.try_into().ok())
            .ok_or(BadRecord::Encoding)?;
        let signed = [SIGNATURE_CONTEXT, &bytes].concat();
        directory
            .0
            .verify_strict(&signed, &Signature::from_bytes(&signature))
            .map_err(|_| BadRecord::Signature)?;

        let head: Head = serde_json::from_slice(&bytes).map_err(|_| BadRecord::Format)?;
        if head.format != FORMAT || head.serial < 1 || head.call_sign.is_empty() {
            return Err(BadRecord::Format);
        }
        if head.v != V1 && head.v != V2 {
            return Ok(Checked {
                call_sign: head.call_sign,
                serial: head.serial,
                content: None,
            });
        }
        let wire: Wire = serde_json::from_slice(&bytes).map_err(|_| BadRecord::Format)?;
        if wire.directory_key_id != id {
            return Err(BadRecord::Format);
        }
        // v1 has neither signing field, v2 both, `null` or not.
        let signing = match (head.v, &wire.signing_key_id, &wire.signing_key) {
            (V1, None, None) => None,
            (V2, Some(id), Some(key)) => Some((id.as_deref(), key.as_ref())),
            _ => return Err(BadRecord::Format),
        };
        let content = match wire.kind.as_str() {
            "key" => Content::Key(wire.sealing_key(signing).ok_or(BadRecord::Format)?),
            "revocation"
                if wire.key_id.is_none()
                    && wire.sealing_key.is_none()
                    && wire.tls_cert_sha256.is_none()
                    && wire.not_after.is_none()
                    && signing.is_none_or(|(id, key)| id.is_none() && key.is_none()) =>
            {
                Content::Revocation
            }
            _ => return Err(BadRecord::Format),
        };
        Ok(Checked {
            call_sign: head.call_sign,
            serial: head.serial,
            content: Some(content),
        })
    }
}

impl Wire {
    /// The key of a `key` record. `signing` is `None` for v1, and for v2 the
    /// `signing_key_id` and `signing_key`, which must then both be there.
    fn sealing_key(&self, signing: Option<(Option<&str>, Option<&WireKey>)>) -> Option<SealingKey> {
        self.tls_cert_sha256.as_ref()?;
        let key = self.sealing_key.as_ref()?;
        let public: [u8; 32] = unb64(&key.public_key)?.try_into().ok()?;
        let key_id = short_id(&public);
        if key.alg != SEALING_ALG || self.key_id.as_ref() != Some(&key_id) {
            return None;
        }
        let signing_key = match signing {
            None => None,
            Some((id, key)) => Some(signing_key(id?, key?, &public)?),
        };
        Some(SealingKey {
            public,
            key_id,
            not_before: unix(&self.not_before)?,
            not_after: unix(self.not_after.as_ref()?)?,
            signing_key,
        })
    }
}

/// A v2 record's signing key, as the directory checks it: `ed25519`, 32
/// bytes, not all zero, not the sealing key's bytes (the push check needs
/// the two apart), and `id` its id.
fn signing_key(id: &str, key: &WireKey, sealing: &[u8; 32]) -> Option<StationSigningKey> {
    let public: [u8; 32] = unb64(&key.public_key)?.try_into().ok()?;
    let key_id = short_id(&public);
    if key.alg != SIGNING_ALG || public == [0; 32] || &public == sealing || id != key_id {
        return None;
    }
    Some(StationSigningKey { public, key_id })
}

/// Why there is no key to seal to for a Station. In every case: seal to the
/// Server only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoKey {
    /// No record of that call sign.
    Unknown,
    /// Its newest record withdraws its keys.
    Revoked,
    /// Its newest key counts only from a later time.
    NotYetValid,
    /// Its newest key is past its end.
    Expired,
    /// Two different records with the newest serial. Neither is trusted.
    Conflict,
    /// Its newest record is of a version this Station doesn't know.
    UnsupportedVersion,
    /// A stored record of this Station under this directory key no longer
    /// checks out, and it may be the newest. What the directory said is
    /// unknown, so no key, until a higher serial comes. This catches a
    /// damaged row (corruption, a bad edit), not someone who can write the
    /// database: a deleted row, or one moved to another call sign, leaves
    /// nothing behind to see.
    Damaged,
}

impl fmt::Display for NoKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "no key record for this Station",
            Self::Revoked => "the Station's key was revoked",
            Self::NotYetValid => "the Station's key is not valid yet",
            Self::Expired => "the Station's key has expired",
            Self::Conflict => "two different key records with one serial: the directory is broken or its key is misused",
            Self::UnsupportedVersion => "the Station's newest key record is of a version this Station does not know",
            Self::Damaged => "a stored key record no longer checks out: the Station database was changed",
        })
    }
}

/// What became of the records given to [`KeyDirectory::add`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Added {
    /// Call signs with a new newest record.
    pub changed: Vec<String>,
    /// Call signs that got a second, different record with the newest serial.
    pub conflicts: Vec<String>,
    /// Already held, or older than what is held.
    pub nothing_new: usize,
    /// Refused, by place in the list. The other records were still taken.
    /// A record of an unknown version is refused, but its serial still
    /// counts, so it can be in `changed` or `conflicts` too.
    pub refused: Vec<(usize, BadRecord)>,
}

/// Create the table if it does not exist, in the Station's state database.
pub fn initialize(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS station_key_record (
             call_sign TEXT NOT NULL,
             serial INTEGER NOT NULL CHECK (serial > 0),
             record TEXT NOT NULL,
             signature TEXT NOT NULL,
             directory_key_id TEXT NOT NULL,
             received_at_unix INTEGER NOT NULL,
             PRIMARY KEY (call_sign, serial, record)
         );",
    )
}

/// The checked records in the Station's database, under one directory key.
pub struct KeyDirectory {
    key: DirectoryKey,
}

/// A stored record that still checks out.
struct Held {
    serial: i64,
    record: String,
    /// `None`: a version this Station doesn't know.
    content: Option<Content>,
}

/// What [`KeyDirectory::newest`] found for one call sign.
struct Newest {
    /// The records with the highest serial that check out: none, one, or
    /// more than one when they conflict.
    held: Vec<Held>,
    /// The highest stored serial of a row under this directory key that
    /// does not check out, if it is not below `held`'s. Such a row may be a
    /// newer record, or one of a conflict, so it is not left out quietly.
    damaged: Option<i64>,
}

impl Newest {
    /// The serial a new record must pass.
    fn serial(&self) -> i64 {
        let held = self.held.first().map_or(0, |h| h.serial);
        self.damaged.map_or(held, |d| d.max(held))
    }
}

impl KeyDirectory {
    pub fn new(key: DirectoryKey) -> Self {
        Self { key }
    }

    /// Check records from any source and keep what is new, all in one
    /// transaction. `now` is Unix seconds, kept as evidence of the arrival.
    pub fn add(
        &self,
        connection: &mut Connection,
        records: &[SignedRecord],
        now: i64,
    ) -> rusqlite::Result<Added> {
        let mut added = Added::default();
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (place, signed) in records.iter().enumerate() {
            let new = match signed.check(&self.key) {
                Ok(new) => {
                    if new.content.is_none() {
                        added.refused.push((place, BadRecord::UnsupportedVersion));
                    }
                    new
                }
                Err(why) => {
                    added.refused.push((place, why));
                    continue;
                }
            };
            let newest = self.newest(&tx, &new.call_sign)?;
            let (held, serial) = (&newest.held, newest.serial());
            // Two rows are the conflict; a third would say nothing more. A
            // damaged row with this serial counts as one of the two.
            let rows = held.iter().filter(|h| h.serial == serial).count()
                + usize::from(newest.damaged == Some(serial));
            if new.serial < serial
                || (new.serial == serial
                    && (rows > 1 || held.iter().any(|h| h.record == signed.record)))
            {
                added.nothing_new += 1;
                continue;
            }
            tx.execute(
                "INSERT OR REPLACE INTO station_key_record \
                 (call_sign, serial, record, signature, directory_key_id, received_at_unix) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    new.call_sign,
                    new.serial,
                    signed.record,
                    signed.signature,
                    signed.directory_key_id,
                    now
                ],
            )?;
            if new.serial == serial {
                // Only the latest conflict is kept, so that a directory key
                // in the wrong hands cannot fill the disk. A damaged row stays
                // until a higher serial arrives: its stored serial may be
                // lower than the serial it was signed at.
                if newest.damaged.is_none() {
                    tx.execute(
                        "DELETE FROM station_key_record WHERE call_sign = ?1 AND serial < ?2",
                        params![new.call_sign, serial],
                    )?;
                }
                added.conflicts.push(new.call_sign);
            } else {
                // Everything older goes, except the records of a conflict.
                tx.execute(
                    "DELETE FROM station_key_record WHERE call_sign = ?1 AND serial < ?2 \
                     AND (SELECT COUNT(*) FROM station_key_record AS same \
                          WHERE same.call_sign = station_key_record.call_sign \
                          AND same.serial = station_key_record.serial) < 2",
                    params![new.call_sign, new.serial],
                )?;
                added.changed.push(new.call_sign);
            }
        }
        tx.commit()?;
        Ok(added)
    }

    /// The key to seal to for `call_sign` at `now` (Unix seconds).
    pub fn sealing_key(
        &self,
        connection: &Connection,
        call_sign: &str,
        now: i64,
    ) -> rusqlite::Result<Result<SealingKey, NoKey>> {
        let Newest { mut held, damaged } = self.newest(connection, call_sign)?;
        if damaged.is_some() {
            return Ok(Err(NoKey::Damaged));
        }
        Ok(match (held.pop(), held.is_empty()) {
            (None, _) => Err(NoKey::Unknown),
            (Some(_), false) => Err(NoKey::Conflict),
            (Some(one), true) => match one.content {
                None => Err(NoKey::UnsupportedVersion),
                Some(Content::Revocation) => Err(NoKey::Revoked),
                Some(Content::Key(key)) if now < key.not_before => Err(NoKey::NotYetValid),
                Some(Content::Key(key)) if now >= key.not_after => Err(NoKey::Expired),
                Some(Content::Key(key)) => Ok(key),
            },
        })
    }

    /// The stored records with the highest serial for `call_sign`. A row
    /// of another directory key does not count: after the key changed, its
    /// records say nothing. A row under this key that does not check out (a
    /// changed signature, record or call sign) is reported by its stored
    /// serial, so it cannot quietly end a conflict or let an older key back.
    fn newest(&self, connection: &Connection, call_sign: &str) -> rusqlite::Result<Newest> {
        let mut statement = connection.prepare_cached(
            "SELECT record, signature, directory_key_id, serial FROM station_key_record \
             WHERE call_sign = ?1",
        )?;
        let rows = statement.query_map([call_sign], |row| {
            Ok((
                SignedRecord {
                    record: row.get(0)?,
                    signature: row.get(1)?,
                    directory_key_id: row.get(2)?,
                },
                row.get::<_, i64>(3)?,
            ))
        })?;
        let mut held = Vec::new();
        let mut damaged = None;
        for row in rows {
            let (signed, serial) = row?;
            match signed.check(&self.key) {
                Ok(checked) if checked.call_sign == call_sign && checked.serial == serial => held
                    .push(Held {
                        serial: checked.serial,
                        record: signed.record,
                        content: checked.content,
                    }),
                Err(BadRecord::OtherDirectoryKey) => {}
                // Signed, but its row was changed: the signed serial counts
                // too, so a lowered `serial` column can't end a conflict or
                // let an older key back.
                Ok(checked) => damaged = damaged.max(Some(serial.max(checked.serial))),
                // Under this key (`verify` checks the key id first).
                Err(_) => damaged = damaged.max(Some(serial)),
            }
        }
        let highest = held.iter().map(|h| h.serial).max();
        held.retain(|h| Some(h.serial) == highest);
        Ok(Newest {
            damaged: damaged.filter(|d| highest.is_none_or(|h| *d >= h)),
            held,
        })
    }
}

fn unix(text: &str) -> Option<i64> {
    OffsetDateTime::parse(text, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

fn short_id(key: &[u8; 32]) -> String {
    Sha256::digest(key)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Base64url without padding (RFC 4648 §5). Bits left over must be zero, so
/// every value has one spelling.
fn unb64(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut held, mut bits) = (0u32, 0);
    for c in text.bytes() {
        let value = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        held = (held << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((held >> bits) as u8);
            held &= (1 << bits) - 1;
        }
    }
    (held == 0 && bits < 6).then_some(out)
}

#[cfg(test)]
mod tests;
