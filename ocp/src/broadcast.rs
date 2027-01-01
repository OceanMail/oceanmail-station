// SPDX-License-Identifier: AGPL-3.0-only
//! Receiving OCP broadcast FEC frames (ocp-draft §10, `0xB1`) from
//! Mercury's broadcast port (station #839, slice E3 of #823).
//!
//! Mercury's broadcast port (default 8100, `docs/TNC.md` in Mercury,
//! "Broadcast Port") is a KISS byte stream, apart from the TNC's control
//! and data ports. A sender writes one FEC frame as one KISS data frame
//! (command `0x00`, `0x01` or `0x02`). Mercury adds its own header and a
//! length, pads to the modem frame, and the listener gets **exactly the
//! original bytes**, with the sender's command byte. Station messages
//! (command `0x03`, `CMD_MODEM_FRAME`) and other commands are not OCP and
//! are counted and left alone.
//!
//! Analogy: the port is a mail slot that drops in loose jigsaw pieces;
//! this module sorts them into boxes ([`fec::Receiver`]) and hands out each
//! picture once it is whole.
//!
//! - [`KissDecoder`] cuts the byte stream into frames, with a size bound,
//!   so a sender in radio range or a broken stream can't grow memory.
//! - [`BroadcastRx`] feeds data frames into a [`fec::Receiver`] and holds
//!   the partial items to [`Limits`]: a count (the receiver's own) and an
//!   age, both local limits (§10.4).
//! - [`Listener`] does both over a connection to the port and gives each
//!   rebuilt item by fingerprint. What the item is, and whether to trust
//!   it, is the caller's: the fingerprint is the only check of the bytes
//!   (AUTH-7).
//! - [`cq_heard`] reads Mercury's `CQFRAME <call> <bandwidth>` control
//!   line, sent when a CQ frame is decoded. It comes on the control port,
//!   not here.
//!
//! Nothing here transmits; [`send`] does, in lab mode only (station #840).
//! Tested against a fake Mercury only: no RF claim.

use crate::fec::{self, Ingest, ItemKey, Rebuilt};
use std::{
    collections::HashMap,
    io,
    net::Ipv4Addr,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    net::TcpStream,
};

/// Mercury's default broadcast port.
pub const BROADCAST_PORT: u16 = 8100;

/// KISS frame end.
pub const FEND: u8 = 0xC0;
/// KISS frame escape.
pub const FESC: u8 = 0xDB;
/// After [`FESC`]: a [`FEND`] byte.
pub const TFEND: u8 = 0xDC;
/// After [`FESC`]: a [`FESC`] byte.
pub const TFESC: u8 = 0xDD;

/// KISS data frames whose payload Mercury hands over exactly as it was
/// sent: standard KISS, VARA's 7-character call sign framing, and
/// unformatted `CMD_DATA`.
pub const DATA_COMMANDS: [u8; 3] = [0x00, 0x01, 0x02];

/// Mercury's station message (the beacon), `CMD_MODEM_FRAME`. Not OCP.
pub const CMD_MODEM_FRAME: u8 = 0x03;

/// Longest KISS frame kept, command byte included. Mercury's largest
/// modem frame is far below it; a longer one is dropped whole.
pub const MAX_KISS_FRAME: usize = 4096;

/// How long a partial item is kept by default from its first shard. A
/// pass of a 2 KiB item takes about 2 minutes on DATAC3 (`ONE2MANY.md`
/// §4), and a repeat comes 2 to 20 minutes later (#823), so an hour keeps
/// several passes together. A named, tunable default.
pub const DEFAULT_MAX_AGE: Duration = Duration::from_secs(3600);

/// One KISS frame: its command byte and payload, unescaped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KissFrame {
    /// The command byte (port in the high nibble, as KISS has it).
    pub cmd: u8,
    /// The frame's bytes after the command byte.
    pub payload: Vec<u8>,
}

/// KISS-encode one frame (for tests and a sender).
pub fn kiss_encode(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 4);
    out.push(FEND);
    for &b in std::iter::once(&cmd).chain(payload) {
        match b {
            FEND => out.extend([FESC, TFEND]),
            FESC => out.extend([FESC, TFESC]),
            b => out.push(b),
        }
    }
    out.push(FEND);
    out
}

