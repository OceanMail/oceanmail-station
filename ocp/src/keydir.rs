// SPDX-License-Identifier: AGPL-3.0-only
//! Lab OCP link keys (ADR-026 §1 and §7, station #311, slice 3 of #208).
//!
//! Until the Server-signed key directory exists (server #21), a lab run
//! makes throwaway link keys on the machine that uses them (Primary's
//! ruling on squad-ops #24, Q17 option A). They are never committed, and
//! they load only in lab mode: [`LabKeys::open`] refuses them otherwise.
//! The Server directory replaces this module later with no wire change.
//!
//! A lab key directory holds two kinds of file, both plain text:
//!
//! ```text
//! NAME.pub      published half, copied to every peer's directory
//!   oceanmail-ocp lab link key 1
//!   station NAME
//!   key_id lab-<16 hex>
//!   public <64 hex>
//!   not_after <unix seconds>
//!
//! NAME.secret   own secret half, mode 0600, never leaves the machine
//!   oceanmail-ocp lab link secret 1
//!   station NAME
//!   secret <64 hex>
//! ```
//!
//! During a rotation (station #336, ADR-026 §1) a Station publishes its old
//! and new key in one `NAME.pub`, one record after the other, each starting
//! with the magic line. A peer then accepts either key id in a HELLO while
//! that key is valid ([`LabKeys::peer_key`]), and calls the Station with
//! the key valid longest ([`LabKeys::peer`]). An expired key counts as
//! unknown.
//!
//! `key_id` is `lab-` and the first 8 bytes of SHA-256 over the public key,
//! in hex. The secret is never printed: not in logs, errors or `Debug`.
//!
//! On Unix a `NAME.secret` that group or others can read (any of the mode
//! bits `0o077`, so 0640 and 0644 alike) is refused, as ssh refuses a
//! private key file; the error names the file and the `chmod 600` that
//! fixes it (station #337). On other targets the check is skipped: Windows
//! ACLs are not inspected, so there the directory's own access rights are
//! the only protection. Keep lab key directories in a per-user location.
//!
//! Our own key is checked at [`LabKeys::open`] too (station #373): once
//! `now` is past its `not_after` (one week after it was made), the pair is
//! moved aside as `NAME.pub.expired-<date>` and `NAME.secret.expired-<date>`
//! (UTC date of `now`; `.2`, `.3`, ... if that name is taken) and a fresh
//! pair is made, with one line on stderr saying so. Lab keys are throwaway
//! and only ever load in lab mode, so remaking is safe, and it keeps a lab
//! Station that runs past a week from presenting a key every peer rejects
//! as expired. Peers need the new `NAME.pub` copied to them, as for any new
//! lab key.
//!
//! A `NAME.secret` without its `NAME.pub` (writing the `.pub` failed after
//! the secret was written, or the file was removed) is repaired at
//! [`LabKeys::open`] (station #374): the `.pub` is rebuilt from the secret,
//! with `not_after` one week after the secret file's modification time,
//! and one line on stderr says so. That is when the secret was made unless
//! the directory was copied without keeping modification times, which
//! restarts the week. An existing `.pub` that does not match its secret is
//! still refused, naming the file. Each file is written to a temp file,
//! synced and hard-linked into place, so a failed write leaves no empty or
//! truncated key file (#374 review N1) and a key file is never replaced,
//! even by a second start at the same moment (#436 review B1).
//!
//! Analogy: before the harbour office prints call sign cards, each boat in
//! a practice run writes its own card for the day and hands copies round.
//! The cards are thrown away after the run and never accepted for real mail.

use crate::auth::{LinkKey, KEY_LEN};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fmt, fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};
use zeroize::Zeroize;

const PUB_MAGIC: &str = "oceanmail-ocp lab link key 1";
const SECRET_MAGIC: &str = "oceanmail-ocp lab link secret 1";

/// How long a freshly generated lab key is valid: one week.
pub const DEFAULT_VALID_SECS: u64 = 7 * 24 * 3600;

