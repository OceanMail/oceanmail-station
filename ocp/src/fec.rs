// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 broadcast FEC: an item cut into K original shards plus as many
//! repair shards as the sender likes, and any K distinct shards back to the
//! item (station #372).
//!
//! Wire format: `oceanmail-project` `docs/specifications/ocp-draft.md` §10
//! (station #370). Nothing here sends or receives over Mercury yet, and
//! nothing makes a broadcast item authentic (AUTH-7): CRC-32C only catches
//! accidents, and the item's fingerprint is the only check of the rebuilt
//! bytes.
//!
//! Analogy: the item is a jigsaw cut into K numbered pieces, plus spare
//! pieces. Any K different pieces rebuild the picture, whichever ones a
//! listener caught.
//!
//! - [`Encoder`] cuts an item for a shard size T and makes original frames
//!   and repair frames. Repair frame j is the same bytes on every pass
//!   (§10.2, the low-rate codec), so a later pass just sends new indices.
//! - [`parse_frame`] applies §10.4 rules 1 to 5 to one frame.
//! - [`Receiver`] collects shards per item key (rule 6), rebuilds once it
//!   holds K distinct indices, and hands the item on only if its
//!   fingerprint matches the frame tag (rules 7 to 9). With fewer than K it
//!   answers [`Ingest::NotYet`], which is not an error. After a mismatch
//!   it starts a new set of K from shards it has not used yet, so one bad
//!   shard spoils one set only.

use crate::wire::{fingerprint, Fingerprint};
use reed_solomon_simd::engine::DefaultEngine;
use reed_solomon_simd::rate::{LowRateDecoder, LowRateEncoder, RateDecoder, RateEncoder};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

/// `fmt` byte of an OCP broadcast shard frame, format 1 (§10.3).
pub const SHARD_FMT: u8 = 0xB1;

/// Bytes of a frame that are not shard: `fmt` 1, `tag` 8, `size` 3,
/// `index` 2, `check` 4 (§10.3). T = F − 18.
pub const FRAME_OVERHEAD: usize = 18;

/// The broadcast item cap on Band 0, in bytes of compressed item (owner,
/// 2026-12-11 18:37Z; §10.5). A named, tunable configuration default, not a
/// wire limit: [`Receiver::new`] and [`Encoder::new`] take the cap to use.
pub const BROADCAST_ITEM_MAX_BAND0: usize = 16 * 1024;

/// Largest `size` the 3-byte field can carry (§10.3).
pub const MAX_ITEM_SIZE: usize = 0xFF_FFFF;

/// Most original shards an item may have (§10.2, the codec's limit).
pub const MAX_ORIGINAL: usize = 32768;

/// Partial items a [`Receiver`] keeps by default before it expires the
/// oldest (§10.4, a local limit). 100 partial 16 KiB items is under 2 MB.
pub const DEFAULT_MAX_PARTIALS: usize = 100;

/// Rebuilds a [`Receiver`] tries for one item key whose fingerprint did not
/// match before it gives the key up (§10.4 rule 8: "bound its retries").
/// Each try uses K shards the earlier tries did not, so a key is given up
/// only after `MAX_REBUILDS` sets of K each held a bad shard.
pub const MAX_REBUILDS: usize = 8;

/// Rebuilt item keys a [`Receiver`] remembers for rule 9 before it forgets
/// the oldest (§10.4, a local limit; about 40 bytes each). A forgotten key
/// can be rebuilt and reported [`Ingest::Complete`] again.
pub const MAX_DONE: usize = 4096;

/// Shard size T for a modem frame of `frame_len` bytes, if a frame of that
/// length can carry a shard (§10.4 rule 1: F ≥ 20 and F − 18 even).
pub fn shard_size(frame_len: usize) -> Option<usize> {
    let t = frame_len.checked_sub(FRAME_OVERHEAD)?;
    (t >= 2 && t.is_multiple_of(2)).then_some(t)
}

/// K for an item of `size` bytes at shard size `t`: ceil(size / t).
pub fn original_count(size: usize, t: usize) -> usize {
    size.div_ceil(t)
}

/// Repair indices j an item of `k` original shards may use: j < this
/// (§10.2: next_power_of_two(K) + R ≤ 65536).
pub fn repair_limit(k: usize) -> usize {
    65536usize.saturating_sub(k.next_power_of_two())
}