/// Cuts a KISS byte stream into frames. Bytes before the first [`FEND`]
/// are skipped. A frame longer than its bound, or with a bad escape, is
/// dropped whole and counted.
pub struct KissDecoder {
    max: usize,
    buf: Vec<u8>,
    /// Inside a frame (a [`FEND`] seen).
    open: bool,
    escaped: bool,
    /// The frame now read is dropped at its end.
    spoiled: bool,
    /// Frames dropped: too long, or a bad escape.
    pub dropped: u64,
}

impl Default for KissDecoder {
    fn default() -> Self {
        Self::new(MAX_KISS_FRAME)
    }
}

impl KissDecoder {
    /// Frames of at most `max` bytes, command byte included.
    pub fn new(max: usize) -> Self {
        Self {
            max,
            buf: Vec::new(),
            open: false,
            escaped: false,
            spoiled: false,
            dropped: 0,
        }
    }

    /// Read `bytes`, adding each whole frame to `out`. Empty frames (two
    /// [`FEND`]s in a row) are not frames.
    pub fn push(&mut self, bytes: &[u8], out: &mut Vec<KissFrame>) {
        for &b in bytes {
            if b == FEND {
                if self.open && (self.spoiled || self.escaped) {
                    self.dropped += 1;
                } else if let Some((&cmd, payload)) = self.buf.split_first() {
                    out.push(KissFrame {
                        cmd,
                        payload: payload.to_vec(),
                    });
                }
                self.buf.clear();
                self.open = true;
                self.escaped = false;
                self.spoiled = false;
                continue;
            }
            if !self.open || self.spoiled {
                continue;
            }
            let b = if self.escaped {
                self.escaped = false;
                match b {
                    TFEND => FEND,
                    TFESC => FESC,
                    _ => {
                        self.spoil();
                        continue;
                    }
                }
            } else if b == FESC {
                self.escaped = true;
                continue;
            } else {
                b
            };
            if self.buf.len() >= self.max {
                self.spoil();
                continue;
            }
            self.buf.push(b);
        }
    }

    fn spoil(&mut self) {
        self.spoiled = true;
        self.buf.clear();
        // Give back what a long frame took.
        self.buf.shrink_to(self.max.min(1024));
    }
}

/// Local limits on partial items (§10.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Largest item taken, in bytes ([`fec::BROADCAST_ITEM_MAX_BAND0`] on
    /// Band 0).
    pub cap: usize,
    /// Partial items held at once; past it the oldest goes.
    pub max_partials: usize,
    /// A partial item is dropped this long after its first shard.
    pub max_age: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            cap: fec::BROADCAST_ITEM_MAX_BAND0,
            max_partials: fec::DEFAULT_MAX_PARTIALS,
            max_age: DEFAULT_MAX_AGE,
        }
    }
}

/// What the frames so far did, for the log.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// KISS data frames that start with [`fec::SHARD_FMT`].
    pub shards: u64,
    /// Other frames: station messages, other commands, other formats. In
    /// [`Listener::counts`] also KISS frames too long or badly escaped.
    pub not_ocp: u64,
    /// Shards the receiver dropped (§10.4 rules 1 to 5, or the cap).
    pub dropped: u64,
    /// Partial items dropped for their age.
    pub expired: u64,
    /// Items rebuilt and checked.
    pub items: u64,
}

/// Broadcast frames into rebuilt items, within [`Limits`].
pub struct BroadcastRx {
    rx: fec::Receiver,
    limits: Limits,
    /// When each partial item's first shard came.
    born: HashMap<ItemKey, Instant>,
    /// What the frames so far did.
    pub counts: Counts,
}

impl BroadcastRx {
    /// A receiver with these limits.
    pub fn new(limits: Limits) -> Self {
        Self {
            rx: fec::Receiver::new(limits.cap, limits.max_partials),
            limits,
            born: HashMap::new(),
            counts: Counts::default(),
        }
    }

    /// Partial items held now.
    pub fn partials(&self) -> usize {
        self.rx.partials()
    }

    /// Drop the partial items older than the age limit at `now`. Returns
    /// how many went.
    pub fn expire(&mut self, now: Instant) -> usize {
        let max_age = self.limits.max_age;
        let old: Vec<ItemKey> = self
            .born
            .iter()
            .filter(|(_, born)| now.saturating_duration_since(**born) >= max_age)
            .map(|(key, _)| *key)
            .collect();
        let mut gone = 0;
        for key in old {
            self.born.remove(&key);
            if self.rx.forget(&key) {
                gone += 1;
            }
        }
        self.counts.expired += gone as u64;
        gone
    }