/// Whether the process runs in lab mode. Only [`LabMode::Lab`] may load or
/// make lab keys; the Station mail path passes [`LabMode::NotLab`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LabMode {
    /// A lab or test run: lab keys may be loaded and made.
    Lab,
    /// Anything else, the Station mail path included: lab keys are refused.
    NotLab,
}

/// A peer's published link key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerKey {
    /// The peer Station's name, as in its HELLO and its `NAME.pub` file.
    pub station: String,
    /// The key id the peer names in its 0.3 HELLO: `lab-` and 16 hex digits
    /// (see the module docs).
    pub key_id: String,
    /// The X25519 public key ([`KEY_LEN`] bytes).
    pub public: [u8; KEY_LEN],
    /// Unix seconds after which the key is expired (ADR-026 §5).
    pub not_after: u64,
}

/// Why no usable key was found for a peer. Under `peer_auth = require` both
/// end the session with "unknown peer key" and the item stays queued
/// (ADR-026 §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyLookup {
    /// No published key for that Station, or none with that key id.
    Unknown,
    /// Keys are published for that Station, but the one wanted is past its
    /// `not_after`.
    Expired,
}

impl fmt::Display for KeyLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            KeyLookup::Unknown => "unknown peer key",
            KeyLookup::Expired => "unknown peer key (expired)",
        })
    }
}

/// Own link key plus the published keys of the peers, as loaded from one
/// lab key directory.
pub struct LabKeys {
    station: String,
    key_id: String,
    own: LinkKey,
    /// Every published key of each peer (more than one during a rotation).
    peers: HashMap<String, Vec<PeerKey>>,
}

