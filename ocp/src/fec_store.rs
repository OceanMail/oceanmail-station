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
//! On disk, one folder per item key (§10.4 rule 6) under the store folder:
//!
//! - `<tag hex>-<size>-<T>/born`: when the first shard of the key arrived,
//!   in Unix seconds, for expiry.
//! - `<tag hex>-<size>-<T>/<seq>.frame`: one shard frame exactly as heard,
//!   CRC-32C included. `<seq>` is 16 hex digits, one counter for the whole
//!   store, so replaying in name order is replaying in arrival order.
//!
//! Every file is written to a temp name, fsynced, renamed into place and
//! its folder fsynced before [`ShardStore::ingest`] answers, as the item
//! store does ([`crate::store`]). Only frames the [`Receiver`] took are
//! written: a frame that fails the integrity check (rule 3) or the cap and
//! window limits is never stored. A stored frame is checked again when it
//! is read back, and one that no longer parses is deleted unread.
//!
//! When K distinct shards rebuild an item whose fingerprint matches, the
//! item goes to the caller's `deliver` and the key's folder is removed only
//! after `deliver` returns `Ok`. A crash between the two rebuilds the item
//! again at the next [`ShardStore::open`] and delivers it again, so callers
//! dedupe by [`Rebuilt::fp`], as they must for [`Receiver`] anyway.
//!
//! Limits: at most `max_partials` keys (oldest evicted first, as
//! [`Receiver`] does) and a key older than `ttl` is expired. A key's folder
//! holds at most K + [`crate::fec::repair_window`] frames, about
//! [`crate::fec::DECODE_WORK_PER_CAP`] + 1 times the cap at most.

use crate::fec::{
    parse_frame, Ingest, ItemKey, Rebuilt, Receiver, BROADCAST_ITEM_MAX_BAND0, DEFAULT_MAX_PARTIALS,
};
use crate::store::sync_dir;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a partial item is kept from its first shard before it is
/// expired. A broadcast item is sent on several passes, and a later pass
/// sends new repair indices (§10.2), so a listener that missed some shards
/// on one pass can finish on the next. Passes depend on HF propagation and
/// the operator's schedule, so they can be a day or more apart; a week
/// covers several. A set still short after a week is most likely an item
/// the sender has stopped sending, and its folder holds up to about nine
/// times the cap of disk. Tunable in [`ShardStoreConfig::ttl`].
pub const DEFAULT_PARTIAL_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

const BORN: &str = "born";
const FRAME_EXT: &str = "frame";
const TMP_PREFIX: &str = ".tmp-";

/// Settings for a [`ShardStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardStoreConfig {
    /// Largest item taken, in bytes ([`Receiver::new`]'s cap).
    pub cap: usize,
    /// Most partial items kept; past it the oldest is evicted.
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

/// Per key: when its first shard arrived (Unix seconds).
#[derive(Debug, Clone, Copy)]
struct KeyState {
    born: u64,
}

/// A [`Receiver`] whose shards survive a restart. See the module doc.
pub struct ShardStore {
    dir: PathBuf,
    cfg: ShardStoreConfig,
    rx: Receiver,
    keys: HashMap<ItemKey, KeyState>,
    next_seq: u64,
}

impl ShardStore {
    /// Open (creating if needed) the store in `dir` and replay its shards.
    /// Keys past their `ttl` at `now` are removed first. Any key whose
    /// stored shards already rebuild its item (a crash after a rebuild,
    /// before its folder was removed) is delivered and removed here.
    pub fn open(
        dir: impl Into<PathBuf>,
        cfg: ShardStoreConfig,
        now: u64,
        deliver: Deliver<'_>,
    ) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        let mut store = Self {
            rx: Receiver::new(cfg.cap, usize::MAX),
            cfg,
            keys: HashMap::new(),
            next_seq: 0,
            dir,
        };
        let mut folders = Vec::new();
        for entry in fs::read_dir(&store.dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name.starts_with(TMP_PREFIX) {
                remove_any(&entry.path())?;
                continue;
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            match parse_key(name) {
                Some(key) => folders.push((key, entry.path())),
                // Not ours: leave it alone.
                None => continue,
            }
        }
        // Replay oldest key first, so eviction order survives a restart.
        let mut replay = Vec::new();
        for (key, path) in folders {
            let Some(born) = read_born(&path)? else {
                // Died before the first shard was written: nothing to keep.
                remove_key_dir(&store.dir, &path)?;
                continue;
            };
            let frames = store.read_frames(&key, &path)?;
            if frames.is_empty() {
                remove_key_dir(&store.dir, &path)?;
                continue;
            }
            replay.push((born, frames[0].0, key, frames));
        }
        replay.sort_by_key(|(born, first_seq, _, _)| (*born, *first_seq));
        for (born, _, key, frames) in replay {
            store.keys.insert(key, KeyState { born });
            for (seq, frame) in frames {
                store.next_seq = store.next_seq.max(seq + 1);
                match store.rx.ingest(&frame) {
                    Ingest::Complete(item) => {
                        deliver(&item)?;
                        store.drop_key(&key)?;
                        break;
                    }
                    Ingest::GaveUp => {
                        store.drop_key(&key)?;
                        break;
                    }
                    _ => {}
                }
            }
        }
        store.expire(now)?;
        store.evict_past_limit(None)?;
        Ok(store)
    }