// ------------------------------------------------------------------ CRC-32C

const fn crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut b = 0;
        while b < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
            b += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static CRC32C: [u32; 256] = crc32c_table();

/// CRC-32C (Castagnoli, reflected polynomial 0x82F63B78, as in iSCSI), the
/// frame `check` of §10.3. Kept here rather than as a dependency: it is a
/// 256-entry table, and the check value below pins it.
pub fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c = CRC32C[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

// ------------------------------------------------------------------ frames

/// One parsed shard frame (§10.3). T is `shard.len()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShardFrame {
    /// First 8 bytes of the item's fingerprint.
    pub tag: [u8; 8],
    /// The item's size in bytes, 1 to [`MAX_ITEM_SIZE`].
    pub size: usize,
    /// Below K: original shard `index`. Otherwise repair shard `index` − K.
    pub index: u16,
    /// The shard bytes, T of them.
    pub shard: Vec<u8>,
}

impl ShardFrame {
    /// T, the shard size.
    pub fn t(&self) -> usize {
        self.shard.len()
    }

    /// K for this frame's item.
    pub fn k(&self) -> usize {
        original_count(self.size, self.t())
    }

    /// The frame bytes: header, shard, then CRC-32C over everything before
    /// it, all big-endian.
    pub fn encode(&self) -> Vec<u8> {
        let mut f = Vec::with_capacity(FRAME_OVERHEAD + self.shard.len());
        f.push(SHARD_FMT);
        f.extend_from_slice(&self.tag);
        f.extend_from_slice(&(self.size as u32).to_be_bytes()[1..]);
        f.extend_from_slice(&self.index.to_be_bytes());
        f.extend_from_slice(&self.shard);
        let check = crc32c(&f);
        f.extend_from_slice(&check.to_be_bytes());
        f
    }
}

/// Why a frame was not taken as a shard (§10.4 rules 1 to 5). Every case is
/// "drop the frame and carry on"; none of them stops a receiver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Rule 1: F < 20, or F − 18 is odd.
    BadLength(usize),
    /// Rule 2: `fmt` is not [`SHARD_FMT`]: not this format at all.
    NotOurs(u8),
    /// Rule 3: `check` does not match.
    BadCheck,
    /// Rule 4: `size` is 0.
    EmptyItem,
    /// Rule 4: K > 32768.
    TooManyShards(usize),
    /// Rule 4: `size` is above the receiver's cap for broadcast items.
    OverCap {
        /// The frame's `size`.
        size: usize,
        /// The receiver's cap.
        cap: usize,
    },
    /// Rule 5: repair index j ≥ 65536 − next_power_of_two(K).
    RepairOutOfRange(usize),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadLength(n) => write!(f, "frame of {n} bytes cannot carry a shard"),
            Self::NotOurs(b) => write!(f, "fmt 0x{b:02x} is not an OCP broadcast shard"),
            Self::BadCheck => write!(f, "check does not match"),
            Self::EmptyItem => write!(f, "item size 0"),
            Self::TooManyShards(k) => write!(f, "K = {k} is above {MAX_ORIGINAL}"),
            Self::OverCap { size, cap } => write!(f, "item of {size} bytes is above the cap {cap}"),
            Self::RepairOutOfRange(j) => write!(f, "repair index {j} is out of range"),
        }
    }
}

impl std::error::Error for FrameError {}

/// Parse one modem frame as a shard (§10.4 rules 1 to 5, in that order).
/// The receiver's cap (rule 4) is [`Receiver`]'s to check.
pub fn parse_frame(frame: &[u8]) -> Result<ShardFrame, FrameError> {
    let t = shard_size(frame.len()).ok_or(FrameError::BadLength(frame.len()))?;
    if frame[0] != SHARD_FMT {
        return Err(FrameError::NotOurs(frame[0]));
    }
    let body = 14 + t;
    let check = u32::from_be_bytes(frame[body..body + 4].try_into().expect("4 bytes"));
    if crc32c(&frame[..body]) != check {
        return Err(FrameError::BadCheck);
    }
    let tag: [u8; 8] = frame[1..9].try_into().expect("8 bytes");
    let size = usize::from(frame[9]) << 16 | usize::from(frame[10]) << 8 | usize::from(frame[11]);
    if size == 0 {
        return Err(FrameError::EmptyItem);
    }
    let k = original_count(size, t);
    if k > MAX_ORIGINAL {
        return Err(FrameError::TooManyShards(k));
    }
    let index = u16::from_be_bytes([frame[12], frame[13]]);
    if usize::from(index) >= k {
        let j = usize::from(index) - k;
        if j >= repair_limit(k) {
            return Err(FrameError::RepairOutOfRange(j));
        }
    }
    Ok(ShardFrame {
        tag,
        size,
        index,
        shard: frame[14..body].to_vec(),
    })
}