impl fmt::Debug for LabKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // `LinkKey`'s own Debug shows the public half only.
        f.debug_struct("LabKeys")
            .field("station", &self.station)
            .field("key_id", &self.key_id)
            .field("own", &self.own)
            .field("peers", &self.peers.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl LabKeys {
    /// Load the lab key directory `dir` for `station`, making a throwaway
    /// key pair first if `station` has none there yet, or if its own key
    /// is past `not_after` at `now` (the old pair is kept, see the module
    /// docs). Refused outside lab mode. Every `*.pub` file other than our
    /// own is a peer key; a file that does not parse is an error, never
    /// skipped.
    pub fn open(dir: &Path, station: &str, mode: LabMode, now: u64) -> Result<Arc<Self>, String> {
        if mode != LabMode::Lab {
            return Err("lab link keys are refused outside lab mode".into());
        }
        check_station_name(station)?;
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let secret_path = dir.join(format!("{station}.secret"));
        finish_retire(dir, station)?;
        if !secret_path.exists() {
            generate(dir, station, now + DEFAULT_VALID_SECS)?;
        } else if !pub_path(dir, station).exists() {
            rebuild_pub(dir, station)?;
        }
        let (mut own, mut own_pub) = read_own(dir, station)?;
        if now > own_pub.not_after {
            let moved = retire(dir, station, now)?;
            generate(dir, station, now + DEFAULT_VALID_SECS)?;
            (own, own_pub) = read_own(dir, station)?;
            eprintln!(
                "OCP lab link key for {station} expired {}: kept as {}; new key {} valid until {} \
                 (copy {station}.pub to the peers)",
                utc_date(moved.0),
                moved.1.display(),
                own_pub.key_id,
                utc_date(own_pub.not_after)
            );
        }
        let mut peers = HashMap::new();
        let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        for entry in entries {
            let path = entry.map_err(|e| e.to_string())?.path();
            if path.extension().and_then(|x| x.to_str()) != Some("pub") {
                continue;
            }
            let keys = read_pubs(&path)?;
            let name = keys[0].station.clone();
            if name == station {
                continue;
            }
            if peers.insert(name, keys).is_some() {
                return Err(format!("{}: station listed twice", path.display()));
            }
        }
        Ok(Arc::new(Self {
            station: station.to_string(),
            key_id: own_pub.key_id,
            own,
            peers,
        }))
    }

    /// Our own Station name, as passed to [`LabKeys::open`].
    pub fn station(&self) -> &str {
        &self.station
    }

    /// Our own key id, as sent in our 0.3 HELLO.
    pub fn key_id(&self) -> &str {
        &self.key_id
    }

    /// Our own link key pair, for our side of the 0.3 handshake. Its
    /// `Debug` shows the public half only.
    pub fn own(&self) -> &LinkKey {
        &self.own
    }

    /// The key to call `station` with: of its published keys not expired
    /// at `now`, the one valid longest (during a rotation, the new one).
    /// `Expired` when it has keys but all are expired.
    pub fn peer(&self, station: &str, now: u64) -> Result<&PeerKey, KeyLookup> {
        let keys = self.peers.get(station).ok_or(KeyLookup::Unknown)?;
        keys.iter()
            .filter(|k| now <= k.not_after)
            .max_by_key(|k| k.not_after)
            .ok_or(KeyLookup::Expired)
    }

    /// The published key `key_id` of `station`, as named in its HELLO
    /// (station #336): during a rotation either key authenticates while it
    /// is valid. An expired key counts as unknown (ADR-026 §5), reported as
    /// `Expired`.
    pub fn peer_key(&self, station: &str, key_id: &str, now: u64) -> Result<&PeerKey, KeyLookup> {
        let k = self
            .peers
            .get(station)
            .and_then(|keys| keys.iter().find(|k| k.key_id == key_id))
            .ok_or(KeyLookup::Unknown)?;
        if now > k.not_after {
            return Err(KeyLookup::Expired);
        }
        Ok(k)
    }
}

/// Write the missing `NAME.pub` for an existing `NAME.secret`: the same
/// key, `not_after` one week after the secret file was last modified. For a
/// file `generate` wrote that is its creation, so a rebuild does not extend
/// the key's life, unless the directory was copied without keeping
/// modification times (#374 review N2). Logs one line; never the secret.
fn rebuild_pub(dir: &Path, station: &str) -> Result<(), String> {
    let secret_path = dir.join(format!("{station}.secret"));
    let key = read_secret(&secret_path, station)?;
    let made = fs::metadata(&secret_path)
        .and_then(|m| m.modified())
        .map_err(|e| format!("{}: {e}", secret_path.display()))?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let not_after = made.saturating_add(DEFAULT_VALID_SECS);
    let public = key.public_bytes();
    let id = key_id(&public);
    let text = format!(
        "{PUB_MAGIC}\nstation {station}\nkey_id {id}\npublic {}\nnot_after {not_after}\n",
        hex(&public)
    );
    let path = pub_path(dir, station);
    write_new(&path, text.as_bytes(), false)?;
    eprintln!(
        "OCP lab link key for {station}: {} was missing, rebuilt from {} (key {id}, valid until {})",
        path.display(),
        secret_path.display(),
        utc_date(not_after)
    );
    Ok(())
}

/// Our own secret and its record in our published key file, which may
/// also list another key of ours during a rotation (station #336).
fn read_own(dir: &Path, station: &str) -> Result<(LinkKey, PeerKey), String> {
    let own = read_secret(&dir.join(format!("{station}.secret")), station)?;
    let pub_path = pub_path(dir, station);
    let own_pub = read_pubs(&pub_path)?
        .into_iter()
        .find(|k| k.station == station && k.public == own.public_bytes())
        .ok_or_else(|| format!("{}: does not match {station}.secret", pub_path.display()))?;
    Ok((own, own_pub))
}

/// Move an expired own key pair aside as `NAME.pub.expired-<date>` and
/// `NAME.secret.expired-<date>` (`now`'s UTC date, then `.2`, `.3`, ...
/// while the name is taken). The `.pub` goes first; a crash in between
/// leaves the secret without its `.pub`, which [`finish_retire`] completes
/// at the next start. Returns the old `not_after` and where the secret went.
fn retire(dir: &Path, station: &str, now: u64) -> Result<(u64, PathBuf), String> {
    let old = read_own(dir, station)?.1.not_after;
    let date = utc_date(now);
    let free = |n: u32| {
        let tag = if n == 1 {
            format!("expired-{date}")
        } else {
            format!("expired-{date}.{n}")
        };
        let p = dir.join(format!("{station}.pub.{tag}"));
        let s = dir.join(format!("{station}.secret.{tag}"));
        (!p.exists() && !s.exists()).then_some((p, s))
    };
    let (p, s) = (1..).find_map(free).expect("some suffix is free");
    let mv = |from: PathBuf, to: &Path| {
        fs::rename(&from, to).map_err(|e| format!("{}: {e}", from.display()))
    };
    mv(pub_path(dir, station), &p)?;
    mv(dir.join(format!("{station}.secret")), &s)?;
    Ok((old, s))
}

/// Finish a [`retire`] that stopped between its two renames: `NAME.secret`
/// is there, `NAME.pub` is not, and a `NAME.pub.expired-<tag>` holds the
/// secret's own key. The secret then follows it to `NAME.secret.expired-<tag>`,
/// and `open` goes on to make a fresh pair. In any other state this does
/// nothing (a missing `.pub` with no matching retired one is rebuilt from
/// the secret instead, [`rebuild_pub`]).
fn finish_retire(dir: &Path, station: &str) -> Result<(), String> {
    let secret_path = dir.join(format!("{station}.secret"));
    if !secret_path.exists() || pub_path(dir, station).exists() {
        return Ok(());
    }
    let public = read_secret(&secret_path, station)?.public_bytes();
    let prefix = format!("{station}.pub.expired-");
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let name = entry.map_err(|e| e.to_string())?.file_name();
        let Some(tag) = name.to_str().and_then(|n| n.strip_prefix(&prefix)) else {
            continue;
        };
        let retired = dir.join(&name);
        // Its name ends in the tag, so only its key is compared.
        let holds_ours = fs::read_to_string(&retired).ok().is_some_and(|t| {
            fields(&t, PUB_MAGIC).and_then(|f| f.get("public").and_then(|v| parse_key(v)))
                == Some(public)
        });
        if !holds_ours {
            continue;
        }
        let to = dir.join(format!("{station}.secret.expired-{tag}"));
        if to.exists() {
            return Err(format!(
                "{}: cannot finish retiring the expired key, {} exists",
                secret_path.display(),
                to.display()
            ));
        }
        fs::rename(&secret_path, &to).map_err(|e| format!("{}: {e}", secret_path.display()))?;
        eprintln!(
            "OCP lab link key for {station}: finished retiring the expired key interrupted \
             after {}: secret kept as {}",
            retired.display(),
            to.display()
        );
        return Ok(());
    }
    Ok(())
}

