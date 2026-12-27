// SPDX-License-Identifier: AGPL-3.0-only
//! Durable receiver shard store for OCP 0.3 broadcast FEC (station #378).
//!
//! A broadcast listener hears an item's shards over several passes, maybe
//! across restarts. [`ShardStore`] keeps every shard it takes on disk, so a
//! rebuild after a restart needs only the shards still missing. The rules
//! are [`Receiver`]'s (§10.4, station #372 and #459): the store runs one
//! and replays its own files into it at [`ShardStore::open`].
//!
//! Analogy: [`Receiver`] is the table where the jigsaw pieces lie; this is
//! the box they go into at night. In the morning the pieces go back on the
//! table in the order they came, and the puzzle is where it was.
//!
//! On disk, one append-only log file per item key (§10.4 rule 6) in the
//! store folder, `<tag hex>-<size>-<T>.shards`:
//!
//! - a 24-byte header: the magic `OCPFECS1`, then two big-endian `u64`s,
//!   when the key's first shard arrived (Unix seconds, for expiry) and the
//!   key's place in arrival order among keys (one counter per store);
//! - then one record per shard taken, in arrival order: a big-endian `u32`
//!   length and the frame exactly as heard, CRC-32C included.
//!
//! A key's file is made whole: header and first record are written to a
//! temp name, fsynced, renamed into place, and the folder is fsynced. Each
//! later record is appended and the file fsynced. Both happen before
//! [`ShardStore::ingest`] answers. Only frames the [`Receiver`] took are
//! written: a frame that fails the integrity check (rule 3) or the cap and
//! window limits is never stored. At open each record is checked again
//! (length, frame CRC, key); the file is cut at the first record that fails,
//! which is how a record torn by a crash mid-append goes.
//!
//! When K distinct shards rebuild an item whose fingerprint matches, the
//! completing shard is written like any other, then the item goes to the
//! caller's `deliver`, and the key's file is removed only after `deliver`
//! returns `Ok` (station #144: written first, so the file holds all K). A
//! crash between the two rebuilds the item again at the next
//! [`ShardStore::open`] and delivers it again, so callers dedupe by
//! [`Rebuilt::fp`], as they must for [`Receiver`] anyway. If
//! `deliver` fails, the item is held, in memory and in its file, until
//! [`ShardStore::deliver_pending`] or the next open delivers it; a held
//! item never expires. The [`Receiver`] has already marked the key done, so
//! more shards of it answer [`Ingest::AlreadyDone`] meanwhile.
//!
//! Limits: at most `max_partials` keys (partial items evicted oldest first,
//! as [`Receiver`] does, and held items only when no partial is left), and
//! a partial item older than `ttl` is expired. A key's file holds at most
//! K + [`crate::fec::repair_window`] records of T + 22 bytes each, plus the
//! header: never more than 12 times the cap plus 24 bytes, the worst case
//! being T = 2, and about 7 times at T = 36. One file, one inode, per key.

use crate::fec::{
    parse_shard, Ingest, ItemKey, Rebuilt, Receiver, BROADCAST_ITEM_MAX_BAND0, DEFAULT_MAX_PARTIALS,
};
use crate::store::sync_dir;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a partial item is kept from its first shard before it is
/// expired. A broadcast item is sent on several passes, and a later pass
/// sends new repair indices (§10.2), so a listener that missed some shards
/// on one pass can finish on the next. Passes depend on HF propagation and
/// the operator's schedule, so they can be a day or more apart; a week
/// covers several. A set still short after a week is most likely an item
/// the sender has stopped sending. Tunable in [`ShardStoreConfig::ttl`].
pub const DEFAULT_PARTIAL_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// First bytes of a key's log file.
const MAGIC: &[u8; 8] = b"OCPFECS1";
/// Magic, born and arrival order.
const HEADER_LEN: usize = 24;
/// Bytes before each frame in a record: its length.
const LEN_BYTES: usize = 4;
const LOG_EXT: &str = "shards";
const TMP_PREFIX: &str = ".tmp-";

/// Settings for a [`ShardStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardStoreConfig {
    /// Largest item taken, in bytes ([`Receiver::new`]'s cap).
    pub cap: usize,
    /// Most keys kept, partial or held; past it the oldest partial goes.
    pub max_partials: usize,
    /// A partial item older than this is expired.
    pub ttl: Duration,
}