// ------------------------------------------------------------------ encoder

/// Why an item could not be cut into shards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FecError {
    /// T is odd or below 2.
    BadShardSize(usize),
    /// An empty item: `size` 0 is not on the wire.
    EmptyItem,
    /// Above the cap the encoder was given, or above [`MAX_ITEM_SIZE`].
    TooLarge {
        /// The item's size.
        size: usize,
        /// The cap that applied.
        cap: usize,
    },
    /// K would be above 32768.
    TooManyShards(usize),
    /// A repair index at or past [`repair_limit`], or past the u16 `index`.
    RepairOutOfRange(usize),
    /// The codec refused (it should not, inside the limits above).
    Codec(String),
}

impl fmt::Display for FecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadShardSize(t) => write!(f, "shard size {t} is not even and at least 2"),
            Self::EmptyItem => write!(f, "empty item"),
            Self::TooLarge { size, cap } => {
                write!(f, "item of {size} bytes is above the cap {cap}")
            }
            Self::TooManyShards(k) => write!(f, "K = {k} is above {MAX_ORIGINAL}"),
            Self::RepairOutOfRange(j) => write!(f, "repair index {j} is out of range"),
            Self::Codec(e) => write!(f, "reed-solomon-simd: {e}"),
        }
    }
}

impl std::error::Error for FecError {}

/// An item cut for one shard size T (§10.2): its K original shards, and
/// repair shards on demand.
pub struct Encoder {
    tag: [u8; 8],
    size: usize,
    t: usize,
    originals: Vec<Vec<u8>>,
}

impl Encoder {
    /// Cut `item` (its bytes exactly as the fingerprint covers them) for
    /// shard size `t`, refusing an item above `cap` bytes. Use
    /// [`BROADCAST_ITEM_MAX_BAND0`] for Band 0.
    pub fn new(item: &[u8], t: usize, cap: usize) -> Result<Self, FecError> {
        if t < 2 || !t.is_multiple_of(2) {
            return Err(FecError::BadShardSize(t));
        }
        if item.is_empty() {
            return Err(FecError::EmptyItem);
        }
        let cap = cap.min(MAX_ITEM_SIZE);
        if item.len() > cap {
            return Err(FecError::TooLarge {
                size: item.len(),
                cap,
            });
        }
        let k = original_count(item.len(), t);
        if k > MAX_ORIGINAL {
            return Err(FecError::TooManyShards(k));
        }
        let originals = item
            .chunks(t)
            .map(|c| {
                let mut s = c.to_vec();
                s.resize(t, 0);
                s
            })
            .collect();
        let fp = fingerprint(item);
        Ok(Self {
            tag: fp[..8].try_into().expect("8 bytes"),
            size: item.len(),
            t,
            originals,
        })
    }

    /// K, the number of original shards.
    pub fn k(&self) -> usize {
        self.originals.len()
    }

    /// T, the shard size.
    pub fn t(&self) -> usize {
        self.t
    }

    /// Original shard `i` (i < K) as a frame.
    pub fn original_frame(&self, i: usize) -> Vec<u8> {
        self.frame(i, self.originals[i].clone())
    }

    /// Every original frame, in index order.
    pub fn original_frames(&self) -> Vec<Vec<u8>> {
        (0..self.k()).map(|i| self.original_frame(i)).collect()
    }