    /// Partial items held now.
    pub fn partials(&self) -> usize {
        self.keys.len()
    }

    /// The store's folder.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Take one modem frame heard at `now` (Unix seconds). Expired keys go
    /// first. The answer is [`Receiver::ingest`]'s, given only once the
    /// frame is durable: a stored shard ([`Ingest::NotYet`],
    /// [`Ingest::Mismatch`]) is fsynced on disk, and a
    /// [`Ingest::Complete`] item was delivered before its shards were
    /// removed. If writing the frame fails, the shard is held in memory
    /// only and the error is returned.
    pub fn ingest(&mut self, frame: &[u8], now: u64, deliver: Deliver<'_>) -> io::Result<Ingest> {
        self.expire(now)?;
        let key = parse_frame(frame).ok().map(|s| ItemKey {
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
                if let Err(e) = deliver(item) {
                    // Keep the shards, this one included, so the next open
                    // rebuilds the item and delivers it again.
                    self.persist(&key, frame, now)?;
                    return Err(e);
                }
                self.drop_key(&key)?;
            }
            Ingest::GaveUp => self.drop_key(&key)?,
            Ingest::Dropped(_) | Ingest::Duplicate | Ingest::AlreadyDone => {}
        }
        Ok(out)
    }

    /// Remove every partial item whose first shard is at least `ttl` older
    /// than `now`. Returns how many went.
    pub fn expire(&mut self, now: u64) -> io::Result<usize> {
        let ttl = self.cfg.ttl.as_secs();
        let old: Vec<ItemKey> = self
            .keys
            .iter()
            .filter(|(_, st)| now.saturating_sub(st.born) >= ttl)
            .map(|(k, _)| *k)
            .collect();
        for key in &old {
            self.drop_key(key)?;
        }
        Ok(old.len())
    }

    /// Past `max_partials`, drop the oldest keys other than `keep`.
    fn evict_past_limit(&mut self, keep: Option<&ItemKey>) -> io::Result<()> {
        while self.keys.len() > self.cfg.max_partials.max(1) {
            let oldest = self
                .keys
                .iter()
                .filter(|(k, _)| Some(*k) != keep)
                .min_by_key(|(k, st)| (st.born, key_dir_name(k)))
                .map(|(k, _)| *k);
            match oldest {
                Some(k) => self.drop_key(&k)?,
                None => break,
            }
        }
        Ok(())
    }

    /// Write `frame` under `key`'s folder, making the folder and its `born`
    /// file first if this is the key's first shard.
    fn persist(&mut self, key: &ItemKey, frame: &[u8], now: u64) -> io::Result<()> {
        let path = self.key_dir(key);
        if !self.keys.contains_key(key) {
            fs::create_dir_all(&path)?;
            sync_dir(&self.dir)?;
            write_durable(&path, BORN, now.to_string().as_bytes())?;
            self.keys.insert(*key, KeyState { born: now });
        }
        let seq = self.next_seq;
        self.next_seq += 1;
        write_durable(&path, &format!("{seq:016x}.{FRAME_EXT}"), frame)
    }

    /// Forget `key` in memory and remove its folder.
    fn drop_key(&mut self, key: &ItemKey) -> io::Result<()> {
        self.rx.forget(key);
        self.keys.remove(key);
        let path = self.key_dir(key);
        match fs::metadata(&path) {
            Ok(_) => remove_key_dir(&self.dir, &path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn key_dir(&self, key: &ItemKey) -> PathBuf {
        self.dir.join(key_dir_name(key))
    }

    /// The key's stored frames in arrival order. Temp files and frames that
    /// no longer parse as this key's shards are deleted.
    fn read_frames(&self, key: &ItemKey, path: &Path) -> io::Result<Vec<(u64, Vec<u8>)>> {
        let mut frames = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let p = entry.path();
            let name = entry.file_name();
            let name = name.to_str().unwrap_or("");
            if name.starts_with(TMP_PREFIX) {
                fs::remove_file(&p)?;
                continue;
            }
            let Some(seq) = name
                .strip_suffix(&format!(".{FRAME_EXT}"))
                .and_then(|s| u64::from_str_radix(s, 16).ok())
            else {
                continue;
            };
            let frame = fs::read(&p)?;
            let ours = parse_frame(&frame)
                .is_ok_and(|s| s.tag == key.tag && s.size == key.size && s.t() == key.t);
            if ours {
                frames.push((seq, frame));
            } else {
                fs::remove_file(&p)?;
            }
        }
        frames.sort_by_key(|(seq, _)| *seq);
        Ok(frames)
    }
}

/// `<tag hex>-<size>-<T>`.
fn key_dir_name(key: &ItemKey) -> String {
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
    // Only the canonical spelling, so one key has one folder.
    (key_dir_name(&key) == name).then_some(key)
}

fn read_born(path: &Path) -> io::Result<Option<u64>> {
    match fs::read_to_string(path.join(BORN)) {
        Ok(s) => Ok(s.trim().parse().ok()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Write `name` in `dir` durably: temp file, fsync, rename, fsync `dir`.
fn write_durable(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let tmp = dir.join(format!("{TMP_PREFIX}{name}"));
    {
        let mut f = File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    fs::rename(&tmp, dir.join(name))?;
    sync_dir(dir)
}

fn remove_key_dir(store_dir: &Path, path: &Path) -> io::Result<()> {
    fs::remove_dir_all(path)?;
    sync_dir(store_dir)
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