/// `YYYY-MM-DD` (UTC) of unix seconds; the plain number if out of range.
fn utc_date(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(|s| time::OffsetDateTime::from_unix_timestamp(s).ok())
        .map(|t| t.date().to_string())
        .unwrap_or_else(|| secs.to_string())
}

/// Make a fresh lab key pair for `station` in `dir` (station #339): the
/// `lab-keygen` example's work. Refused outside lab mode, and refused if
/// `station.secret` already exists (it never replaces a key). Writes
/// `station.secret` (mode 0600) and `station.pub`, valid for one week from
/// `now`, and returns the text of `station.pub` to hand to the peers. The
/// secret is never returned or printed.
pub fn keygen(dir: &Path, station: &str, mode: LabMode, now: u64) -> Result<String, String> {
    if mode != LabMode::Lab {
        return Err("lab link keys are refused outside lab mode".into());
    }
    check_station_name(station)?;
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let secret_path = dir.join(format!("{station}.secret"));
    if secret_path.exists() {
        return Err(format!(
            "{}: already exists; a lab key is never replaced (move it aside first)",
            secret_path.display()
        ));
    }
    generate(dir, station, now + DEFAULT_VALID_SECS)?;
    let path = pub_path(dir, station);
    fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))
}

/// `lab-` and the first 8 bytes of SHA-256 over the public key, in hex.
pub fn key_id(public: &[u8; KEY_LEN]) -> String {
    let d = Sha256::digest(public);
    format!("lab-{}", hex(&d[..8]))
}