    /// Repair shards `from..to` (j values) as frames. Repair shard j is the
    /// same bytes whatever `to` is (the low-rate codec, §10.2).
    pub fn repair_frames(&self, from: usize, to: usize) -> Result<Vec<Vec<u8>>, FecError> {
        Ok(self
            .repair_shards(to)?
            .into_iter()
            .enumerate()
            .skip(from)
            .map(|(j, s)| self.frame(self.k() + j, s))
            .collect())
    }

    /// Repair shards 0..`count` from a `LowRateEncoder` built with recovery
    /// count `count`.
    fn repair_shards(&self, count: usize) -> Result<Vec<Vec<u8>>, FecError> {
        if count == 0 {
            return Ok(Vec::new());
        }
        let last = count - 1;
        if last >= repair_limit(self.k()) || self.k() + last > usize::from(u16::MAX) {
            return Err(FecError::RepairOutOfRange(last));
        }
        let codec = |e: reed_solomon_simd::Error| FecError::Codec(e.to_string());
        let mut enc = LowRateEncoder::new(self.k(), count, self.t, DefaultEngine::new(), None)
            .map_err(codec)?;
        for s in &self.originals {
            enc.add_original_shard(s).map_err(codec)?;
        }
        let out = enc.encode().map_err(codec)?;
        Ok(out.recovery_iter().map(<[u8]>::to_vec).collect())
    }

    fn frame(&self, index: usize, shard: Vec<u8>) -> Vec<u8> {
        ShardFrame {
            tag: self.tag,
            size: self.size,
            index: u16::try_from(index).expect("index checked against u16"),
            shard,
        }
        .encode()
    }
}

// ------------------------------------------------------------------ receiver

/// An item key (§10.4 rule 6): shards of different keys never mix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ItemKey {
    /// First 8 bytes of the item's fingerprint.
    pub tag: [u8; 8],
    /// The item's size.
    pub size: usize,
    /// The shard size.
    pub t: usize,
}

/// A rebuilt item whose fingerprint matched its tag (§10.4 rule 7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebuilt {
    /// The item's full fingerprint, as an addressed session would give it.
    pub fp: Fingerprint,
    /// The item bytes.
    pub data: Vec<u8>,
}

/// What one frame did to a [`Receiver`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ingest {
    /// Dropped by §10.4 rules 1 to 5 (or the receiver's cap).
    Dropped(FrameError),
    /// A shard whose key and index the receiver already holds (rule 6).
    Duplicate,
    /// A shard of an item already rebuilt, or of a key given up (rule 9).
    AlreadyDone,
    /// Stored. Fewer than K distinct shards so far: not an error.
    NotYet {
        /// Distinct shards held for this key's current set of K.
        have: usize,
        /// K.
        need: usize,
    },
    /// K shards, but the rebuilt bytes did not match the tag (rule 8). The
    /// bytes and that set of K were thrown away. Their indices stay held,
    /// so the next try uses K shards none of them were.
    Mismatch {
        /// Distinct indices taken for this key so far.
        have: usize,
    },
    /// Rule 8's retries ran out: the key's shards are freed. It is not
    /// remembered, so a later pass of the item starts over.
    GaveUp,
    /// The item, rebuilt and checked. Rule 9 is kept per item key (tag,
    /// size, T), so the same item sent at another T is reported again:
    /// callers dedupe by [`Rebuilt::fp`].
    Complete(Rebuilt),
}

struct Partial {
    /// The current set: index → shard, at most K, in arrival order.
    shards: Vec<(u16, Vec<u8>)>,
    /// Every index taken for this key, including spent sets.
    held: HashSet<u16>,
    rebuilds: usize,
    born: u64,
}

/// Collects shards and rebuilds items (§10.4). Kept in memory only; a
/// durable shard store is station #378.
pub struct Receiver {
    cap: usize,
    max_partials: usize,
    partials: HashMap<ItemKey, Partial>,
    done: HashSet<ItemKey>,
    /// `done` in insertion order, to forget the oldest past [`MAX_DONE`].
    done_order: VecDeque<ItemKey>,
    clock: u64,
}

impl Receiver {
    /// A receiver that takes items up to `cap` bytes (use
    /// [`BROADCAST_ITEM_MAX_BAND0`] on Band 0) and keeps at most
    /// `max_partials` partial items, expiring the oldest.
    pub fn new(cap: usize, max_partials: usize) -> Self {
        Self {
            cap,
            max_partials: max_partials.max(1),
            partials: HashMap::new(),
            done: HashSet::new(),
            done_order: VecDeque::new(),
            clock: 0,
        }
    }

