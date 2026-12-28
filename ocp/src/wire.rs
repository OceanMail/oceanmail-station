// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.1/0.2 wire encoding (`oceanmail-project` `docs/specifications/ocp-draft.md`
//! §2–§3: [spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding), [spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), PROGRESS in [spec §7.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#71-new-message)).
//!
//! Pure byte-level code: no I/O, no storage. Every decoder is bounds-checked
//! and returns [`WireError`] instead of panicking on hostile input.

use sha2::{Digest, Sha256};
use std::fmt;
use tokio::io::{AsyncRead, AsyncReadExt};

/// The three bytes every HELLO body starts with ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), HELLO).
pub const MAGIC: &[u8; 3] = b"OCP";

/// Message type HELLO: magic, versions, capabilities, station, band and
/// sealing flag ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). See [`Hello`].
pub const HELLO: u8 = 0x01;
/// Message type OFFER: the items on offer ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). See [`OfferEntry`].
pub const OFFER: u8 = 0x02;
/// Message type WANT: the byte ranges the receiver still wants ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
/// See [`WantEntry`].
pub const WANT: u8 = 0x03;
/// Message type ITEM: item bytes from an offset ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). See [`ItemChunk`].
pub const ITEM: u8 = 0x04;
/// Message type END, empty: the sender has nothing more to send in this
/// session ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub const END: u8 = 0x05;
/// Message type CUSTODY: one [`CustodyStatus`] per item ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub const CUSTODY: u8 = 0x06;
/// Message type BYE, empty: the caller ends the session ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub const BYE: u8 = 0x07;
/// Message type PROGRESS, 0.2 and 0.3: receiver progress (`n`, then `index`,
/// `have` per item; [spec §7.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#71-new-message)).
pub const PROGRESS: u8 = 0x08;
/// Message type ERROR: `code`, `reason`; the sender closes the session
/// ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). Codes are the `ERR_*` constants.
pub const ERROR: u8 = 0x0F;

/// ERROR code 1: the two HELLOs list no common version ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), [spec §4](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#4-session-01)).
pub const ERR_NO_COMMON_VERSION: u8 = 1;
/// ERROR code 2: the HELLOs' sealing flags differ ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), [spec §4](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#4-session-01)).
pub const ERR_SEALING_MISMATCH: u8 = 2;
/// ERROR code 3: the band is refused, in the HELLO or an OFFER entry
/// ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), [spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rules 2 and 3).
pub const ERR_BAND_REFUSED: u8 = 3;
/// ERROR code 4: a malformed message or a broken receiver rule ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01),
/// [spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later)).
pub const ERR_MALFORMED: u8 = 4;
/// 0.3: peer authentication failed: a HELLO that lists 0.3 without the
/// handshake fields, a handshake tag or a message tag that does not verify
/// (wrong key, altered, injected, replayed, reordered or reflected
/// message), or a low-order key (ADR-026 §2-§3).
pub const ERR_AUTH_FAILED: u8 = 5;
/// 0.3: no valid link key for the peer: unknown station or key id, or an
/// expired key (ADR-026 §5).
pub const ERR_UNKNOWN_PEER_KEY: u8 = 6;

/// Largest message body this implementation accepts. The spec sets no
/// limit; this is a local resource guard so a peer cannot make us allocate
/// an arbitrary buffer from one length prefix. The Python prototype sends
/// ITEM bodies of at most 8 KiB plus a few header bytes, and an OFFER of
/// 1 MiB would list about 37,000 items.
pub const MAX_BODY: usize = 1 << 20;

/// Bytes of item data per ITEM message, as in the Python prototype.
pub const ITEM_CHUNK: usize = 8192;

/// An item's content fingerprint: the first 16 bytes of SHA-256 over the
/// item exactly as sent ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding)). See [`fingerprint`].
pub type Fingerprint = [u8; 16];

/// First 16 bytes of SHA-256 over the item exactly as sent ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding)).
pub fn fingerprint(data: &[u8]) -> Fingerprint {
    let digest = Sha256::digest(data);
    let mut fp = [0u8; 16];
    fp.copy_from_slice(&digest[..16]);
    fp
}

/// Why a message body could not be decoded. Every decoder in this module
/// returns one of these instead of panicking on hostile input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    /// Message body ended before a field was complete.
    Short,
    /// A varint longer than 64 bits.
    VarintTooLong,
    /// HELLO without the "OCP" magic.
    BadMagic,
    /// A `str` field that is not UTF-8.
    BadUtf8,
    /// A band outside 0–3.
    BadBand(u8),
    /// A sealing flag other than 0 or 1.
    BadSealing(u8),
    /// A CUSTODY status other than 0, 1 or 2.
    BadStatus(u8),
    /// Bytes left over after the last field of a fixed-shape message.
    Trailing,
    /// A length prefix larger than [`MAX_BODY`].
    TooLarge(u64),
    /// A message type 0.1 does not define.
    UnknownType(u8),
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WireError::Short => write!(f, "short message"),
            WireError::VarintTooLong => write!(f, "varint too long"),
            WireError::BadMagic => write!(f, "bad magic"),
            WireError::BadUtf8 => write!(f, "string is not UTF-8"),
            WireError::BadBand(b) => write!(f, "band {b} out of range"),
            WireError::BadSealing(s) => write!(f, "sealing flag {s} out of range"),
            WireError::BadStatus(s) => write!(f, "custody status {s} out of range"),
            WireError::Trailing => write!(f, "trailing bytes"),
            WireError::TooLarge(n) => write!(f, "message length {n} exceeds limit"),
            WireError::UnknownType(t) => write!(f, "unknown message type 0x{t:02x}"),
        }
    }
}

impl std::error::Error for WireError {}

// --- primitives --------------------------------------------------------------