impl Default for ShardStoreConfig {
    fn default() -> Self {
        Self {
            cap: BROADCAST_ITEM_MAX_BAND0,
            max_partials: DEFAULT_MAX_PARTIALS,
            ttl: DEFAULT_PARTIAL_TTL,
        }
    }
}

/// Where a rebuilt item goes. The store removes the item's shards only
/// after this returns `Ok`.
pub type Deliver<'a> = &'a mut dyn FnMut(&Rebuilt) -> io::Result<()>;

/// Per key.
#[derive(Debug, Clone)]
struct KeyState {
    /// When its first shard arrived (Unix seconds).
    born: u64,
    /// Its place in arrival order among keys.
    seq: u64,
    /// Bytes of its log file that hold whole records; 0 if it has no file.
    len: u64,
    /// Rebuilt, but `deliver` failed: held until it succeeds.
    held: Option<Rebuilt>,
}

impl KeyState {
    /// Eviction order: partial items before held ones, then oldest first.
    fn age(&self) -> (bool, u64, u64) {
        (self.held.is_some(), self.born, self.seq)
    }
}

/// A [`Receiver`] whose shards survive a restart. See the module doc.
pub struct ShardStore {
    dir: PathBuf,
    cfg: ShardStoreConfig,
    rx: Receiver,
    keys: HashMap<ItemKey, KeyState>,
    next_seq: u64,
}

/// A key's log file as read back at open.
struct Log {
    born: u64,
    seq: u64,
    len: u64,
    frames: Vec<Vec<u8>>,
}