    /// Take one KISS frame heard at `now`. `None`: not an OCP broadcast
    /// frame, left alone. Partial items past their age go first.
    pub fn frame(&mut self, frame: &KissFrame, now: Instant) -> Option<Ingest> {
        if !DATA_COMMANDS.contains(&frame.cmd) || frame.payload.first() != Some(&fec::SHARD_FMT) {
            self.counts.not_ocp += 1;
            return None;
        }
        self.counts.shards += 1;
        self.expire(now);
        let key = fec::parse_shard(&frame.payload).ok().map(|s| ItemKey {
            tag: s.tag,
            size: s.size,
            t: s.t(),
        });
        let ingest = self.rx.ingest(&frame.payload);
        match (&ingest, key) {
            (Ingest::Dropped(_), _) => self.counts.dropped += 1,
            (Ingest::Complete(_) | Ingest::GaveUp, Some(key)) => {
                self.born.remove(&key);
            }
            (Ingest::NotYet { .. } | Ingest::Mismatch { .. }, Some(key)) => {
                self.born.entry(key).or_insert(now);
            }
            _ => {}
        }
        if let Ingest::Complete(_) = ingest {
            self.counts.items += 1;
        }
        // The receiver drops its oldest partial past the count limit, also
        // when the new key's shard completes it at once: keep `born` to
        // exactly the keys it still holds, so an evicted item's next pass
        // starts its age again.
        if self.born.len() > self.rx.partials() {
            let rx = &self.rx;
            self.born.retain(|key, _| rx.holds(key));
        }
        Some(ingest)
    }
}

/// Items from a connection to Mercury's broadcast port.
pub struct Listener<R> {
    reader: R,
    kiss: KissDecoder,
    rx: BroadcastRx,
    frames: std::collections::VecDeque<KissFrame>,
}

impl Listener<TcpStream> {
    /// Connect to the broadcast port on this host.
    pub async fn connect(port: u16, limits: Limits) -> io::Result<Self> {
        let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        Ok(Self::new(stream, limits))
    }
}

impl<R: AsyncRead + Unpin> Listener<R> {
    /// A listener on `reader`, a stream from the broadcast port.
    pub fn new(reader: R, limits: Limits) -> Self {
        Self {
            reader,
            kiss: KissDecoder::default(),
            rx: BroadcastRx::new(limits),
            frames: Default::default(),
        }
    }

    /// The next item rebuilt and checked against its fingerprint, or
    /// `None` once the port closed. Everything else is counted
    /// ([`Self::counts`]) and passed over.
    pub async fn next_item(&mut self) -> io::Result<Option<Rebuilt>> {
        let mut buf = [0u8; 2048];
        loop {
            while let Some(frame) = self.frames.pop_front() {
                if let Some(Ingest::Complete(item)) = self.rx.frame(&frame, Instant::now()) {
                    return Ok(Some(item));
                }
            }
            let n = self.reader.read(&mut buf).await?;
            if n == 0 {
                return Ok(None);
            }
            let mut out = Vec::new();
            self.kiss.push(&buf[..n], &mut out);
            self.frames.extend(out);
        }
    }

    /// What the frames so far did.
    pub fn counts(&self) -> Counts {
        Counts {
            not_ocp: self.rx.counts.not_ocp + self.kiss.dropped,
            ..self.rx.counts
        }
    }

    /// Partial items held now.
    pub fn partials(&self) -> usize {
        self.rx.partials()
    }
}

/// A CQ frame Mercury decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CqHeard {
    /// The sending Station's call sign, as on the air (up to 15
    /// characters).
    pub call: String,
    /// The bandwidth the CQ advertises, digits as sent. Mercury sends
    /// `500`, `2300` or `2750`; another value is kept, not judged here.
    pub bandwidth: String,
}

/// Mercury's control line `CQFRAME <call> <bandwidth>`, sent when it
/// decodes a CQ frame. Nothing may follow the bandwidth.
pub fn cq_heard(line: &str) -> Option<CqHeard> {
    let mut words = line.trim_end_matches(['\r', '\n']).split(' ');
    if words.next() != Some("CQFRAME") {
        return None;
    }
    let (call, bandwidth) = (words.next()?, words.next()?);
    let call_ok = (1..=15).contains(&call.len())
        && call
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'/');
    let bw_ok = !bandwidth.is_empty() && bandwidth.bytes().all(|b| b.is_ascii_digit());
    (words.next().is_none() && call_ok && bw_ok).then(|| CqHeard {
        call: call.to_string(),
        bandwidth: bandwidth.to_string(),
    })
}

pub mod send;

#[cfg(test)]
mod tests;