/// Append `n` as an unsigned LEB128 varint ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding)).
pub fn put_varint(out: &mut Vec<u8>, mut n: u64) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// Append a `str`: varint length, then the UTF-8 bytes ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding)).
pub fn put_str(out: &mut Vec<u8>, s: &str) {
    put_varint(out, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// Cursor over one message body. Every read is bounds-checked and returns
/// [`WireError::Short`] when the body ends first.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `buf`.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    /// One byte.
    pub fn u8(&mut self) -> Result<u8, WireError> {
        let v = *self.buf.get(self.pos).ok_or(WireError::Short)?;
        self.pos += 1;
        Ok(v)
    }

    /// An unsigned LEB128 varint of at most 64 bits ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding));
    /// [`WireError::VarintTooLong`] past that.
    pub fn varint(&mut self) -> Result<u64, WireError> {
        let mut v: u64 = 0;
        let mut shift = 0u32;
        loop {
            let c = self.u8()?;
            let low = u64::from(c & 0x7f);
            // The 10th byte may only carry the top bit of a u64.
            if shift == 63 && low > 1 {
                return Err(WireError::VarintTooLong);
            }
            v |= low << shift;
            if c & 0x80 == 0 {
                return Ok(v);
            }
            shift += 7;
            if shift > 63 {
                return Err(WireError::VarintTooLong);
            }
        }
    }

    /// The next `n` bytes, borrowed from the body.
    pub fn raw(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError::Short)?;
        let v = self.buf.get(self.pos..end).ok_or(WireError::Short)?;
        self.pos = end;
        Ok(v)
    }

    /// A count or length that must fit in the remaining body; anything larger
    /// is malformed by construction, so it never drives an allocation.
    pub fn count(&mut self) -> Result<usize, WireError> {
        let n = self.varint()?;
        if n > (self.buf.len() - self.pos) as u64 {
            return Err(WireError::Short);
        }
        Ok(n as usize)
    }

    /// A `str` field: varint length, then UTF-8 bytes ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding));
    /// [`WireError::BadUtf8`] if they are not UTF-8.
    pub fn str(&mut self) -> Result<String, WireError> {
        let n = self.count()?;
        let raw = self.raw(n)?;
        String::from_utf8(raw.to_vec()).map_err(|_| WireError::BadUtf8)
    }

    /// A 16-byte [`Fingerprint`].
    pub fn fp(&mut self) -> Result<Fingerprint, WireError> {
        let mut fp = [0u8; 16];
        fp.copy_from_slice(self.raw(16)?);
        Ok(fp)
    }

    /// Everything left in the body (the data of an ITEM).
    pub fn rest(&mut self) -> &'a [u8] {
        let v = &self.buf[self.pos..];
        self.pos = self.buf.len();
        v
    }

    /// `Ok` if the whole body was read, [`WireError::Trailing`] otherwise
    /// ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 6).
    pub fn finish(&self) -> Result<(), WireError> {
        if self.pos == self.buf.len() {
            Ok(())
        } else {
            Err(WireError::Trailing)
        }
    }
}

/// Frame one message: `type: u8`, `len: varint`, `body` ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding)).
pub fn frame(msg_type: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 6);
    out.push(msg_type);
    put_varint(&mut out, body.len() as u64);
    out.extend_from_slice(body);
    out
}

/// Read one framed message. `Ok(None)` is a clean or mid-frame end of
/// stream (the link closed); the Python prototype treats both the same.
pub async fn read_frame<R: AsyncRead + Unpin>(
    r: &mut R,
) -> Result<Option<(u8, Vec<u8>)>, ReadError> {
    let mut t = [0u8; 1];
    if !read_full(r, &mut t).await? {
        return Ok(None);
    }
    let mut len: u64 = 0;
    let mut shift = 0u32;
    loop {
        let mut c = [0u8; 1];
        if !read_full(r, &mut c).await? {
            return Ok(None);
        }
        let low = u64::from(c[0] & 0x7f);
        if shift == 63 && low > 1 {
            return Err(ReadError::Wire(WireError::VarintTooLong));
        }
        len |= low << shift;
        if c[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return Err(ReadError::Wire(WireError::VarintTooLong));
        }
    }
    if len > MAX_BODY as u64 {
        return Err(ReadError::Wire(WireError::TooLarge(len)));
    }
    match read_body(r, len as usize).await? {
        Ok(body) => Ok(Some((t[0], body))),
        Err(_partial) => Ok(None),
    }
}

/// How many body bytes [`read_body`] asks the stream for at a time.
const READ_CHUNK: usize = 8192;

/// Read a `len`-byte body as it arrives. Memory grows with the bytes
/// received, not with the declared length, so a header that claims up to
/// [`MAX_BODY`] and is followed by little or nothing costs at most about
/// one [`READ_CHUNK`]. `Err` holds what arrived before the stream ended.
async fn read_body<R: AsyncRead + Unpin>(
    r: &mut R,
    len: usize,
) -> Result<Result<Vec<u8>, Vec<u8>>, ReadError> {
    let mut body = Vec::with_capacity(len.min(READ_CHUNK));
    while body.len() < len {
        let start = body.len();
        body.resize(start + (len - start).min(READ_CHUNK), 0);
        let n = r.read(&mut body[start..]).await.map_err(ReadError::Io)?;
        body.truncate(start + n);
        if n == 0 {
            return Ok(Err(body));
        }
    }
    Ok(Ok(body))
}

/// Fill `buf`; `false` when the stream ended first.
async fn read_full<R: AsyncRead + Unpin>(r: &mut R, buf: &mut [u8]) -> Result<bool, ReadError> {
    let mut got = 0;
    while got < buf.len() {
        let n = r.read(&mut buf[got..]).await.map_err(ReadError::Io)?;
        if n == 0 {
            return Ok(false);
        }
        got += n;
    }
    Ok(true)
}

/// Why [`read_frame`] failed.
#[derive(Debug)]
pub enum ReadError {
    /// The link's read failed.
    Io(std::io::Error),
    /// The frame header was invalid: a length varint too long or a body
    /// larger than [`MAX_BODY`].
    Wire(WireError),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReadError::Io(e) => write!(f, "link I/O: {e}"),
            ReadError::Wire(e) => write!(f, "{e}"),
        }
    }
}

// --- messages ----------------------------------------------------------------