/// Write a fresh throwaway key pair for `station` into `dir`:
/// `station.secret` (mode 0600, written first) and `station.pub`.
///
/// Refused before anything is written if `station.pub` is already there
/// without its secret (station #443 review B1): writing a new secret beside
/// it would leave a pair that never matches, so every later start or
/// `keygen` would fail. Retiring moves the `.pub` first, so a lone `.pub`
/// is never left by a crash; it is an operator's copy or a deleted secret.
fn generate(dir: &Path, station: &str, not_after: u64) -> Result<(), String> {
    let pub_file = pub_path(dir, station);
    if pub_file.exists() {
        return Err(format!(
            "{}: exists without {station}.secret; a lab key is never replaced \
             (move it aside first)",
            pub_file.display()
        ));
    }
    let secret = x25519_dalek::StaticSecret::random().to_bytes();
    write_pair(dir, station, secret, not_after)
}

/// Write the key pair for `secret` as `station.secret` (mode 0600, written
/// first) and `station.pub`. [`generate`] passes a fresh secret; the 0.3
/// test vectors (station #338) pass fixed ones.
pub(crate) fn write_pair(
    dir: &Path,
    station: &str,
    mut secret: [u8; KEY_LEN],
    not_after: u64,
) -> Result<(), String> {
    let key = LinkKey::from_secret_bytes(secret);
    let mut text = format!(
        "{SECRET_MAGIC}\nstation {station}\nsecret {}\n",
        hex(&secret)
    );
    secret.zeroize();
    let res = write_new(
        &dir.join(format!("{station}.secret")),
        text.as_bytes(),
        true,
    );
    text.zeroize();
    res?;
    let public = key.public_bytes();
    let text = format!(
        "{PUB_MAGIC}\nstation {station}\nkey_id {}\npublic {}\nnot_after {not_after}\n",
        key_id(&public),
        hex(&public)
    );
    write_new(&dir.join(format!("{station}.pub")), text.as_bytes(), false)
}

/// Write `bytes` as a new file at `path`, never over an existing one, so
/// that `path` either does not exist or holds all of `bytes`. The bytes go
/// to a temp file with a name no other writer uses ([`tmp_path`]), are
/// synced, and the temp file is then published with a hard link to `path`,
/// which fails if `path` already exists, even when another start of the
/// same Station creates it at the same moment (#436 review B1). The temp
/// name is removed whatever happens, and the directory is synced. A write
/// that fails part way (a full disk, a crash) leaves no empty or truncated
/// `NAME.pub` or `NAME.secret` behind to fail every later start (#374
/// review N1). `private` makes it mode 0600, else 0644.
pub(crate) fn write_new(path: &Path, bytes: &[u8], private: bool) -> Result<(), String> {
    let err = |e: std::io::Error| format!("{}: {e}", path.display());
    if path.exists() {
        return Err(err(std::io::ErrorKind::AlreadyExists.into()));
    }
    let tmp = tmp_path(path);
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(if private { 0o600 } else { 0o644 });
    }
    #[cfg(not(unix))]
    let _ = private;
    let written = o.open(&tmp).and_then(|mut f| {
        f.write_all(bytes)?;
        f.sync_all()
    });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(format!("{}: {e}", tmp.display()));
    }
    let linked = fs::hard_link(&tmp, path);
    let _ = fs::remove_file(&tmp);
    linked.map_err(err)?;
    sync_parent(path).map_err(err)
}