    /// Partial items held now.
    pub fn partials(&self) -> usize {
        self.partials.len()
    }

    /// Take one modem frame.
    pub fn ingest(&mut self, frame: &[u8]) -> Ingest {
        let s = match parse_frame(frame) {
            Ok(s) => s,
            Err(e) => return Ingest::Dropped(e),
        };
        if s.size > self.cap {
            return Ingest::Dropped(FrameError::OverCap {
                size: s.size,
                cap: self.cap,
            });
        }
        let key = ItemKey {
            tag: s.tag,
            size: s.size,
            t: s.t(),
        };
        if self.done.contains(&key) {
            return Ingest::AlreadyDone;
        }
        self.clock += 1;
        if !self.partials.contains_key(&key) && self.partials.len() >= self.max_partials {
            let oldest = self
                .partials
                .iter()
                .min_by_key(|(_, p)| p.born)
                .map(|(k, _)| *k)
                .expect("at least one partial");
            self.partials.remove(&oldest);
        }
        let born = self.clock;
        let p = self.partials.entry(key).or_insert_with(|| Partial {
            shards: Vec::new(),
            held: HashSet::new(),
            rebuilds: 0,
            born,
        });
        if !p.held.insert(s.index) {
            return Ingest::Duplicate;
        }
        p.shards.push((s.index, s.shard));
        let k = original_count(key.size, key.t);
        if p.shards.len() < k {
            return Ingest::NotYet {
                have: p.shards.len(),
                need: k,
            };
        }
        let rebuilt = rebuild(key, &p.shards);
        p.rebuilds += 1;
        if let Some(data) = rebuilt {
            let fp = fingerprint(&data);
            if fp[..8] == key.tag {
                self.partials.remove(&key);
                self.remember_done(key);
                return Ingest::Complete(Rebuilt { fp, data });
            }
        }
        if p.rebuilds >= MAX_REBUILDS {
            self.partials.remove(&key);
            return Ingest::GaveUp;
        }
        // Rule 8: a second try uses a different set of K. Sets never
        // share a shard, so a bad shard spoils only the set it is in.
        p.shards.clear();
        Ingest::Mismatch { have: p.held.len() }
    }

    fn remember_done(&mut self, key: ItemKey) {
        if self.done.insert(key) {
            self.done_order.push_back(key);
            if self.done_order.len() > MAX_DONE {
                let old = self.done_order.pop_front().expect("non-empty");
                self.done.remove(&old);
            }
        }
    }
}

/// The item from exactly K distinct shards of `key`, cut to `size`, or
/// `None` if the codec refused. Not checked against the tag here.
fn rebuild(key: ItemKey, set: &[(u16, Vec<u8>)]) -> Option<Vec<u8>> {
    let k = original_count(key.size, key.t);
    let mut originals: Vec<Option<&[u8]>> = vec![None; k];
    let mut repairs = Vec::new();
    for (index, shard) in set {
        let i = usize::from(*index);
        if i < k {
            originals[i] = Some(shard);
        } else {
            repairs.push((i - k, shard.as_slice()));
        }
    }
    let mut item = Vec::with_capacity(k * key.t);
    if repairs.is_empty() {
        for s in originals {
            item.extend_from_slice(s?);
        }
    } else {
        let count = repairs.iter().map(|(j, _)| j + 1).max().expect("non-empty");
        let mut dec = LowRateDecoder::new(k, count, key.t, DefaultEngine::new(), None).ok()?;
        for (i, s) in originals.iter().enumerate() {
            if let Some(s) = s {
                dec.add_original_shard(i, s).ok()?;
            }
        }
        for (j, s) in &repairs {
            dec.add_recovery_shard(*j, s).ok()?;
        }
        let out = dec.decode().ok()?;
        for (i, s) in originals.iter().enumerate() {
            match s {
                Some(s) => item.extend_from_slice(s),
                None => item.extend_from_slice(out.restored_original(i)?),
            }
        }
    }
    item.truncate(key.size);
    Some(item)
}

#[cfg(test)]
mod tests;