/// A protocol version, compared as (major, minor).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    /// Major version; 0 for every prototype version ([spec §0](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#0-versions)).
    pub major: u8,
    /// Minor version.
    pub minor: u8,
}

/// Versions this implementation speaks. 0.x are prototypes; 1.0 is reserved
/// for the first version the owner declares finished (ADR-014).
pub const SUPPORTED_VERSIONS: &[Version] = &[V0_1, V0_2, V0_3];

/// Most versions a HELLO carries: the count is one byte (spec §3). A
/// [`Hello`] listing more is encoded with its first 255 only (station #257).
pub const MAX_HELLO_VERSIONS: usize = u8::MAX as usize;

// This build's own list always fits, so its HELLO is never cut.
const _: () = assert!(SUPPORTED_VERSIONS.len() <= MAX_HELLO_VERSIONS);

/// OCP 0.1: one-way caller-to-responder exchange.
pub const V0_1: Version = Version { major: 0, minor: 1 };
/// OCP 0.2: two-way exchange in one session, receiver PROGRESS.
pub const V0_2: Version = Version { major: 0, minor: 2 };
/// OCP 0.3: 0.2 plus peer authentication (ADR-026): the HELLO carries the
/// handshake fields ([`HelloAuth`]) and every later message except ERROR
/// is followed by a [`TAG_LEN`]-byte tag. A side lists 0.3 only when it
/// can authenticate (it has link keys and `peer_auth` is not `off`).
pub const V0_3: Version = Version { major: 0, minor: 3 };

/// 0.3: length of the tag after each message and in the HELLO.
pub const TAG_LEN: usize = 16;
/// 0.3: length of the HELLO's X25519 ephemeral public key.
pub const EPHEMERAL_LEN: usize = 32;

/// Highest version both sides list ([spec §4](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#4-session-01)), or `None` (then the side
/// that sees it sends [`ERR_NO_COMMON_VERSION`]).
pub fn common_version(ours: &[Version], theirs: &[Version]) -> Option<Version> {
    ours.iter().filter(|v| theirs.contains(v)).max().copied()
}

/// A HELLO message ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)): the first message each side sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hello {
    /// Every version this side speaks; the session runs at the highest
    /// common one ([spec §4](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#4-session-01)).
    pub versions: Vec<Version>,
    /// Capabilities; none are defined in 0.1 or 0.2, so this is empty.
    pub caps: Vec<u64>,
    /// The sending Station's name.
    pub station: String,
    /// The session's band, 0–3, in the clear.
    pub band: u8,
    /// `true` if this deployment seals Band 2. Both sides must agree, or the
    /// session ends with [`ERR_SEALING_MISMATCH`].
    pub sealing: bool,
}

impl Hello {
    /// The framed HELLO message.
    pub fn encode(&self) -> Vec<u8> {
        frame(HELLO, &self.body())
    }

    /// The HELLO body (0.1 fields only, no 0.3 extension).
    ///
    /// The version count is one byte, so at most [`MAX_HELLO_VERSIONS`]
    /// versions are written: the first 255, with a count that matches them.
    /// Before #257 the count wrapped (256 became 0) and the peer decoded the
    /// version bytes as the rest of the HELLO. `SUPPORTED_VERSIONS` is far
    /// below the limit (checked at compile time), so no HELLO this build
    /// sends is cut.
    pub fn body(&self) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(MAGIC);
        let versions = &self.versions[..self.versions.len().min(MAX_HELLO_VERSIONS)];
        // Fits: `versions` has at most `MAX_HELLO_VERSIONS` (255) entries.
        b.push(versions.len() as u8);
        for v in versions {
            b.push(v.major);
            b.push(v.minor);
        }
        put_varint(&mut b, self.caps.len() as u64);
        for c in &self.caps {
            put_varint(&mut b, *c);
        }
        put_str(&mut b, &self.station);
        b.push(self.band);
        b.push(u8::from(self.sealing));
        b
    }

    /// Decode a HELLO body. Trailing bytes after `sealing` are ignored: a later version may
    /// extend the HELLO, and version negotiation needs the 0.1 fields first.
    pub fn decode(body: &[u8]) -> Result<Self, WireError> {
        Self::read_fields(&mut Reader::new(body))
    }

    fn read_fields(r: &mut Reader<'_>) -> Result<Self, WireError> {
        if r.raw(3)? != MAGIC {
            return Err(WireError::BadMagic);
        }
        let nver = r.u8()?;
        let mut versions = Vec::with_capacity(usize::from(nver));
        for _ in 0..nver {
            versions.push(Version {
                major: r.u8()?,
                minor: r.u8()?,
            });
        }
        let ncap = r.count()?;
        let mut caps = Vec::with_capacity(ncap);
        for _ in 0..ncap {
            caps.push(r.varint()?);
        }
        let station = r.str()?;
        let band = r.u8()?;
        if band > 3 {
            return Err(WireError::BadBand(band));
        }
        let sealing = match r.u8()? {
            0 => false,
            1 => true,
            s => return Err(WireError::BadSealing(s)),
        };
        Ok(Hello {
            versions,
            caps,
            station,
            band,
            sealing,
        })
    }
}

/// 0.3 HELLO extension (ADR-026 §2), right after `sealing`:
/// `key_id: str`, `e: bytes(32)`, `tag: bytes(16)`, and nothing after it.
/// `e` is the sender's ephemeral X25519 key; `tag` is its Noise KK
/// handshake payload tag (caller: message 1, over the OFFER sent with the
/// HELLO; responder: message 2). The HELLO "without e and tag" that the handshake
/// hashes is the body without its last 48 bytes ([`HelloAuth::hashed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelloAuth {
    /// The sender's link-key id (ADR-026 §1).
    pub key_id: String,
    /// The sender's fresh X25519 ephemeral public key.
    pub ephemeral: [u8; EPHEMERAL_LEN],
    /// The sender's Noise KK handshake payload tag.
    pub tag: [u8; TAG_LEN],
}