impl ShardStore {
    /// Open (creating if needed) the store in `dir` and replay its shards.
    /// Any key whose stored shards already rebuild its item (a crash after
    /// a rebuild, before its file was removed) is delivered and removed
    /// here; if `deliver` fails for one, that item is held (see
    /// [`ShardStore::held`]) and the other keys still load. Partial items
    /// past their `ttl` at `now` are then removed.
    pub fn open(
        dir: impl Into<PathBuf>,
        cfg: ShardStoreConfig,
        now: u64,
        deliver: Deliver<'_>,
    ) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let mut store = Self {
            rx: Receiver::new(cfg.cap, receiver_limit(&cfg)),
            cfg,
            keys: HashMap::new(),
            next_seq: 0,
            dir,
        };
        let mut logs = Vec::new();
        for entry in fs::read_dir(&store.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(TMP_PREFIX) {
                remove_any(&entry.path())?;
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            }
            let key = name
                .strip_suffix(&format!(".{LOG_EXT}"))
                .and_then(parse_key);
            // Not ours: leave it alone.
            if let Some(key) = key {
                logs.push((key, entry.path()));
            }
        }
        // Headers first, to order the keys; each key's records are read
        // only when it is replayed, so at most one key's log is in memory
        // at a time (review N1 on #471).
        let mut order = Vec::new();
        for (key, path) in logs {
            match read_header(&path)? {
                Some(age) => order.push((age, key, path)),
                // Not a whole header: nothing to keep.
                None => store.remove_log(&path)?,
            }
        }
        // Replay oldest key first, so eviction order survives a restart.
        order.sort_by_key(|(age, _, _)| *age);
        for (_, key, path) in order {
            let log = match read_log(&key, &path)? {
                Some(log) if !log.frames.is_empty() => log,
                // No whole record: nothing to keep.
                _ => {
                    store.remove_log(&path)?;
                    continue;
                }
            };
            store.next_seq = store.next_seq.max(log.seq + 1);
            store.keys.insert(
                key,
                KeyState {
                    born: log.born,
                    seq: log.seq,
                    len: log.len,
                    held: None,
                },
            );
            for frame in &log.frames {
                match store.rx.ingest(frame) {
                    Ingest::Complete(item) => {
                        match deliver(&item) {
                            Ok(()) => store.drop_key(&key)?,
                            // Held, and the other keys still load (review
                            // F2 on #471).
                            Err(_) => {
                                if let Some(st) = store.keys.get_mut(&key) {
                                    st.held = Some(item);
                                }
                            }
                        }
                        break;
                    }
                    Ingest::GaveUp => {
                        store.drop_key(&key)?;
                        break;
                    }
                    _ => {}
                }
            }
            store.evict_past_limit(None)?;
        }
        store.expire(now)?;
        Ok(store)
    }

    fn remove_log(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)?;
        sync_dir(&self.dir)
    }

    /// Partial items held now (held rebuilt items not counted).
    pub fn partials(&self) -> usize {
        self.keys.values().filter(|st| st.held.is_none()).count()
    }

    /// Rebuilt items whose `deliver` failed, held for
    /// [`ShardStore::deliver_pending`] or the next open.
    pub fn held(&self) -> usize {
        self.keys.values().filter(|st| st.held.is_some()).count()
    }

    /// The store's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Take one modem frame heard at `now` (Unix seconds). Expired keys go
    /// first. The answer is [`Receiver::ingest`]'s, given only once the
    /// frame is durable: a stored shard ([`Ingest::NotYet`],
    /// [`Ingest::Mismatch`]) is fsynced on disk, and a
    /// [`Ingest::Complete`] item's completing shard is fsynced before
    /// `deliver` is called, and its shards are removed only after `deliver`
    /// returns `Ok`. A crash inside `deliver` therefore rebuilds and
    /// delivers the item again at the next open.
    ///
    /// Errors: if writing the frame fails, the error is returned and the
    /// frame is not on disk. A key's first shard is then forgotten by the
    /// [`Receiver`] too, so nothing the store does not track stays in
    /// memory; a later shard stays in the [`Receiver`]'s memory, so it
    /// still counts toward K until a restart, when it is gone. If
    /// `deliver` fails, its error is returned and the item is held with its
    /// shards, this one included, as the module doc says. If writing those
    /// fails too, the item is held in memory only, until its shard is heard
    /// and written again (station #793). If only the write of a
    /// completing shard fails, the item is still delivered and the answer is
    /// [`Ingest::Complete`].
    pub fn ingest(&mut self, frame: &[u8], now: u64, deliver: Deliver<'_>) -> io::Result<Ingest> {
        self.expire(now)?;
        let key = parse_shard(frame).ok().map(|s| ItemKey {
            tag: s.tag,
            size: s.size,
            t: s.t(),
        });
        let out = self.rx.ingest(frame);
        let Some(key) = key else { return Ok(out) };
        match &out {
            Ingest::NotYet { .. } | Ingest::Mismatch { .. } => {
                self.persist(&key, frame, now)?;
                self.evict_past_limit(Some(&key))?;
            }
            Ingest::Complete(item) => {
                // The completing shard goes to disk before `deliver` runs, so
                // a crash inside `deliver` leaves K shards for the next open
                // to rebuild from (station #144). If the write fails, the
                // item is still delivered: once `deliver` returns Ok the
                // shards are not needed.
                let kept = self.persist(&key, frame, now);
                if let Err(e) = deliver(item) {
                    // Keep the shards, this one included, and hold the item.
                    match self.keys.get_mut(&key) {
                        Some(st) => st.held = Some(item.clone()),
                        // A first shard (K = 1) that could not be written:
                        // hold the item with no file, or it is lost while
                        // the Receiver answers AlreadyDone (review N2 on
                        // #471).
                        None => {
                            let seq = self.next_seq;
                            self.next_seq += 1;
                            self.keys.insert(
                                key,
                                KeyState {
                                    born: now,
                                    seq,
                                    len: 0,
                                    held: Some(item.clone()),
                                },
                            );
                        }
                    }
                    self.evict_past_limit(Some(&key))?;
                    kept?;
                    return Err(e);
                }
                // A completing first shard that could not be written left
                // no file of ours to remove.
                if self.keys.contains_key(&key) {
                    self.drop_key(&key)?;
                }
            }
            Ingest::GaveUp => self.drop_key(&key)?,
            Ingest::Dropped(_) | Ingest::Duplicate | Ingest::AlreadyDone => {}
        }
        Ok(out)
    }

    /// Try `deliver` again for every held item, oldest first, removing each
    /// one it takes. Stops at the first failure and returns it; the rest
    /// stay held. Returns how many were delivered.
    pub fn deliver_pending(&mut self, deliver: Deliver<'_>) -> io::Result<usize> {
        let mut held: Vec<(ItemKey, (bool, u64, u64))> = self
            .keys
            .iter()
            .filter(|(_, st)| st.held.is_some())
            .map(|(k, st)| (*k, st.age()))
            .collect();
        held.sort_by_key(|(_, age)| *age);
        let mut n = 0;
        for (key, _) in held {
            let item = self.keys[&key].held.clone().expect("held");
            deliver(&item)?;
            self.drop_key(&key)?;
            n += 1;
        }
        Ok(n)
    }

    /// Remove every partial item whose first shard is at least `ttl` older
    /// than `now`. Held items stay. Returns how many went.
    pub fn expire(&mut self, now: u64) -> io::Result<usize> {
        let ttl = self.cfg.ttl.as_secs();
        let old: Vec<ItemKey> = self
            .keys
            .iter()
            .filter(|(_, st)| st.held.is_none() && now.saturating_sub(st.born) >= ttl)
            .map(|(k, _)| *k)
            .collect();
        for key in &old {
            self.drop_key(key)?;
        }
        Ok(old.len())
    }

    /// Past `max_partials`, drop the oldest keys other than `keep`, partial
    /// items first.
    fn evict_past_limit(&mut self, keep: Option<&ItemKey>) -> io::Result<()> {
        while self.keys.len() > self.cfg.max_partials.max(1) {
            let oldest = self
                .keys
                .iter()
                .filter(|(k, _)| Some(*k) != keep)
                .min_by_key(|(_, st)| st.age())
                .map(|(k, _)| *k);
            match oldest {
                Some(k) => self.drop_key(&k)?,
                None => break,
            }
        }
        Ok(())
    }

    /// Store `frame` in `key`'s log: make the file whole if the key has no
    /// file yet, otherwise append. On failure nothing of the frame
    /// stays on disk, and a key the store does not track (a failed first
    /// shard) is forgotten by the [`Receiver`] as well (review F1 on #471:
    /// otherwise its partial would never be dropped).
    fn persist(&mut self, key: &ItemKey, frame: &[u8], now: u64) -> io::Result<()> {
        let r = self.write_record(key, frame, now);
        if r.is_err() && !self.keys.contains_key(key) {
            self.rx.forget(key);
        }
        r
    }

    fn write_record(&mut self, key: &ItemKey, frame: &[u8], now: u64) -> io::Result<()> {
        let path = self.key_path(key);
        let mut rec = Vec::with_capacity(LEN_BYTES + frame.len());
        let len = u32::try_from(frame.len()).map_err(|_| io::Error::other("frame too long"))?;
        rec.extend_from_slice(&len.to_be_bytes());
        rec.extend_from_slice(frame);
        // A key with no file yet gets a whole new log. That is a first
        // shard, or a one-shard item held in memory only after its first
        // write failed (station #793): appending would need a file that is
        // not there. A held key keeps its age and place in arrival order.
        let tracked = self.keys.get(key).map(|st| (st.born, st.seq, st.len));
        if let None | Some((_, _, 0)) = tracked {
            let (born, seq) = match tracked {
                Some((born, seq, _)) => (born, seq),
                None => (now, self.next_seq),
            };
            let mut file = Vec::with_capacity(HEADER_LEN + rec.len());
            file.extend_from_slice(MAGIC);
            file.extend_from_slice(&born.to_be_bytes());
            file.extend_from_slice(&seq.to_be_bytes());
            file.extend_from_slice(&rec);
            let name = path.file_name().expect("file name").to_string_lossy();
            let tmp = self.dir.join(format!("{TMP_PREFIX}{name}"));
            let made = (|| {
                let mut f = File::create(&tmp)?;
                f.write_all(&file)?;
                f.sync_all()?;
                fs::rename(&tmp, &path)
            })();
            if let Err(e) = made {
                let _ = fs::remove_file(&tmp);
                return Err(e);
            }
            // The file is in place: track it before the folder sync, so a
            // failed sync still leaves the key's file and state matched.
            match self.keys.get_mut(key) {
                Some(st) => st.len = file.len() as u64,
                None => {
                    self.next_seq += 1;
                    self.keys.insert(
                        *key,
                        KeyState {
                            born,
                            seq,
                            len: file.len() as u64,
                            held: None,
                        },
                    );
                }
            }
            return sync_dir(&self.dir);
        }
        let st = self.keys.get_mut(key).expect("tracked key");
        let mut f = OpenOptions::new().append(true).open(&path)?;
        match f.write_all(&rec).and_then(|()| f.sync_data()) {
            Ok(()) => {
                st.len += rec.len() as u64;
                Ok(())
            }
            Err(e) => {
                // Best effort: cut a part-written record now, so the next
                // append does not land after it. If this fails too, open
                // cuts the file at the torn record.
                let _ = f.set_len(st.len).and_then(|()| f.sync_data());
                Err(e)
            }
        }
    }

    /// Forget `key` in memory and remove its file.
    fn drop_key(&mut self, key: &ItemKey) -> io::Result<()> {
        self.rx.forget(key);
        // A key held with no file (len 0) has nothing on disk to remove.
        if self.keys.remove(key).is_some_and(|st| st.len == 0) {
            return Ok(());
        }
        match fs::remove_file(self.key_path(key)) {
            Ok(()) => sync_dir(&self.dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn key_path(&self, key: &ItemKey) -> PathBuf {
        self.dir.join(format!("{}.{LOG_EXT}", key_name(key)))
    }
}

/// The [`Receiver`]'s own partial limit, a backstop. The store keeps at
/// most `max_partials` keys after each call, and the receiver holds a
/// partial only for a key the store tracks, so one more is room for a new
/// key before the store evicts. If the two ever disagree, the receiver
/// still never holds more than this (review F1 on #471).
fn receiver_limit(cfg: &ShardStoreConfig) -> usize {
    cfg.max_partials.max(1).saturating_add(1)
}

/// A key's log header: (born, arrival order). `None` if it is not whole
/// or not ours.
fn read_header(path: &Path) -> io::Result<Option<(u64, u64)>> {
    let mut head = [0u8; HEADER_LEN];
    match File::open(path)?.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    if &head[..MAGIC.len()] != MAGIC {
        return Ok(None);
    }
    let u64_at = |at: usize| u64::from_be_bytes(head[at..at + 8].try_into().expect("8 bytes"));
    Ok(Some((u64_at(8), u64_at(16))))
}

/// Read a key's log. `None` if the header is not ours. The file is cut
/// after its last whole record that parses as one of `key`'s shards.
fn read_log(key: &ItemKey, path: &Path) -> io::Result<Option<Log>> {
    let bytes = fs::read(path)?;
    if bytes.len() < HEADER_LEN || &bytes[..MAGIC.len()] != MAGIC {
        return Ok(None);
    }
    let u64_at = |at: usize| u64::from_be_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
    let (born, seq) = (u64_at(8), u64_at(16));
    let mut frames = Vec::new();
    let mut off = HEADER_LEN;
    while off < bytes.len() {
        let Some(frame) = record_at(&bytes, off) else {
            break;
        };
        let ours = parse_shard(frame)
            .is_ok_and(|s| s.tag == key.tag && s.size == key.size && s.t() == key.t);
        if !ours {
            break;
        }
        frames.push(frame.to_vec());
        off += LEN_BYTES + frame.len();
    }
    if off < bytes.len() {
        let f = OpenOptions::new().write(true).open(path)?;
        f.set_len(off as u64)?;
        f.sync_all()?;
    }
    Ok(Some(Log {
        born,
        seq,
        len: off as u64,
        frames,
    }))
}

/// The frame of the record at `off`, if the record is whole.
fn record_at(bytes: &[u8], off: usize) -> Option<&[u8]> {
    let len = bytes.get(off..off + LEN_BYTES)?;
    let len = u32::from_be_bytes(len.try_into().ok()?) as usize;
    let start = off + LEN_BYTES;
    bytes.get(start..start.checked_add(len)?)
}

/// `<tag hex>-<size>-<T>`.
fn key_name(key: &ItemKey) -> String {
    let tag: String = key.tag.iter().map(|b| format!("{b:02x}")).collect();
    format!("{tag}-{}-{}", key.size, key.t)
}

fn parse_key(name: &str) -> Option<ItemKey> {
    let mut parts = name.split('-');
    let (tag, size, t) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || tag.len() != 16 {
        return None;
    }
    let mut out = [0u8; 8];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(tag.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    let key = ItemKey {
        tag: out,
        size: size.parse().ok()?,
        t: t.parse().ok()?,
    };
    // Only the canonical spelling, so one key has one file.
    (key_name(&key) == name).then_some(key)
}

fn remove_any(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests;