/// `<path>.tmp.<pid>.<n>`: where [`write_new`] writes before publishing.
/// The process id and a per-process counter keep two writers (two starts
/// on one key directory, or two threads) off each other's temp file. Its
/// extension is never `pub`, so one left by a crash is never read as a
/// peer key; it is harmless and is not removed.
fn tmp_path(path: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}.{n}", std::process::id()));
    path.with_file_name(name)
}

/// Sync the directory holding `path`, so a rename into it is durable.
fn sync_parent(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let dir = path.parent().filter(|d| !d.as_os_str().is_empty());
        fs::File::open(dir.unwrap_or(Path::new(".")))?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

/// Every key record in a `.pub` file (station #336: during a rotation a
/// Station publishes its old and new key in one file, each record starting
/// with the magic line). All records must name the file's station, and no
/// key id may repeat.
fn read_pubs(path: &Path) -> Result<Vec<PeerKey>, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let bad = |why: &str| format!("{}: {why}", path.display());
    let mut records: Vec<String> = Vec::new();
    for line in text.lines() {
        if line.trim_end() == PUB_MAGIC {
            records.push(String::new());
        } else if records.is_empty() && !line.trim().is_empty() {
            return Err(bad("not a lab link key file"));
        }
        if let Some(r) = records.last_mut() {
            r.push_str(line);
            r.push('\n');
        }
    }
    if records.is_empty() {
        return Err(bad("not a lab link key file"));
    }
    let mut keys: Vec<PeerKey> = Vec::new();
    for r in &records {
        let k = parse_pub(path, r)?;
        if keys.iter().any(|x| x.key_id == k.key_id) {
            return Err(bad("key_id listed twice"));
        }
        keys.push(k);
    }
    Ok(keys)
}

/// One key record of a `.pub` file.
fn parse_pub(path: &Path, text: &str) -> Result<PeerKey, String> {
    let bad = |why: &str| format!("{}: {why}", path.display());
    let f = fields(text, PUB_MAGIC).ok_or_else(|| bad("not a lab link key file"))?;
    let station = f
        .get("station")
        .ok_or_else(|| bad("no station"))?
        .to_string();
    check_station_name(&station).map_err(|e| bad(&e))?;
    let public = parse_key(f.get("public").ok_or_else(|| bad("no public"))?)
        .ok_or_else(|| bad("public: expected 64 hex digits"))?;
    let id = f.get("key_id").ok_or_else(|| bad("no key_id"))?;
    if *id != key_id(&public) {
        return Err(bad("key_id does not match the public key"));
    }
    let not_after = f
        .get("not_after")
        .and_then(|v| v.parse::<u64>().ok())
        .ok_or_else(|| bad("not_after: expected unix seconds"))?;
    if path.file_stem().and_then(|s| s.to_str()) != Some(station.as_str()) {
        return Err(bad("file name does not match its station"));
    }
    Ok(PeerKey {
        station,
        key_id: id.to_string(),
        public,
        not_after,
    })
}

/// Errors from here name the file and the field, never the secret value.
fn read_secret(path: &Path, station: &str) -> Result<LinkKey, String> {
    let bad = |why: &str| format!("{}: {why}", path.display());
    check_secret_mode(path)?;
    let mut text = fs::read_to_string(path).map_err(|e| bad(&e.to_string()))?;
    let res = (|| {
        let f = fields(&text, SECRET_MAGIC).ok_or_else(|| bad("not a lab link secret file"))?;
        if f.get("station").copied() != Some(station) {
            return Err(bad("station does not match"));
        }
        let mut secret = parse_key(f.get("secret").ok_or_else(|| bad("no secret"))?)
            .ok_or_else(|| bad("secret: expected 64 hex digits"))?;
        let key = LinkKey::from_secret_bytes(secret);
        secret.zeroize();
        Ok(key)
    })();
    text.zeroize();
    res
}