impl HelloAuth {
    /// The body prefix the handshake hashes: the HELLO's 0.1 fields and
    /// `key_id`, without `e` and `tag`.
    pub fn hashed(hello: &Hello, key_id: &str) -> Vec<u8> {
        let mut b = hello.body();
        put_str(&mut b, key_id);
        b
    }

    /// The framed 0.3 HELLO: `hashed` (from [`HelloAuth::hashed`]), `e`, `tag`.
    pub fn encode(hashed: &[u8], ephemeral: &[u8; EPHEMERAL_LEN], tag: &[u8; TAG_LEN]) -> Vec<u8> {
        let mut b = Vec::with_capacity(hashed.len() + EPHEMERAL_LEN + TAG_LEN);
        b.extend_from_slice(hashed);
        b.extend_from_slice(ephemeral);
        b.extend_from_slice(tag);
        frame(HELLO, &b)
    }

    /// The extension of a HELLO body, if any. `Ok(None)`: nothing after
    /// `sealing`. Bytes after `sealing` that are not exactly one extension
    /// are malformed. Only meaningful when the session runs at 0.3: an
    /// earlier version ignores these bytes ([`Hello::decode`]).
    pub fn decode(body: &[u8]) -> Result<Option<Self>, WireError> {
        let mut r = Reader::new(body);
        Hello::read_fields(&mut r)?;
        if r.pos == body.len() {
            return Ok(None);
        }
        let key_id = r.str()?;
        let mut ephemeral = [0u8; EPHEMERAL_LEN];
        ephemeral.copy_from_slice(r.raw(EPHEMERAL_LEN)?);
        let mut tag = [0u8; TAG_LEN];
        tag.copy_from_slice(r.raw(TAG_LEN)?);
        r.finish()?;
        Ok(Some(Self {
            key_id,
            ephemeral,
            tag,
        }))
    }
}

/// One OFFER entry ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferEntry {
    /// The item's fingerprint.
    pub fp: Fingerprint,
    /// The item's size in bytes.
    pub size: u64,
    /// The item's band, 0–3; it must match the HELLO band ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 3).
    pub band: u8,
    /// Item flags; bit 0 is [`FLAG_SEALED`].
    pub flags: u8,
}

/// [`OfferEntry::flags`] bit 0: the item is sealed ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub const FLAG_SEALED: u8 = 0x01;

impl OfferEntry {
    /// `true` if [`FLAG_SEALED`] is set.
    pub fn sealed(&self) -> bool {
        self.flags & FLAG_SEALED != 0
    }
}

/// The framed OFFER message for `items` ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn encode_offer(items: &[OfferEntry]) -> Vec<u8> {
    let mut b = Vec::new();
    put_varint(&mut b, items.len() as u64);
    for it in items {
        b.extend_from_slice(&it.fp);
        put_varint(&mut b, it.size);
        b.push(it.band);
        b.push(it.flags);
    }
    frame(OFFER, &b)
}

/// Decode an OFFER body ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). A band outside 0–3 or trailing bytes
/// is an error.
pub fn decode_offer(body: &[u8]) -> Result<Vec<OfferEntry>, WireError> {
    let mut r = Reader::new(body);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let fp = r.fp()?;
        let size = r.varint()?;
        let band = r.u8()?;
        if band > 3 {
            return Err(WireError::BadBand(band));
        }
        let flags = r.u8()?;
        out.push(OfferEntry {
            fp,
            size,
            band,
            flags,
        });
    }
    r.finish()?;
    Ok(out)
}

/// A wanted byte range; `length == 0` means "to the end" ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Range {
    /// First wanted byte.
    pub start: u64,
    /// Number of bytes; 0 means "to the end of the item".
    pub length: u64,
}

/// One WANT entry ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)): the byte ranges wanted from one offered item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WantEntry {
    /// Position of the item in the OFFER this WANT answers.
    pub index: u64,
    /// The wanted ranges ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 7 says which are valid).
    pub ranges: Vec<Range>,
}

/// The framed WANT message for `wants` ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn encode_want(wants: &[WantEntry]) -> Vec<u8> {
    let mut b = Vec::new();
    put_varint(&mut b, wants.len() as u64);
    for w in wants {
        put_varint(&mut b, w.index);
        put_varint(&mut b, w.ranges.len() as u64);
        for r in &w.ranges {
            put_varint(&mut b, r.start);
            put_varint(&mut b, r.length);
        }
    }
    frame(WANT, &b)
}

/// Decode a WANT body ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). Range checks against the OFFER are the
/// session's job ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 7).
pub fn decode_want(body: &[u8]) -> Result<Vec<WantEntry>, WireError> {
    let mut r = Reader::new(body);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let index = r.varint()?;
        let nr = r.count()?;
        let mut ranges = Vec::with_capacity(nr);
        for _ in 0..nr {
            ranges.push(Range {
                start: r.varint()?,
                length: r.varint()?,
            });
        }
        out.push(WantEntry { index, ranges });
    }
    r.finish()?;
    Ok(out)
}

/// One ITEM message ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)), borrowing its data from the body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemChunk<'a> {
    /// Position of the item in the OFFER.
    pub index: u64,
    /// Offset of `data` in the item; it must be the next expected byte
    /// ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 6).
    pub offset: u64,
    /// The item bytes `[offset, offset + data.len())`.
    pub data: &'a [u8],
}

/// The framed ITEM message carrying `data` at `offset` of item `index`
/// ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). Senders split items into chunks of at most [`ITEM_CHUNK`].
pub fn encode_item(index: u64, offset: u64, data: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(data.len() + 20);
    put_varint(&mut b, index);
    put_varint(&mut b, offset);
    b.extend_from_slice(data);
    frame(ITEM, &b)
}

/// Decode an ITEM body ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)). An ITEM with no data is the session's
/// error to raise ([spec §4.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#41-receiver-rules-01-and-later) rule 6).
pub fn decode_item(body: &[u8]) -> Result<ItemChunk<'_>, WireError> {
    let mut r = Reader::new(body);
    let index = r.varint()?;
    let offset = r.varint()?;
    Ok(ItemChunk {
        index,
        offset,
        data: r.rest(),
    })
}

/// Per-item custody status ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01), CUSTODY).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CustodyStatus {
    /// Stored durably and fingerprint verified: the next hop holds a
    /// verified durable copy. Never "delivered" (ADR-005).
    Stored = 0,
    /// Fingerprint mismatch; the bytes were discarded.
    Mismatch = 1,
    /// The receiver refused the item.
    Refused = 2,
}

impl CustodyStatus {
    /// The status for wire value `v`; [`WireError::BadStatus`] for anything
    /// but 0, 1 or 2.
    pub fn from_u8(v: u8) -> Result<Self, WireError> {
        match v {
            0 => Ok(CustodyStatus::Stored),
            1 => Ok(CustodyStatus::Mismatch),
            2 => Ok(CustodyStatus::Refused),
            s => Err(WireError::BadStatus(s)),
        }
    }
}

/// The framed CUSTODY message: `(OFFER index, status)` per item ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn encode_custody(records: &[(u64, CustodyStatus)]) -> Vec<u8> {
    let mut b = Vec::new();
    put_varint(&mut b, records.len() as u64);
    for (i, st) in records {
        put_varint(&mut b, *i);
        b.push(*st as u8);
    }
    frame(CUSTODY, &b)
}

/// Decode a CUSTODY body into `(OFFER index, status)` pairs ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn decode_custody(body: &[u8]) -> Result<Vec<(u64, CustodyStatus)>, WireError> {
    let mut r = Reader::new(body);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let i = r.varint()?;
        let st = CustodyStatus::from_u8(r.u8()?)?;
        out.push((i, st));
    }
    r.finish()?;
    Ok(out)
}

/// The framed PROGRESS message (0.2 and 0.3): per item, `(OFFER index, bytes the
/// receiver now holds durably)` ([spec §7.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#71-new-message)). Never custody.
pub fn encode_progress(records: &[(u64, u64)]) -> Vec<u8> {
    let mut b = Vec::new();
    put_varint(&mut b, records.len() as u64);
    for (i, have) in records {
        put_varint(&mut b, *i);
        put_varint(&mut b, *have);
    }
    frame(PROGRESS, &b)
}

/// Decode a PROGRESS body into `(OFFER index, have)` pairs ([spec §7.1](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#71-new-message)).
/// Checking `have` against the item size is the session's job.
pub fn decode_progress(body: &[u8]) -> Result<Vec<(u64, u64)>, WireError> {
    let mut r = Reader::new(body);
    let n = r.count()?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        out.push((r.varint()?, r.varint()?));
    }
    r.finish()?;
    Ok(out)
}

/// The framed ERROR message with `code` (an `ERR_*` constant) and a
/// human-readable `reason` ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn encode_error(code: u8, reason: &str) -> Vec<u8> {
    let mut b = vec![code];
    put_str(&mut b, reason);
    frame(ERROR, &b)
}

/// Decode an ERROR body ([spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)): `code`, `reason`. A reason that fails to parse is reported
/// as empty rather than hiding the code.
pub fn decode_error(body: &[u8]) -> Result<(u8, String), WireError> {
    let mut r = Reader::new(body);
    let code = r.u8()?;
    let reason = r.str().unwrap_or_default();
    Ok((code, reason))
}

/// The framed message `msg_type` with an empty body (END, BYE; [spec §3](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#3-messages-01)).
pub fn encode_empty(msg_type: u8) -> Vec<u8> {
    frame(msg_type, &[])
}

/// The message type's name for logs, or `"unknown"`.
pub fn type_name(t: u8) -> &'static str {
    match t {
        HELLO => "HELLO",
        OFFER => "OFFER",
        WANT => "WANT",
        ITEM => "ITEM",
        END => "END",
        CUSTODY => "CUSTODY",
        BYE => "BYE",
        PROGRESS => "PROGRESS",
        ERROR => "ERROR",
        _ => "unknown",
    }
}