/// Refuse a secret file that group or others can access (Unix mode bits
/// `0o077`). The error names the file, its mode and the fix. Not checked on
/// non-Unix targets: see the module docs.
#[cfg(unix)]
fn check_secret_mode(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o077 != 0 {
        return Err(format!(
            "{p}: mode {m:04o} lets group or others read the lab link secret; \
             expected 0600, fix with: chmod 600 {p}",
            p = path.display(),
            m = mode & 0o7777
        ));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_secret_mode(_path: &Path) -> Result<(), String> {
    Ok(())
}

/// `key value` lines after a fixed first line. `None` if the first line is
/// wrong, a line has no value, or a key repeats.
fn fields<'a>(text: &'a str, magic: &str) -> Option<HashMap<&'a str, &'a str>> {
    let mut lines = text.lines();
    if lines.next()?.trim_end() != magic {
        return None;
    }
    let mut out = HashMap::new();
    for line in lines.map(str::trim).filter(|l| !l.is_empty()) {
        let (k, v) = line.split_once(' ')?;
        if out.insert(k, v.trim()).is_some() {
            return None;
        }
    }
    Some(out)
}

fn parse_key(v: &str) -> Option<[u8; KEY_LEN]> {
    if v.len() != 2 * KEY_LEN || !v.is_ascii() {
        return None;
    }
    let mut out = [0u8; KEY_LEN];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(out)
}

/// A station name usable as a file name: letters, digits, `-` and `_`.
fn check_station_name(s: &str) -> Result<(), String> {
    if !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        Ok(())
    } else {
        Err(format!("station {s:?}: expected letters, digits, - or _"))
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Path of the published key file for `station` in `dir` (for lab scripts
/// that copy it to the peer).
pub fn pub_path(dir: &Path, station: &str) -> PathBuf {
    dir.join(format!("{station}.pub"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ocp-keydir-{name}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn refused_outside_lab_mode() {
        let d = tmp("notlab");
        let e = LabKeys::open(&d, "WKRP", LabMode::NotLab, 0).unwrap_err();
        assert!(e.contains("outside lab mode"), "{e}");
        assert!(
            fs::read_dir(&d).unwrap().next().is_none(),
            "nothing generated"
        );
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn generates_once_and_reloads_the_same_key() {
        let d = tmp("gen");
        let a = LabKeys::open(&d, "WKRP", LabMode::Lab, 1000).unwrap();
        let b = LabKeys::open(&d, "WKRP", LabMode::Lab, 1000).unwrap();
        assert_eq!(a.own().public_bytes(), b.own().public_bytes());
        assert_eq!(a.key_id(), key_id(&a.own().public_bytes()));
        assert!(a.key_id().starts_with("lab-") && a.key_id().len() == 20);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let m = fs::metadata(d.join("WKRP.secret"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(m & 0o777, 0o600);
        }
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn peers_are_found_and_expiry_is_checked() {
        let (da, db) = (tmp("pa"), tmp("pb"));
        LabKeys::open(&da, "AAA", LabMode::Lab, 1000).unwrap();
        LabKeys::open(&db, "BBB", LabMode::Lab, 1000).unwrap();
        fs::copy(pub_path(&db, "BBB"), pub_path(&da, "BBB")).unwrap();
        let a = LabKeys::open(&da, "AAA", LabMode::Lab, 1000).unwrap();
        let b = LabKeys::open(&db, "BBB", LabMode::Lab, 1000).unwrap();
        let k = a.peer("BBB", 1000).unwrap();
        assert_eq!(k.public, b.own().public_bytes());
        assert_eq!(k.key_id, b.key_id());
        assert_eq!(a.peer("CCC", 1000).unwrap_err(), KeyLookup::Unknown);
        let late = 1000 + DEFAULT_VALID_SECS + 1;
        assert_eq!(a.peer("BBB", late).unwrap_err(), KeyLookup::Expired);
        let _ = (fs::remove_dir_all(da), fs::remove_dir_all(db));
    }

    #[test]
    fn secret_never_in_debug_or_errors() {
        let d = tmp("dbg");
        let k = LabKeys::open(&d, "WKRP", LabMode::Lab, 0).unwrap();
        let text = fs::read_to_string(d.join("WKRP.secret")).unwrap();
        let secret = text
            .lines()
            .find_map(|l| l.strip_prefix("secret "))
            .unwrap();
        assert!(!format!("{k:?}").contains(secret));
        // A secret file someone made world-readable is refused, and the
        // error does not quote it.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(d.join("WKRP.secret"), fs::Permissions::from_mode(0o644)).unwrap();
            let e = LabKeys::open(&d, "WKRP", LabMode::Lab, 0).unwrap_err();
            assert!(e.contains("0600") && !e.contains(secret), "{e}");
            fs::set_permissions(d.join("WKRP.secret"), fs::Permissions::from_mode(0o600)).unwrap();
        }
        // A corrupt secret line names the field, not the value.
        let broken = text.replace(secret, &format!("{}zz", &secret[..62]));
        fs::write(d.join("WKRP.secret"), &broken).unwrap();
        let e = LabKeys::open(&d, "WKRP", LabMode::Lab, 0).unwrap_err();
        assert!(
            e.contains("secret: expected") && !e.contains(&secret[..62]),
            "{e}"
        );
        let _ = fs::remove_dir_all(d);
    }

    /// Station #337: 0600 loads; 0640 and 0644 are refused with an error
    /// naming the path and the fix.
    #[cfg(unix)]
    #[test]
    fn secret_file_mode_is_checked() {
        use std::os::unix::fs::PermissionsExt;
        let d = tmp("mode");
        LabKeys::open(&d, "WKRP", LabMode::Lab, 0).unwrap();
        let path = d.join("WKRP.secret");
        for (mode, ok) in [
            (0o600, true),
            (0o400, true),
            (0o640, false),
            (0o644, false),
            (0o604, false),
        ] {
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
            match LabKeys::open(&d, "WKRP", LabMode::Lab, 0) {
                Ok(_) => assert!(ok, "mode {mode:o} loaded"),
                Err(e) => {
                    assert!(!ok, "mode {mode:o} refused: {e}");
                    let p = path.display().to_string();
                    assert!(e.starts_with(&p), "{e}");
                    assert!(e.contains(&format!("mode {mode:04o}")), "{e}");
                    assert!(e.contains(&format!("chmod 600 {p}")), "{e}");
                }
            }
        }
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn bad_peer_files_are_errors() {
        let d = tmp("bad");
        LabKeys::open(&d, "AAA", LabMode::Lab, 0).unwrap();
        let good = fs::read_to_string(pub_path(&d, "AAA")).unwrap();
        // A copy under another name whose key id was edited.
        let edited = good
            .replace("station AAA", "station BBB")
            .replace("key_id lab-", "key_id lab-0");
        fs::write(pub_path(&d, "BBB"), edited).unwrap();
        let e = LabKeys::open(&d, "AAA", LabMode::Lab, 0).unwrap_err();
        assert!(e.contains("key_id"), "{e}");
        // A file whose name and station disagree.
        fs::write(
            pub_path(&d, "BBB"),
            good.replace("station AAA", "station CCC"),
        )
        .unwrap();
        let e = LabKeys::open(&d, "AAA", LabMode::Lab, 0).unwrap_err();
        assert!(e.contains("file name"), "{e}");
        fs::remove_file(pub_path(&d, "BBB")).unwrap();
        // Not a key file at all.
        fs::write(pub_path(&d, "ZZZ"), "hello\n").unwrap();
        assert!(LabKeys::open(&d, "AAA", LabMode::Lab, 0).is_err());
        let _ = fs::remove_dir_all(d);
    }

    #[test]
    fn station_names_are_file_safe() {
        let d = tmp("name");
        for bad in ["", "../x", "a b", "a/b"] {
            assert!(LabKeys::open(&d, bad, LabMode::Lab, 0).is_err(), "{bad:?}");
        }
        let _ = fs::remove_dir_all(d);
    }
}