/// Message types defined at `v` ([spec §2](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#2-encoding): in 0.1, 0.2 and 0.3 an
/// unknown type is an error; 0.3 adds no type). Before a version is negotiated, `v` is 0.1.
pub fn is_known_type(t: u8, v: Version) -> bool {
    matches!(t, HELLO | OFFER | WANT | ITEM | END | CUSTODY | BYE | ERROR)
        || (t == PROGRESS && v >= V0_2)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // Golden vectors produced by lab/s0-sim/ocp.py (the Python prototype).

    #[test]
    fn varint_matches_python() {
        let mut b = Vec::new();
        put_varint(&mut b, 300);
        assert_eq!(b, unhex("ac02"));
        b.clear();
        put_varint(&mut b, 16384);
        assert_eq!(b, unhex("808001"));
        b.clear();
        put_varint(&mut b, u64::MAX);
        assert_eq!(Reader::new(&b).varint().unwrap(), u64::MAX);
    }

    #[test]
    fn varint_rejects_overlong() {
        // 11 continuation bytes
        let b = [0xffu8; 11];
        assert_eq!(Reader::new(&b).varint(), Err(WireError::VarintTooLong));
        // 10th byte carrying more than the top bit
        let mut b = vec![0xffu8; 9];
        b.push(0x02);
        assert_eq!(Reader::new(&b).varint(), Err(WireError::VarintTooLong));
    }

    #[test]
    fn hello_matches_python() {
        let h = Hello {
            versions: vec![V0_1],
            caps: vec![],
            station: "N1".into(),
            band: 1,
            sealing: false,
        };
        let wire = h.encode();
        assert_eq!(wire, unhex("010c4f435001000100024e310100"));
        assert_eq!(Hello::decode(&wire[2..]).unwrap(), h);
    }

    #[test]
    fn hello_rejects_bad_fields() {
        let good = unhex("4f435001000100024e310100");
        let mut bad_magic = good.clone();
        bad_magic[0] = b'X';
        assert_eq!(Hello::decode(&bad_magic), Err(WireError::BadMagic));
        let mut bad_band = good.clone();
        bad_band[10] = 4;
        assert_eq!(Hello::decode(&bad_band), Err(WireError::BadBand(4)));
        let mut bad_seal = good.clone();
        bad_seal[11] = 2;
        assert_eq!(Hello::decode(&bad_seal), Err(WireError::BadSealing(2)));
        assert_eq!(Hello::decode(&good[..11]), Err(WireError::Short));
        // trailing bytes tolerated (later versions may extend HELLO)
        let mut longer = good.clone();
        longer.push(9);
        assert!(Hello::decode(&longer).is_ok());
    }

    #[test]
    fn offer_want_item_custody_error_match_python() {
        let data = b"hello world";
        let fp = fingerprint(data);
        assert_eq!(fp.to_vec(), unhex("b94d27b9934d3e08a52e52d7da7dabfa"));
        let offer = vec![OfferEntry {
            fp,
            size: data.len() as u64,
            band: 2,
            flags: FLAG_SEALED,
        }];
        let wire = encode_offer(&offer);
        assert_eq!(wire, unhex("021401b94d27b9934d3e08a52e52d7da7dabfa0b0201"));
        assert_eq!(decode_offer(&wire[2..]).unwrap(), offer);

        let want = vec![WantEntry {
            index: 0,
            ranges: vec![Range {
                start: 5,
                length: 0,
            }],
        }];
        let wire = encode_want(&want);
        assert_eq!(wire, unhex("03050100010500"));
        assert_eq!(decode_want(&wire[2..]).unwrap(), want);

        let wire = encode_item(0, 5, &data[5..]);
        assert_eq!(wire, unhex("0408000520776f726c64"));
        let chunk = decode_item(&wire[2..]).unwrap();
        assert_eq!((chunk.index, chunk.offset, chunk.data), (0, 5, &data[5..]));

        let wire = encode_custody(&[(0, CustodyStatus::Stored)]);
        assert_eq!(wire, unhex("0603010000"));
        assert_eq!(
            decode_custody(&wire[2..]).unwrap(),
            vec![(0, CustodyStatus::Stored)]
        );

        assert_eq!(encode_error(ERR_BAND_REFUSED, ""), unhex("0f020300"));
        assert_eq!(
            fingerprint(b"").to_vec(),
            unhex("e3b0c44298fc1c149afbf4c8996fb924")
        );
    }

    #[test]
    fn progress_roundtrip_and_version_gate() {
        let wire = encode_progress(&[(0, 300), (2, 0)]);
        assert_eq!(wire, unhex("08060200ac020200"));
        assert_eq!(decode_progress(&wire[2..]).unwrap(), vec![(0, 300), (2, 0)]);
        assert!(decode_progress(&wire[2..wire.len() - 1]).is_err());
        assert!(!is_known_type(PROGRESS, V0_1));
        assert!(is_known_type(PROGRESS, V0_2));
        assert_eq!(common_version(SUPPORTED_VERSIONS, &[V0_1]), Some(V0_1));
        assert_eq!(
            common_version(SUPPORTED_VERSIONS, &[V0_1, V0_2]),
            Some(V0_2)
        );
    }

    #[test]
    fn decoders_reject_truncation_and_trailing() {
        let offer = encode_offer(&[OfferEntry {
            fp: [7; 16],
            size: 10,
            band: 1,
            flags: 0,
        }]);
        let body = &offer[2..];
        for cut in 0..body.len() {
            assert!(decode_offer(&body[..cut]).is_err(), "cut {cut}");
        }
        let mut longer = body.to_vec();
        longer.push(0);
        assert_eq!(decode_offer(&longer), Err(WireError::Trailing));
        // a count larger than the body cannot drive an allocation
        assert_eq!(decode_offer(&unhex("ffffffff0f")), Err(WireError::Short));
        assert_eq!(decode_want(&unhex("ffffffff0f")), Err(WireError::Short));
        assert_eq!(decode_custody(&unhex("0100")), Err(WireError::Short));
        assert_eq!(
            decode_custody(&unhex("010003")),
            Err(WireError::BadStatus(3))
        );
    }

    #[tokio::test]
    async fn read_frame_limits_and_eof() {
        let mut ok: &[u8] = &unhex("0603010000");
        let (t, body) = read_frame(&mut ok).await.unwrap().unwrap();
        assert_eq!((t, body), (CUSTODY, unhex("010000")));
        assert!(read_frame(&mut ok).await.unwrap().is_none());

        // length prefix above MAX_BODY: rejected before allocation
        let mut huge = vec![ITEM];
        put_varint(&mut huge, (MAX_BODY as u64) + 1);
        let mut r: &[u8] = &huge;
        assert!(matches!(
            read_frame(&mut r).await,
            Err(ReadError::Wire(WireError::TooLarge(_)))
        ));

        // body cut short by the link: treated as link closed
        let mut cut: &[u8] = &unhex("06030100");
        assert!(read_frame(&mut cut).await.unwrap().is_none());
    }

    /// A header that claims a large body, then EOF, is the link closing.
    /// The body buffer grows with the bytes that arrived, not with the
    /// declared length: no MAX_BODY allocation for a header alone.
    #[tokio::test]
    async fn a_header_only_frame_then_eof_allocates_little() {
        let mut header = vec![ITEM];
        put_varint(&mut header, MAX_BODY as u64);
        let mut r: &[u8] = &header;
        assert!(read_frame(&mut r).await.unwrap().is_none());

        let mut none: &[u8] = &[];
        let partial = read_body(&mut none, MAX_BODY).await.unwrap().unwrap_err();
        assert!(partial.is_empty());
        assert!(partial.capacity() <= READ_CHUNK, "{}", partial.capacity());

        let some = [7u8; 100];
        let mut r: &[u8] = &some;
        let partial = read_body(&mut r, MAX_BODY).await.unwrap().unwrap_err();
        assert_eq!(partial, some.to_vec());
        assert!(
            partial.capacity() <= 2 * READ_CHUNK,
            "{}",
            partial.capacity()
        );

        // A whole body larger than one chunk still reads exactly.
        let big: Vec<u8> = (0..3 * READ_CHUNK + 5).map(|i| i as u8).collect();
        let mut r: &[u8] = &big;
        assert_eq!(read_body(&mut r, big.len()).await.unwrap().unwrap(), big);
        assert!(r.is_empty());
    }

    // --- round trips (issue #152) -------------------------------------------

    /// Read one framed message through [`read_frame`], the path that
    /// enforces [`MAX_BODY`], and check it used every byte of `wire`.
    fn read_one(wire: &[u8]) -> Result<(u8, Vec<u8>), ReadError> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let mut r = wire;
        let got = rt.block_on(read_frame(&mut r))?;
        assert!(r.is_empty(), "{} bytes left after the frame", r.len());
        Ok(got.expect("a whole frame"))
    }

    /// `read_frame` refuses `wire` because its body is over [`MAX_BODY`].
    fn assert_too_large(wire: &[u8]) {
        assert!(matches!(
            read_one(wire),
            Err(ReadError::Wire(WireError::TooLarge(n))) if n > MAX_BODY as u64
        ));
    }

    /// Encode, read the frame back, decode, and expect the same value.
    fn roundtrip<T, D>(wire: &[u8], ty: u8, decode: D, expect: &T)
    where
        T: PartialEq + fmt::Debug,
        D: Fn(&[u8]) -> Result<T, WireError>,
    {
        let (t, body) = read_one(wire).unwrap();
        assert_eq!(t, ty, "type {}", type_name(ty));
        assert_eq!(&decode(&body).unwrap(), expect);
    }

    #[test]
    fn varint_boundaries_roundtrip() {
        for (n, hex) in [
            (0u64, "00"),
            (127, "7f"),
            (128, "8001"),
            (u64::MAX, "ffffffffffffffffff01"),
        ] {
            let mut b = Vec::new();
            put_varint(&mut b, n);
            assert_eq!(b, unhex(hex), "encode {n}");
            let mut r = Reader::new(&b);
            assert_eq!(r.varint().unwrap(), n, "decode {n}");
            assert_eq!(r.finish(), Ok(()), "consumed {n}");
        }
    }

    #[test]
    fn hello_roundtrip() {
        let empty = Hello {
            versions: vec![],
            caps: vec![],
            station: String::new(),
            band: 0,
            sealing: false,
        };
        roundtrip(&empty.encode(), HELLO, Hello::decode, &empty);

        let full = Hello {
            versions: vec![V0_1, V0_2],
            caps: vec![0, 127, 128, u64::MAX],
            station: "N1-Ø-station".into(),
            band: 3,
            sealing: true,
        };
        roundtrip(&full.encode(), HELLO, Hello::decode, &full);

        // the version count is one byte: 255 is the most a HELLO can carry.
        // 256+ is cut to the first 255 (#257, `hello_over_255_versions_*`).
        let max = Hello {
            versions: (0..=254u8)
                .map(|i| Version {
                    major: i,
                    minor: 255 - i,
                })
                .collect(),
            caps: vec![u64::MAX; 1000],
            station: "S".repeat(4096),
            band: 2,
            sealing: false,
        };
        assert_eq!(max.versions.len(), 255);
        roundtrip(&max.encode(), HELLO, Hello::decode, &max);
    }

    /// #257: a HELLO listing more than 255 versions is encoded with the
    /// first 255 and a matching count, so the peer reads exactly those and
    /// the rest of the HELLO as sent. Before the fix the count wrapped (256
    /// became 0) and the version bytes were read as caps and station.
    #[test]
    fn hello_over_255_versions_is_cut_to_the_first_255() {
        let versions: Vec<Version> = (0..=255u8)
            .chain(0..=43u8)
            .map(|i| Version {
                major: i,
                minor: i.wrapping_mul(7),
            })
            .collect();
        assert_eq!(versions.len(), 300);
        let over = Hello {
            versions: versions.clone(),
            caps: vec![1, u64::MAX],
            station: "N1".into(),
            band: 2,
            sealing: true,
        };
        let cut = Hello {
            versions: versions[..MAX_HELLO_VERSIONS].to_vec(),
            ..over.clone()
        };
        assert_eq!(over.body(), cut.body());
        roundtrip(&over.encode(), HELLO, Hello::decode, &cut);
        // Nothing is left after `sealing`, so a 0.3 reader sees no stray
        // extension either.
        assert_eq!(HelloAuth::decode(&over.body()), Ok(None));
        // At exactly 256 the count used to be written as 0.
        let at_256 = Hello {
            versions: versions[..256].to_vec(),
            ..over.clone()
        };
        assert_eq!(at_256.body()[MAGIC.len()], 255);
        assert_eq!(Hello::decode(&at_256.body()).unwrap(), cut);
    }

    #[test]
    fn offer_roundtrip() {
        roundtrip(&encode_offer(&[]), OFFER, decode_offer, &vec![]);

        let some: Vec<OfferEntry> = (0..4u8)
            .map(|band| OfferEntry {
                fp: [band; 16],
                size: [0, 127, 128, u64::MAX][usize::from(band)],
                band,
                flags: if band % 2 == 0 { 0 } else { FLAG_SEALED },
            })
            .collect();
        roundtrip(&encode_offer(&some), OFFER, decode_offer, &some);

        // the most entries that fit in MAX_BODY: 16 fp + 1 size + band + flags
        let n = (MAX_BODY - 3) / 19;
        let max: Vec<OfferEntry> = (0..n)
            .map(|i| OfferEntry {
                fp: [(i % 251) as u8; 16],
                size: (i % 128) as u64,
                band: (i % 4) as u8,
                flags: (i % 2) as u8,
            })
            .collect();
        let wire = encode_offer(&max);
        roundtrip(&wire, OFFER, decode_offer, &max);
        let mut one_more = max.clone();
        one_more.push(max[0].clone());
        assert_too_large(&encode_offer(&one_more));
    }

    #[test]
    fn want_roundtrip() {
        roundtrip(&encode_want(&[]), WANT, decode_want, &vec![]);

        let some = vec![
            WantEntry {
                index: 0,
                ranges: vec![],
            },
            WantEntry {
                index: u64::MAX,
                ranges: vec![
                    Range {
                        start: 0,
                        length: 0,
                    },
                    Range {
                        start: 128,
                        length: 127,
                    },
                    Range {
                        start: u64::MAX,
                        length: u64::MAX,
                    },
                ],
            },
        ];
        roundtrip(&encode_want(&some), WANT, decode_want, &some);

        // many items, each with no ranges (2 bytes per entry)
        let many: Vec<WantEntry> = (0..(MAX_BODY - 3) / 2)
            .map(|i| WantEntry {
                index: (i % 128) as u64,
                ranges: vec![],
            })
            .collect();
        roundtrip(&encode_want(&many), WANT, decode_want, &many);
        let mut many = many;
        many.push(many[0].clone());
        assert_too_large(&encode_want(&many));

        // one item with as many one-byte ranges as fit:
        // count 3 + index 1 + range count 3, then 2 bytes per range
        let ranges: Vec<Range> = (0..(MAX_BODY - 5) / 2)
            .map(|i| Range {
                start: (i % 128) as u64,
                length: 0,
            })
            .collect();
        let mut wide = vec![WantEntry { index: 1, ranges }];
        roundtrip(&encode_want(&wide), WANT, decode_want, &wide);
        let first = wide[0].ranges[0];
        wide[0].ranges.push(first);
        assert_too_large(&encode_want(&wide));
    }

    #[test]
    fn item_roundtrip() {
        let decode = |b: &[u8]| decode_item(b).map(|c| (c.index, c.offset, c.data.to_vec()));
        roundtrip(&encode_item(0, 0, &[]), ITEM, decode, &(0, 0, vec![]));

        let chunk: Vec<u8> = (0..ITEM_CHUNK).map(|i| i as u8).collect();
        roundtrip(
            &encode_item(u64::MAX, u64::MAX, &chunk),
            ITEM,
            decode,
            &(u64::MAX, u64::MAX, chunk.clone()),
        );

        // data that fills the rest of a MAX_BODY body
        // index 127 is one byte and offset 128 two, so data is MAX_BODY - 3
        let big = vec![0xa5u8; MAX_BODY - 3];
        let wire = encode_item(127, 128, &big);
        assert_eq!(read_one(&wire).unwrap().1.len(), MAX_BODY);
        roundtrip(&wire, ITEM, decode, &(127, 128, big));
        assert_too_large(&encode_item(127, 128, &[0xa5u8; MAX_BODY - 2]));
    }

    #[test]
    fn end_and_bye_roundtrip() {
        for ty in [END, BYE] {
            let wire = encode_empty(ty);
            assert_eq!(wire, vec![ty, 0]);
            assert_eq!(read_one(&wire).unwrap(), (ty, vec![]));
            assert!(is_known_type(ty, V0_1));
            assert!(is_known_type(ty, V0_2));
        }
    }

    #[test]
    fn custody_roundtrip() {
        roundtrip(&encode_custody(&[]), CUSTODY, decode_custody, &vec![]);

        let some = vec![
            (0, CustodyStatus::Stored),
            (128, CustodyStatus::Mismatch),
            (u64::MAX, CustodyStatus::Refused),
        ];
        roundtrip(&encode_custody(&some), CUSTODY, decode_custody, &some);

        let statuses = [
            CustodyStatus::Stored,
            CustodyStatus::Mismatch,
            CustodyStatus::Refused,
        ];
        let max: Vec<(u64, CustodyStatus)> = (0..(MAX_BODY - 3) / 2)
            .map(|i| ((i % 128) as u64, statuses[i % 3]))
            .collect();
        roundtrip(&encode_custody(&max), CUSTODY, decode_custody, &max);
        let mut max = max;
        max.push(max[0]);
        assert_too_large(&encode_custody(&max));
    }

    #[test]
    fn progress_roundtrip() {
        roundtrip(&encode_progress(&[]), PROGRESS, decode_progress, &vec![]);

        let some = vec![(0, 0), (127, 128), (u64::MAX, u64::MAX)];
        roundtrip(&encode_progress(&some), PROGRESS, decode_progress, &some);

        let max: Vec<(u64, u64)> = (0..(MAX_BODY - 3) / 2)
            .map(|i| ((i % 128) as u64, (i % 127) as u64))
            .collect();
        roundtrip(&encode_progress(&max), PROGRESS, decode_progress, &max);
        let mut max = max;
        max.push(max[0]);
        assert_too_large(&encode_progress(&max));
    }

    #[test]
    fn error_roundtrip() {
        for code in [
            0,
            ERR_NO_COMMON_VERSION,
            ERR_SEALING_MISMATCH,
            ERR_BAND_REFUSED,
            ERR_MALFORMED,
            u8::MAX,
        ] {
            roundtrip(
                &encode_error(code, ""),
                ERROR,
                decode_error,
                &(code, String::new()),
            );
            roundtrip(
                &encode_error(code, "no common version: 0.1 vs 1.0 ✓"),
                ERROR,
                decode_error,
                &(code, "no common version: 0.1 vs 1.0 ✓".to_string()),
            );
        }
        let long = "r".repeat(MAX_BODY - 4);
        roundtrip(
            &encode_error(ERR_MALFORMED, &long),
            ERROR,
            decode_error,
            &(ERR_MALFORMED, long.clone()),
        );
        assert_too_large(&encode_error(ERR_MALFORMED, &format!("{long}r")));

        // by design a reason that is not UTF-8 decodes as empty, so the
        // code still gets through (and a round trip cannot see the damage)
        let mut bad = vec![ERR_MALFORMED];
        put_varint(&mut bad, 2);
        bad.extend_from_slice(&[0xff, 0xfe]);
        assert_eq!(decode_error(&bad), Ok((ERR_MALFORMED, String::new())));
    }

    #[test]
    fn every_type_is_named_and_known() {
        for ty in [HELLO, OFFER, WANT, ITEM, END, CUSTODY, BYE, PROGRESS, ERROR] {
            assert_ne!(type_name(ty), "unknown");
            assert!(is_known_type(ty, V0_2));
        }
    }
}
