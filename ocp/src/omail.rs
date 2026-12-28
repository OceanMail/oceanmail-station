// SPDX-License-Identifier: AGPL-3.0-only
//! OMail object 0.1.0, kind `mail`: deterministic CBOR encode and a strict
//! decode (station #656, slice 1 of #210; gate OCP-13).
//!
//! The format is the PROPOSED [OMail object spec] with the Commodore's
//! rulings on OceanMail/oceanmail-project#163 (R3, R4, R7, R8). It is lab
//! code: the spec is not accepted yet, and this may change or go without
//! migration before 1.0.
//!
//! ```text
//! object = [ version, kind, outer, inner ]        ; a CBOR array of 4
//! version = [ 0, 1 ]                              ; MAJOR, MINOR
//! kind    = "mail"
//! outer   = { "band": 0 / 2, "class": "emergency" / "ordinary",
//!             "dest": grid-name }
//! inner   = { "msg_id": [ grid-name, bytes .size 16 ],
//!             "created": uint,                    ; Unix seconds, coarse
//!             "from": address, "to": address, "cc": [ * address ],
//!             "components": [ * { "id": uint, "media_type": text,
//!                                 "size": uint } ],
//!             "body": bytes, "compression": "xz",
//!             ? "rfc_message_id": text }
//! address = [ 0, "mailbox@station" ]               ; Grid
//!         / [ 1, "mailbox@domain" ]                ; Internet
//! ```
//!
//! - **Deterministic CBOR** (RFC 8949 §4.2.1, ADR-022 §5): definite lengths
//!   only, every length and integer in its shortest form, and map keys sorted
//!   by their encoded bytes. The same object always encodes to the same bytes,
//!   so it always has the same OCP fingerprint.
//! - **Strict decode.** Anything `encode` would not write is refused with a
//!   named [`OmailError`]: an unknown MAJOR.MINOR or kind, a duplicate,
//!   unsorted, unknown or missing key, a non-shortest length, an indefinite
//!   length, a tag, a float, trailing bytes. So every object `decode` accepts
//!   encodes back to exactly the bytes it was read from.
//! - **No Bcc in the shared inner map** (spec §5, D4 (4), R4). A `bcc` key is
//!   refused by name. Bcc recipients travel in a separate Wharf-only object.
//! - **`created` is inner** (OPEN-5): the clear outer map carries only `band`,
//!   `class` and `dest`.
//! - **The body** is the RFC 5322 message (R7), xz-compressed as stage C items
//!   are (OPEN-8). [`MailInner::message`] decompresses it under
//!   [`MAX_MAIL_BYTES`]; more is an error, never a truncation.
//! - **Object-level cap** (#792 review N1): a `mail` object over
//!   [`MAX_MAIL_OBJECT_BYTES`] is refused before anything is read, and
//!   `encode` never writes one. The OCP item limit (a Station setting,
//!   station #110; spec §8) still applies first in the OCP layer. Inside the
//!   cap, `decode` allocates only for what it has read: a declared length or
//!   count is checked against the bytes left before anything is taken or
//!   reserved.
//! - **Band 2 is always sealed** (spec §2, ADR-009, S1). [`encode`] and
//!   [`decode`] handle the plain form, Band 0 (Emergency) only; an Ordinary
//!   object is refused with [`OmailError::MustBeSealed`]. Sealing and opening
//!   the Band 2 inner (ADR-022) is [`crate::seal`] (station #657); the map
//!   inside the seal is the same inner map as here.
//! - **Band 0 is not signed yet.** The spec signs unsealed objects too
//!   (§3); that is left to a later slice and needs its own layout.
//!
//! [OMail object spec]: https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/omail-object.md

use crate::mail_item::{addr_ok, xz_compress, xz_decompress, XzError};
pub use crate::mail_item::{MAX_MAIL_BYTES, XZ_DECODER_MEMLIMIT};
use std::fmt;

/// Format MAJOR (spec §9). A receiver refuses any other MAJOR.MINOR.
pub const FORMAT_MAJOR: u64 = 0;
/// Format MINOR (spec §9).
pub const FORMAT_MINOR: u64 = 1;

/// Format-level cap on a whole `notice` object (OPEN-13, R3). Control
/// traffic stays microtraffic: a manifest names one message, its sizes and
/// the recipients on one Station. `decode` refuses a larger one before
/// reading it; the kind itself is not decoded yet.
pub const MAX_NOTICE_BYTES: usize = 4 * 1024;
/// Format-level cap on a whole `receipt` object (OPEN-13, R3): one
/// `msg_id`, one fingerprint, a status, an issuer, a time and a signature.
pub const MAX_RECEIPT_BYTES: usize = 1024;
/// Format-level cap on a whole `mail` object, sealed or not (#792 review
/// N1): the largest body [`MailInner::set_message`] takes
/// ([`MAX_MAIL_BYTES`]) once xz-compressed, which can be slightly larger
/// than its input, plus 1 MiB for the envelope, components and seal.
pub const MAX_MAIL_OBJECT_BYTES: usize = MAX_MAIL_BYTES + 1024 * 1024;

/// Longest Grid name (`dest`, a `msg_id` origin): a DNS name.
pub const MAX_GRID_NAME: usize = 253;
/// Longest media type in a component.
pub const MAX_MEDIA_TYPE: usize = 255;
/// Longest copied RFC Message-ID (RFC 5322 caps a line at 998 bytes).
pub const MAX_RFC_MESSAGE_ID: usize = 998;

/// Object kinds the format names (spec §2). `decline` is a receipt status,
/// not a kind (OPEN-1, R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One message: envelope, components and body.
    Mail,
    /// The manifest of D2. Not decoded yet.
    Notice,
    /// Delivery evidence (spec §6). Not decoded yet.
    Receipt,
}

impl Kind {
    /// The name on the wire.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Mail => "mail",
            Kind::Notice => "notice",
            Kind::Receipt => "receipt",
        }
    }

    fn from_name(s: &str) -> Option<Kind> {
        [Kind::Mail, Kind::Notice, Kind::Receipt]
            .into_iter()
            .find(|k| k.name() == s)
    }
}

/// Transport class (spec §4). OceanMail 0.2 has Emergency and Ordinary only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// Band 0, public under ADR-009.
    Emergency,
    /// Band 2, personal.
    Ordinary,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Emergency => "emergency",
            Class::Ordinary => "ordinary",
        }
    }

    /// The band a `mail` object of this class travels in (spec §2).
    pub fn band(self) -> u8 {
        match self {
            Class::Emergency => 0,
            Class::Ordinary => 2,
        }
    }
}

/// The clear outer map (spec §4). `band` is always [`Class::band`] of
/// `class`, so it is not a separate field here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outer {
    /// Emergency (Band 0) or Ordinary (Band 2).
    pub class: Class,
    /// Where the object is headed: the Wharf or one Station's Grid name.
    pub dest: String,
}

/// OceanMail logical message ID (OPEN-7, R3): the origin Station's Grid
/// name and 128 random bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MsgId {
    /// The origin Station's Grid name.
    pub station: String,
    /// 128 random bits.
    pub random: [u8; 16],
}

/// An envelope address (spec §5), tagged Grid or Internet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    /// `<mailbox>@<station>`.
    Grid(String),
    /// Any other RFC 5321 mailbox; crosses only at the Wharf.
    Internet(String),
}

/// One body or attachment component (spec §5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Component {
    /// Component id, unique in the object.
    pub id: u64,
    /// Media type, such as `text/plain`.
    pub media_type: String,
    /// Size in bytes before compression.
    pub size: u64,
}

/// Body compression (OPEN-8, R3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compression {
    /// One xz stream, as stage C (`OCEANMAIL-MAIL 2`) writes it.
    Xz,
}

/// The inner map of a `mail` object (spec §5), unsealed. No `bcc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailInner {
    /// Logical message ID, stable across retries and routes.
    pub msg_id: MsgId,
    /// Creation time, Unix seconds (OPEN-5: inside, never in the clear).
    pub created: u64,
    /// Envelope sender.
    pub from: Address,
    /// The one `To` envelope recipient (D1).
    pub to: Address,
    /// The `Cc` envelope recipients.
    pub cc: Vec<Address>,
    /// Body and attachment components.
    pub components: Vec<Component>,
    /// The RFC 5322 message, compressed with `compression`.
    pub body: Vec<u8>,
    /// How `body` is compressed.
    pub compression: Compression,
    /// Copy of the RFC Message-ID, for correlation only.
    pub rfc_message_id: Option<String>,
}

impl MailInner {
    /// The RFC 5322 message, decompressed into at most `cap` bytes. Over
    /// `cap` is [`OmailError::BodyTooLarge`], never a truncated message.
    pub fn message_upto(&self, cap: usize) -> Result<Vec<u8>, OmailError> {
        match self.compression {
            Compression::Xz => xz_decompress(&self.body, cap).map_err(|e| match e {
                XzError::TooLarge(cap) => OmailError::BodyTooLarge(cap),
                XzError::Bad(e) => OmailError::BadBody(e),
                XzError::NoMemory => OmailError::NoMemory,
            }),
        }
    }

    /// The RFC 5322 message, decompressed under [`MAX_MAIL_BYTES`].
    pub fn message(&self) -> Result<Vec<u8>, OmailError> {
        self.message_upto(MAX_MAIL_BYTES)
    }

    /// Compress `message` into `body` with xz, as stage C does.
    pub fn set_message(&mut self, message: &[u8]) -> Result<(), OmailError> {
        if message.len() > MAX_MAIL_BYTES {
            return Err(OmailError::BodyTooLarge(MAX_MAIL_BYTES));
        }
        self.body = xz_compress(message).map_err(OmailError::BadBody)?;
        self.compression = Compression::Xz;
        Ok(())
    }
}

/// An OMail object of kind `mail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailObject {
    /// The clear outer map.
    pub outer: Outer,
    /// The inner map. On the wire it is plain for Band 0 and sealed for
    /// Band 2 ([`crate::seal`]).
    pub inner: MailInner,
}

/// Why an OMail object was refused. Each refusal is named; none panics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OmailError {
    /// The bytes end inside an item.
    Truncated,
    /// Bytes after the object.
    TrailingBytes(usize),
    /// A length or integer not in its shortest form.
    NonShortest,
    /// An indefinite-length string, array or map.
    Indefinite,
    /// A CBOR type this format never writes (tags, floats, simple values,
    /// negative integers), or the wrong type where a field has one.
    WrongType {
        /// Which field or position.
        at: &'static str,
        /// What was expected there.
        expected: &'static str,
    },
    /// A text string that is not UTF-8.
    NotUtf8(&'static str),
    /// An array of the wrong length.
    WrongLength {
        /// Which field or position.
        at: &'static str,
        /// The length it must have.
        expected: usize,
        /// The length it had.
        got: u64,
    },
    /// A key repeated in a map, or keys not in canonical order.
    KeyOrder {
        /// Which map.
        map: &'static str,
        /// The key out of place.
        key: String,
    },
    /// A key this format does not define.
    UnknownKey {
        /// Which map.
        map: &'static str,
        /// The key.
        key: String,
    },
    /// A required key is missing.
    MissingKey {
        /// Which map.
        map: &'static str,
        /// The key.
        key: &'static str,
    },
    /// `bcc` in the shared inner map (spec §5, D4 (4)).
    BccInSharedInner,
    /// A MAJOR.MINOR other than 0.1 (spec §9).
    UnknownVersion {
        /// The MAJOR read.
        major: u64,
        /// The MINOR read.
        minor: u64,
    },
    /// A kind the format does not name.
    UnknownKind(String),
    /// A kind the format names but this code does not decode yet.
    KindNotSupported(Kind),
    /// An object over its kind's format-level cap (OPEN-13; for `mail`,
    /// [`MAX_MAIL_OBJECT_BYTES`]).
    ObjectTooLarge {
        /// The kind.
        kind: Kind,
        /// The cap in bytes.
        cap: usize,
    },
    /// A value of the right type that the format does not allow.
    BadValue {
        /// Which field.
        field: &'static str,
        /// Why.
        why: String,
    },
    /// The body decompresses to more than the cap.
    BodyTooLarge(usize),
    /// The body is not one valid compressed stream.
    BadBody(String),
    /// Out of memory decompressing the body: says nothing about the object.
    NoMemory,
    /// A Band 2 (Ordinary) object given to the plain [`encode`] or
    /// [`decode`]: Band 2 is always sealed (ADR-009, S1), so it goes through
    /// [`crate::seal::seal`] and [`crate::seal::open`].
    MustBeSealed,
    /// A Band 0 (Emergency) object given to [`crate::seal`]: Band 0 is
    /// public under ADR-009 and never sealed.
    MustNotBeSealed,
}

impl fmt::Display for OmailError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use OmailError::*;
        match self {
            Truncated => write!(f, "truncated object"),
            TrailingBytes(n) => write!(f, "{n} byte(s) after the object"),
            NonShortest => write!(f, "a length or integer not in its shortest form"),
            Indefinite => write!(f, "an indefinite length"),
            WrongType { at, expected } => write!(f, "{at}: expected {expected}"),
            NotUtf8(at) => write!(f, "{at}: text is not UTF-8"),
            WrongLength { at, expected, got } => {
                write!(f, "{at}: expected {expected} element(s), got {got}")
            }
            KeyOrder { map, key } => write!(f, "{map}: key {key:?} repeated or out of order"),
            UnknownKey { map, key } => write!(f, "{map}: unknown key {key:?}"),
            MissingKey { map, key } => write!(f, "{map}: missing key {key:?}"),
            BccInSharedInner => write!(f, "inner: bcc is never in the shared inner map"),
            UnknownVersion { major, minor } => {
                write!(f, "unknown format version {major}.{minor}")
            }
            UnknownKind(k) => write!(f, "unknown kind {k:?}"),
            KindNotSupported(k) => write!(f, "kind {:?} is not decoded yet", k.name()),
            ObjectTooLarge { kind, cap } => {
                write!(f, "a {} object over {cap} bytes", kind.name())
            }
            BadValue { field, why } => write!(f, "{field}: {why}"),
            BodyTooLarge(cap) => write!(f, "body over {cap} bytes decompressed"),
            BadBody(e) => write!(f, "bad body ({e})"),
            NoMemory => write!(f, "out of memory decompressing the body"),
            MustBeSealed => write!(f, "a Band 2 (ordinary) mail object is always sealed"),
            MustNotBeSealed => write!(f, "a Band 0 (emergency) mail object is never sealed"),
        }
    }
}

impl std::error::Error for OmailError {}

// ---------------------------------------------------------------------------
// Deterministic CBOR, the subset this format uses: unsigned integers (major
// type 0), byte strings (2), text strings (3), arrays (4) and maps (5).

pub(crate) const UINT: u8 = 0;
pub(crate) const BYTES: u8 = 2;
pub(crate) const TEXT: u8 = 3;
pub(crate) const ARRAY: u8 = 4;
pub(crate) const MAP: u8 = 5;

pub(crate) fn head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    if n < 24 {
        out.push(m | n as u8);
    } else if n <= u8::MAX as u64 {
        out.extend_from_slice(&[m | 24, n as u8]);
    } else if n <= u16::MAX as u64 {
        out.push(m | 25);
        out.extend_from_slice(&(n as u16).to_be_bytes());
    } else if n <= u32::MAX as u64 {
        out.push(m | 26);
        out.extend_from_slice(&(n as u32).to_be_bytes());
    } else {
        out.push(m | 27);
        out.extend_from_slice(&n.to_be_bytes());
    }
}

pub(crate) fn uint(out: &mut Vec<u8>, n: u64) {
    head(out, UINT, n);
}

pub(crate) fn bytes(out: &mut Vec<u8>, b: &[u8]) {
    head(out, BYTES, b.len() as u64);
    out.extend_from_slice(b);
}

pub(crate) fn text(out: &mut Vec<u8>, s: &str) {
    head(out, TEXT, s.len() as u64);
    out.extend_from_slice(s.as_bytes());
}

/// A map from `(key, encoded value)` pairs, keys sorted by their encoded
/// bytes (RFC 8949 §4.2.1).
pub(crate) fn map(out: &mut Vec<u8>, entries: Vec<(&str, Vec<u8>)>) {
    let mut entries: Vec<(Vec<u8>, Vec<u8>)> = entries
        .into_iter()
        .map(|(k, v)| {
            let mut key = Vec::new();
            text(&mut key, k);
            (key, v)
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    head(out, MAP, entries.len() as u64);
    for (k, v) in entries {
        out.extend_from_slice(&k);
        out.extend_from_slice(&v);
    }
}

pub(crate) fn enc(f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut v = Vec::new();
    f(&mut v);
    v
}

fn address(out: &mut Vec<u8>, a: &Address) {
    head(out, ARRAY, 2);
    let (tag, s) = match a {
        Address::Grid(s) => (0, s),
        Address::Internet(s) => (1, s),
    };
    uint(out, tag);
    text(out, s);
}

/// Encode `obj` as deterministic CBOR. The same object always gives the same
/// bytes. Refuses an object `decode` would refuse (a bad address, Grid name
/// or media type, Band 2, over [`MAX_MAIL_OBJECT_BYTES`]), so nothing it
/// writes fails to read back. A Band 2 object is sealed with
/// [`crate::seal::seal`] instead.
pub fn encode(obj: &MailObject) -> Result<Vec<u8>, OmailError> {
    if obj.outer.class == Class::Ordinary {
        return Err(OmailError::MustBeSealed);
    }
    check(obj)?;
    let mut out = Vec::new();
    head(&mut out, ARRAY, 4);
    out.extend_from_slice(&encode_header(&obj.outer));
    out.extend_from_slice(&encode_inner(&obj.inner));
    cap_mail(out.len())?;
    Ok(out)
}

/// The object's first three elements, `version`, `kind` and `outer`, as
/// they follow the 4-element array head. [`crate::seal`] binds these bytes
/// into the payload, the wraps and the signature.
pub(crate) fn encode_header(o: &Outer) -> Vec<u8> {
    let mut out = Vec::new();
    head(&mut out, ARRAY, 2);
    uint(&mut out, FORMAT_MAJOR);
    uint(&mut out, FORMAT_MINOR);
    text(&mut out, Kind::Mail.name());
    map(
        &mut out,
        vec![
            ("band", enc(|v| uint(v, o.class.band().into()))),
            ("class", enc(|v| text(v, o.class.name()))),
            ("dest", enc(|v| text(v, &o.dest))),
        ],
    );
    out
}

/// The inner map: the whole inner of a Band 0 object, and the plaintext
/// inside the seal of a Band 2 one.
pub(crate) fn encode_inner(i: &MailInner) -> Vec<u8> {
    let mut out = Vec::new();
    let mut inner = vec![
        (
            "msg_id",
            enc(|v| {
                head(v, ARRAY, 2);
                text(v, &i.msg_id.station);
                bytes(v, &i.msg_id.random);
            }),
        ),
        ("created", enc(|v| uint(v, i.created))),
        ("from", enc(|v| address(v, &i.from))),
        ("to", enc(|v| address(v, &i.to))),
        (
            "cc",
            enc(|v| {
                head(v, ARRAY, i.cc.len() as u64);
                for a in &i.cc {
                    address(v, a);
                }
            }),
        ),
        (
            "components",
            enc(|v| {
                head(v, ARRAY, i.components.len() as u64);
                for c in &i.components {
                    map(
                        v,
                        vec![
                            ("id", enc(|w| uint(w, c.id))),
                            ("media_type", enc(|w| text(w, &c.media_type))),
                            ("size", enc(|w| uint(w, c.size))),
                        ],
                    );
                }
            }),
        ),
        ("body", enc(|v| bytes(v, &i.body))),
        (
            "compression",
            enc(|v| {
                text(
                    v,
                    match i.compression {
                        Compression::Xz => "xz",
                    },
                )
            }),
        ),
    ];
    if let Some(id) = &i.rfc_message_id {
        inner.push(("rfc_message_id", enc(|v| text(v, id))));
    }
    map(&mut out, inner);
    out
}

/// [`OmailError::ObjectTooLarge`] for a `mail` object over
/// [`MAX_MAIL_OBJECT_BYTES`].
pub(crate) fn cap_mail(len: usize) -> Result<(), OmailError> {
    if len > MAX_MAIL_OBJECT_BYTES {
        return Err(OmailError::ObjectTooLarge {
            kind: Kind::Mail,
            cap: MAX_MAIL_OBJECT_BYTES,
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Strict decode.

pub(crate) struct Reader<'a> {
    pub(crate) buf: &'a [u8],
    pub(crate) pos: usize,
}

impl<'a> Reader<'a> {
    pub(crate) fn left(&self) -> usize {
        self.buf.len() - self.pos
    }

    pub(crate) fn take(&mut self, n: usize) -> Result<&'a [u8], OmailError> {
        if n > self.left() {
            return Err(OmailError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// One item head: its major type and argument, which must be in its
    /// shortest form and definite.
    pub(crate) fn head(&mut self) -> Result<(u8, u64), OmailError> {
        let b = self.take(1)?[0];
        let (major, info) = (b >> 5, b & 0x1f);
        if major >= 6 {
            // Tags, floats and simple values: never written by this format.
            return Err(OmailError::WrongType {
                at: "item",
                expected: "no tag, float or simple value",
            });
        }
        let n = match info {
            0..=23 => info as u64,
            24 => {
                let n = self.take(1)?[0] as u64;
                if n < 24 {
                    return Err(OmailError::NonShortest);
                }
                n
            }
            25 => {
                let n = u16::from_be_bytes(self.take(2)?.try_into().unwrap()) as u64;
                if n <= u8::MAX as u64 {
                    return Err(OmailError::NonShortest);
                }
                n
            }
            26 => {
                let n = u32::from_be_bytes(self.take(4)?.try_into().unwrap()) as u64;
                if n <= u16::MAX as u64 {
                    return Err(OmailError::NonShortest);
                }
                n
            }
            27 => {
                let n = u64::from_be_bytes(self.take(8)?.try_into().unwrap());
                if n <= u32::MAX as u64 {
                    return Err(OmailError::NonShortest);
                }
                n
            }
            31 if (2..=5).contains(&major) => return Err(OmailError::Indefinite),
            _ => {
                return Err(OmailError::WrongType {
                    at: "item",
                    expected: "a definite CBOR head",
                })
            }
        };
        Ok((major, n))
    }

    pub(crate) fn expect(
        &mut self,
        want: u8,
        at: &'static str,
        what: &'static str,
    ) -> Result<u64, OmailError> {
        let (major, n) = self.head()?;
        if major != want {
            return Err(OmailError::WrongType { at, expected: what });
        }
        Ok(n)
    }

    pub(crate) fn uint(&mut self, at: &'static str) -> Result<u64, OmailError> {
        self.expect(UINT, at, "an unsigned integer")
    }

    pub(crate) fn len(&mut self, n: u64) -> Result<usize, OmailError> {
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.left())
            .ok_or(OmailError::Truncated)
    }

    pub(crate) fn bytes(&mut self, at: &'static str) -> Result<&'a [u8], OmailError> {
        let n = self.expect(BYTES, at, "a byte string")?;
        let n = self.len(n)?;
        self.take(n)
    }

    pub(crate) fn text(&mut self, at: &'static str) -> Result<&'a str, OmailError> {
        let n = self.expect(TEXT, at, "a text string")?;
        let n = self.len(n)?;
        std::str::from_utf8(self.take(n)?).map_err(|_| OmailError::NotUtf8(at))
    }

    /// An array head whose elements each take at least `min` bytes: a count
    /// the bytes left can't hold is `Truncated` at once. The caller grows
    /// its vector as elements arrive and never reserves from the count
    /// (Boomer's B1 on #792): a declared count is only a claim.
    pub(crate) fn array(&mut self, at: &'static str, min: usize) -> Result<usize, OmailError> {
        let n = self.expect(ARRAY, at, "an array")?;
        usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.left() / min)
            .ok_or(OmailError::Truncated)
    }

    pub(crate) fn array_of(&mut self, at: &'static str, want: usize) -> Result<(), OmailError> {
        let (major, n) = self.head()?;
        if major != ARRAY {
            return Err(OmailError::WrongType {
                at,
                expected: "an array",
            });
        }
        if n != want as u64 {
            return Err(OmailError::WrongLength {
                at,
                expected: want,
                got: n,
            });
        }
        Ok(())
    }

    /// A map whose keys are text, read one key at a time: each must sort
    /// strictly after the last (no repeats), and be one of `allowed`.
    pub(crate) fn map(&mut self, at: &'static str) -> Result<MapReader<'a>, OmailError> {
        let n = self.expect(MAP, at, "a map")?;
        // Every entry takes at least two bytes.
        let n = usize::try_from(n)
            .ok()
            .filter(|&n| n <= self.left() / 2)
            .ok_or(OmailError::Truncated)?;
        Ok(MapReader {
            map: at,
            left: n,
            last: None,
        })
    }
}

pub(crate) struct MapReader<'a> {
    map: &'static str,
    left: usize,
    last: Option<&'a [u8]>,
}

impl<'a> MapReader<'a> {
    /// The next key, or `None` after the last entry.
    pub(crate) fn key(&mut self, r: &mut Reader<'a>) -> Result<Option<&'a str>, OmailError> {
        if self.left == 0 {
            return Ok(None);
        }
        self.left -= 1;
        let start = r.pos;
        let k = r.text(self.map)?;
        let encoded = &r.buf[start..r.pos];
        if self.last.is_some_and(|l| l >= encoded) {
            return Err(OmailError::KeyOrder {
                map: self.map,
                key: k.to_string(),
            });
        }
        self.last = Some(encoded);
        Ok(Some(k))
    }
}

pub(crate) fn bad(field: &'static str, why: impl Into<String>) -> OmailError {
    OmailError::BadValue {
        field,
        why: why.into(),
    }
}

/// A Grid name: a DNS-style name, ASCII letters, digits, `.` and `-`.
pub fn grid_name_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_GRID_NAME
        && !s.starts_with(['.', '-'])
        && !s.ends_with(['.', '-'])
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
}

fn address_check(field: &'static str, a: &Address) -> Result<(), OmailError> {
    let (s, grid) = match a {
        Address::Grid(s) => (s, true),
        Address::Internet(s) => (s, false),
    };
    let Some((_, domain)) = s.split_once('@') else {
        return Err(bad(field, "an address needs a mailbox and an @"));
    };
    if !addr_ok(s) {
        return Err(bad(field, format!("{s:?} is not a mailbox address")));
    }
    if grid && !grid_name_ok(domain) {
        return Err(bad(field, format!("{domain:?} is not a Grid name")));
    }
    Ok(())
}

pub(crate) fn check(obj: &MailObject) -> Result<(), OmailError> {
    let (o, i) = (&obj.outer, &obj.inner);
    if !grid_name_ok(&o.dest) {
        return Err(bad("dest", format!("{:?} is not a Grid name", o.dest)));
    }
    if !grid_name_ok(&i.msg_id.station) {
        return Err(bad(
            "msg_id",
            format!("{:?} is not a Grid name", i.msg_id.station),
        ));
    }
    address_check("from", &i.from)?;
    address_check("to", &i.to)?;
    for a in &i.cc {
        address_check("cc", a)?;
    }
    let mut ids: Vec<u64> = i.components.iter().map(|c| c.id).collect();
    ids.sort_unstable();
    if ids.windows(2).any(|w| w[0] == w[1]) {
        return Err(bad("components", "component ids repeat"));
    }
    for c in &i.components {
        let t = &c.media_type;
        if t.is_empty()
            || t.len() > MAX_MEDIA_TYPE
            || !t.contains('/')
            || !t.chars().all(|c| c.is_ascii_graphic())
        {
            return Err(bad("components", format!("{t:?} is not a media type")));
        }
    }
    if let Some(id) = &i.rfc_message_id {
        if id.is_empty()
            || id.len() > MAX_RFC_MESSAGE_ID
            || !id.chars().all(|c| c.is_ascii_graphic())
        {
            return Err(bad("rfc_message_id", "not a Message-ID"));
        }
    }
    Ok(())
}

fn read_address(r: &mut Reader<'_>, at: &'static str) -> Result<Address, OmailError> {
    r.array_of(at, 2)?;
    let tag = r.uint(at)?;
    let s = r.text(at)?.to_string();
    match tag {
        0 => Ok(Address::Grid(s)),
        1 => Ok(Address::Internet(s)),
        t => Err(bad(at, format!("unknown address tag {t}"))),
    }
}

pub(crate) fn need<T>(v: Option<T>, map: &'static str, key: &'static str) -> Result<T, OmailError> {
    v.ok_or(OmailError::MissingKey { map, key })
}

pub(crate) fn read_outer(r: &mut Reader<'_>) -> Result<Outer, OmailError> {
    let mut m = r.map("outer")?;
    let (mut band, mut class, mut dest) = (None, None, None);
    while let Some(k) = m.key(r)? {
        match k {
            "band" => band = Some(r.uint("band")?),
            "class" => {
                class = Some(match r.text("class")? {
                    "emergency" => Class::Emergency,
                    "ordinary" => Class::Ordinary,
                    c => return Err(bad("class", format!("unknown class {c:?}"))),
                })
            }
            "dest" => dest = Some(r.text("dest")?.to_string()),
            k => {
                return Err(OmailError::UnknownKey {
                    map: "outer",
                    key: k.to_string(),
                })
            }
        }
    }
    let band = need(band, "outer", "band")?;
    let class = need(class, "outer", "class")?;
    if band != u64::from(class.band()) {
        return Err(bad(
            "band",
            format!(
                "a {} mail object is Band {}, not {band}",
                class.name(),
                class.band()
            ),
        ));
    }
    Ok(Outer {
        class,
        dest: need(dest, "outer", "dest")?,
    })
}

pub(crate) fn read_inner(r: &mut Reader<'_>) -> Result<MailInner, OmailError> {
    let mut m = r.map("inner")?;
    let mut msg_id = None;
    let mut created = None;
    let (mut from, mut to, mut cc) = (None, None, None);
    let (mut components, mut body, mut compression) = (None, None, None);
    let mut rfc_message_id = None;
    while let Some(k) = m.key(r)? {
        match k {
            "msg_id" => {
                r.array_of("msg_id", 2)?;
                let station = r.text("msg_id")?.to_string();
                let random = r.bytes("msg_id")?;
                let random: [u8; 16] = random
                    .try_into()
                    .map_err(|_| bad("msg_id", format!("{} random bytes, not 16", random.len())))?;
                msg_id = Some(MsgId { station, random });
            }
            "created" => created = Some(r.uint("created")?),
            "from" => from = Some(read_address(r, "from")?),
            "to" => to = Some(read_address(r, "to")?),
            "cc" => {
                // An address is at least 3 bytes: `[tag, ""]`.
                let n = r.array("cc", 3)?;
                let mut v = Vec::new();
                for _ in 0..n {
                    v.push(read_address(r, "cc")?);
                }
                cc = Some(v);
            }
            "components" => {
                // A component is at least 1 byte (an empty map, refused).
                let n = r.array("components", 1)?;
                let mut v = Vec::new();
                for _ in 0..n {
                    let mut cm = r.map("component")?;
                    let (mut id, mut media_type, mut size) = (None, None, None);
                    while let Some(k) = cm.key(r)? {
                        match k {
                            "id" => id = Some(r.uint("component id")?),
                            "media_type" => media_type = Some(r.text("media_type")?.to_string()),
                            "size" => size = Some(r.uint("component size")?),
                            k => {
                                return Err(OmailError::UnknownKey {
                                    map: "component",
                                    key: k.to_string(),
                                })
                            }
                        }
                    }
                    v.push(Component {
                        id: need(id, "component", "id")?,
                        media_type: need(media_type, "component", "media_type")?,
                        size: need(size, "component", "size")?,
                    });
                }
                components = Some(v);
            }
            "body" => body = Some(r.bytes("body")?.to_vec()),
            "compression" => {
                compression = Some(match r.text("compression")? {
                    "xz" => Compression::Xz,
                    c => return Err(bad("compression", format!("unknown algorithm {c:?}"))),
                })
            }
            "rfc_message_id" => rfc_message_id = Some(r.text("rfc_message_id")?.to_string()),
            "bcc" => return Err(OmailError::BccInSharedInner),
            k => {
                return Err(OmailError::UnknownKey {
                    map: "inner",
                    key: k.to_string(),
                })
            }
        }
    }
    Ok(MailInner {
        msg_id: need(msg_id, "inner", "msg_id")?,
        created: need(created, "inner", "created")?,
        from: need(from, "inner", "from")?,
        to: need(to, "inner", "to")?,
        cc: need(cc, "inner", "cc")?,
        components: need(components, "inner", "components")?,
        body: need(body, "inner", "body")?,
        compression: need(compression, "inner", "compression")?,
        rfc_message_id,
    })
}

/// Decode one plain OMail object of kind `mail` (Band 0). Refuses, by
/// name, anything [`encode`] would not write, so `encode(&decode(b)?)` is
/// `b` for every `b` it accepts. A Band 2 object is
/// [`OmailError::MustBeSealed`]: open it with [`crate::seal::open`]. The
/// body is not decompressed here: see [`MailInner::message`].
pub fn decode(b: &[u8]) -> Result<MailObject, OmailError> {
    let (outer, mut r) = decode_header(b)?;
    if outer.class == Class::Ordinary {
        return Err(OmailError::MustBeSealed);
    }
    let inner = read_inner(&mut r)?;
    if r.left() > 0 {
        return Err(OmailError::TrailingBytes(r.left()));
    }
    let obj = MailObject { outer, inner };
    check(&obj)?;
    Ok(obj)
}

/// Read a `mail` object's array head, `version`, `kind` and `outer`, and
/// return the outer map with the reader at the inner. Every cap is checked
/// here, before the outer map is read: [`MAX_MAIL_OBJECT_BYTES`] for
/// `mail`, the OPEN-13 caps for `notice` and `receipt` (which are then
/// refused as not decoded yet). The header bytes are `b[1..r.pos]`.
pub(crate) fn decode_header(b: &[u8]) -> Result<(Outer, Reader<'_>), OmailError> {
    let mut r = Reader { buf: b, pos: 0 };
    r.array_of("object", 4)?;
    r.array_of("version", 2)?;
    let major = r.uint("version")?;
    let minor = r.uint("version")?;
    if (major, minor) != (FORMAT_MAJOR, FORMAT_MINOR) {
        return Err(OmailError::UnknownVersion { major, minor });
    }
    let kind = r.text("kind")?;
    match Kind::from_name(kind) {
        None => return Err(OmailError::UnknownKind(kind.to_string())),
        Some(Kind::Mail) => cap_mail(b.len())?,
        Some(k) => {
            let cap = match k {
                Kind::Notice => MAX_NOTICE_BYTES,
                _ => MAX_RECEIPT_BYTES,
            };
            if b.len() > cap {
                return Err(OmailError::ObjectTooLarge { kind: k, cap });
            }
            return Err(OmailError::KindNotSupported(k));
        }
    }
    let outer = read_outer(&mut r)?;
    Ok((outer, r))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MSG: &[u8] = b"From: joe@bddy.oceanmail.fyi\r\nTo: clark@kslw.oceanmail.fyi\r\n\
Message-ID: <abc@bddy>\r\nSubject: hi\r\n\r\nHello.\r\n";

    fn sample() -> MailObject {
        let mut inner = MailInner {
            msg_id: MsgId {
                station: "bddy.oceanmail.fyi".into(),
                random: *b"0123456789abcdef",
            },
            created: 1_798_000_000,
            from: Address::Grid("joe@bddy.oceanmail.fyi".into()),
            to: Address::Grid("clark@kslw.oceanmail.fyi".into()),
            cc: vec![
                Address::Grid("frank@zz9.oceanmail.fyi".into()),
                Address::Internet("herman@example.com".into()),
            ],
            components: vec![Component {
                id: 0,
                media_type: "text/plain".into(),
                size: MSG.len() as u64,
            }],
            body: Vec::new(),
            compression: Compression::Xz,
            rfc_message_id: Some("<abc@bddy>".into()),
        };
        inner.set_message(MSG).unwrap();
        MailObject {
            outer: Outer {
                class: Class::Emergency,
                dest: "wharf.oceanmail.fyi".into(),
            },
            inner,
        }
    }

    /// Hand-written CBOR for the tests, independent of `encode`.
    fn h(major: u8, n: u64) -> Vec<u8> {
        enc(|v| head(v, major, n))
    }
    fn t(s: &str) -> Vec<u8> {
        enc(|v| text(v, s))
    }
    fn u(n: u64) -> Vec<u8> {
        enc(|v| uint(v, n))
    }

    /// The object with its inner map replaced by `inner` (already encoded).
    fn with_inner(inner: &[u8]) -> Vec<u8> {
        let full = encode(&sample()).unwrap();
        let mut r = Reader { buf: &full, pos: 0 };
        r.array_of("object", 4).unwrap();
        r.array_of("version", 2).unwrap();
        r.uint("").unwrap();
        r.uint("").unwrap();
        r.text("").unwrap();
        read_outer(&mut r).unwrap();
        [&full[..r.pos], inner].concat()
    }

    /// The sample inner map's entries, encoded, in canonical order.
    fn inner_entries() -> Vec<(Vec<u8>, Vec<u8>)> {
        let full = encode(&sample()).unwrap();
        let prefix = with_inner(&[]).len();
        let mut r = Reader {
            buf: &full[prefix..],
            pos: 0,
        };
        let (_, n) = r.head().unwrap();
        let mut out = Vec::new();
        for _ in 0..n {
            let s = r.pos;
            r.text("").unwrap();
            let k = r.buf[s..r.pos].to_vec();
            let s = r.pos;
            skip(&mut r);
            out.push((k, r.buf[s..r.pos].to_vec()));
        }
        out
    }

    fn skip(r: &mut Reader<'_>) {
        let (major, n) = r.head().unwrap();
        match major {
            UINT => {}
            BYTES | TEXT => {
                r.take(n as usize).unwrap();
            }
            ARRAY => (0..n).for_each(|_| skip(r)),
            MAP => (0..2 * n).for_each(|_| skip(r)),
            _ => panic!("major {major}"),
        }
    }

    fn rebuild(entries: &[(Vec<u8>, Vec<u8>)]) -> Vec<u8> {
        let mut m = h(MAP, entries.len() as u64);
        for (k, v) in entries {
            m.extend_from_slice(k);
            m.extend_from_slice(v);
        }
        with_inner(&m)
    }

    #[test]
    fn encode_then_decode_round_trips_and_is_deterministic() {
        let obj = sample();
        let a = encode(&obj).unwrap();
        let b = encode(&obj.clone()).unwrap();
        assert_eq!(a, b, "same object, same bytes");
        let back = decode(&a).unwrap();
        assert_eq!(back, obj);
        assert_eq!(encode(&back).unwrap(), a);
        assert_eq!(back.inner.message().unwrap(), MSG);
        // Without the optional fields.
        let mut e = obj;
        e.inner.rfc_message_id = None;
        e.inner.cc.clear();
        let b = encode(&e).unwrap();
        assert_eq!(decode(&b).unwrap(), e);
    }

    #[test]
    fn band_2_is_never_plain() {
        // Band 2 is personal and always sealed (ADR-009, S1): the plain
        // codec refuses it both ways, and crate::seal handles it.
        let mut obj = sample();
        obj.outer.class = Class::Ordinary;
        assert_eq!(encode(&obj), Err(OmailError::MustBeSealed));
        // The same bytes with band 2 and class "ordinary" written in.
        let b = encode(&sample()).unwrap();
        let ordinary = [
            h(MAP, 3),
            t("band"),
            u(2),
            t("dest"),
            t("wharf.oceanmail.fyi"),
            t("class"),
            t("ordinary"),
        ]
        .concat();
        let emergency = [
            h(MAP, 3),
            t("band"),
            u(0),
            t("dest"),
            t("wharf.oceanmail.fyi"),
            t("class"),
            t("emergency"),
        ]
        .concat();
        let at = b
            .windows(emergency.len())
            .position(|w| w == emergency)
            .unwrap();
        let v = [&b[..at], &ordinary[..], &b[at + emergency.len()..]].concat();
        assert_eq!(decode(&v), Err(OmailError::MustBeSealed));
    }

    #[test]
    fn a_mail_object_over_its_cap_is_refused_before_it_is_read() {
        // A header and then junk: refused on length alone (#792 review N1).
        let mut v = encode(&sample()).unwrap()[..9].to_vec();
        v.resize(MAX_MAIL_OBJECT_BYTES + 1, 0xff);
        assert_eq!(
            decode(&v),
            Err(OmailError::ObjectTooLarge {
                kind: Kind::Mail,
                cap: MAX_MAIL_OBJECT_BYTES
            })
        );
        // At the cap, the junk is read and refused for what it is.
        v.truncate(MAX_MAIL_OBJECT_BYTES);
        assert!(matches!(decode(&v), Err(OmailError::WrongType { .. })));
        // encode never writes one: many Cc addresses push it over.
        let mut obj = sample();
        let a = Address::Internet(format!("{}@example.com", "x".repeat(60)));
        obj.inner.cc = vec![a; MAX_MAIL_OBJECT_BYTES / 60];
        assert!(matches!(
            encode(&obj),
            Err(OmailError::ObjectTooLarge {
                kind: Kind::Mail,
                ..
            })
        ));
    }

    #[test]
    fn the_layout_is_as_documented() {
        let b = encode(&sample()).unwrap();
        // [ [0, 1], "mail", ... ]
        assert_eq!(&b[..3], &[0x84, 0x82, 0x00]);
        assert_eq!(b[3], 0x01);
        assert_eq!(&b[4..9], &[0x64, b'm', b'a', b'i', b'l']);
        // The outer map: three keys in canonical order, band 0.
        let outer = [
            h(MAP, 3),
            t("band"),
            u(0),
            t("dest"),
            t("wharf.oceanmail.fyi"),
            t("class"),
            t("emergency"),
        ]
        .concat();
        assert_eq!(&b[9..9 + outer.len()], &outer[..]);
        // Inner keys sort by encoded bytes: shorter keys first.
        let keys: Vec<String> = inner_entries()
            .iter()
            .map(|(k, _)| String::from_utf8(k[1..].to_vec()).unwrap())
            .collect();
        assert_eq!(
            keys,
            [
                "cc",
                "to",
                "body",
                "from",
                "msg_id",
                "created",
                "components",
                "compression",
                "rfc_message_id"
            ]
        );
    }

    #[test]
    fn unknown_version_and_kinds_are_refused() {
        let b = encode(&sample()).unwrap();
        let mut v = b.clone();
        v[3] = 0x02;
        assert_eq!(
            decode(&v),
            Err(OmailError::UnknownVersion { major: 0, minor: 2 })
        );
        let mut v = b.clone();
        v[2] = 0x01;
        assert_eq!(
            decode(&v),
            Err(OmailError::UnknownVersion { major: 1, minor: 1 })
        );
        let head = [0x84, 0x82, 0x00, 0x01];
        let with_kind = |k: &str, rest: &[u8]| [&head[..], &t(k), rest].concat();
        assert_eq!(
            decode(&with_kind("mails", &[])),
            Err(OmailError::UnknownKind("mails".into()))
        );
        assert_eq!(
            decode(&with_kind("decline", &[])),
            Err(OmailError::UnknownKind("decline".into())),
            "decline is a receipt status (OPEN-1)"
        );
        assert_eq!(
            decode(&with_kind("notice", &[0xa0, 0xa0])),
            Err(OmailError::KindNotSupported(Kind::Notice))
        );
        assert_eq!(
            decode(&with_kind("receipt", &vec![0; MAX_RECEIPT_BYTES])),
            Err(OmailError::ObjectTooLarge {
                kind: Kind::Receipt,
                cap: MAX_RECEIPT_BYTES
            })
        );
        assert_eq!(
            decode(&with_kind("notice", &vec![0; MAX_NOTICE_BYTES])),
            Err(OmailError::ObjectTooLarge {
                kind: Kind::Notice,
                cap: MAX_NOTICE_BYTES
            })
        );
    }

    #[test]
    fn bcc_unknown_missing_repeated_and_unsorted_keys_are_refused() {
        let entries = inner_entries();
        // bcc, in its canonical place (after "to", before "body").
        let mut e = entries.clone();
        let bcc = [
            h(ARRAY, 1),
            enc(|v| address(v, &Address::Grid("x@y.z".into()))),
        ]
        .concat();
        e.insert(2, (t("bcc"), bcc));
        assert_eq!(decode(&rebuild(&e)), Err(OmailError::BccInSharedInner));
        // An unknown key.
        let mut e = entries.clone();
        e.insert(2, (t("zzz"), u(1)));
        assert_eq!(
            decode(&rebuild(&e)),
            Err(OmailError::UnknownKey {
                map: "inner",
                key: "zzz".into()
            })
        );
        // A missing key.
        let mut e = entries.clone();
        e.remove(0);
        assert_eq!(
            decode(&rebuild(&e)),
            Err(OmailError::MissingKey {
                map: "inner",
                key: "cc"
            })
        );
        // A repeated key.
        let mut e = entries.clone();
        e.insert(1, e[0].clone());
        assert_eq!(
            decode(&rebuild(&e)),
            Err(OmailError::KeyOrder {
                map: "inner",
                key: "cc".into()
            })
        );
        // Two keys swapped.
        let mut e = entries.clone();
        e.swap(0, 1);
        assert_eq!(
            decode(&rebuild(&e)),
            Err(OmailError::KeyOrder {
                map: "inner",
                key: "cc".into()
            })
        );
        // The entries as they are rebuild the original.
        assert_eq!(rebuild(&entries), encode(&sample()).unwrap());
    }

    #[test]
    fn non_canonical_cbor_and_trailing_bytes_are_refused() {
        let b = encode(&sample()).unwrap();
        // Trailing bytes.
        let mut v = b.clone();
        v.push(0);
        assert_eq!(decode(&v), Err(OmailError::TrailingBytes(1)));
        // A truncated object, at every length.
        for n in 0..b.len() {
            assert!(
                decode(&b[..n]).is_err(),
                "accepted {n} of {} bytes",
                b.len()
            );
        }
        // A non-shortest integer: MINOR 1 written in one extra byte.
        let v = [&[0x84, 0x82, 0x00, 0x18, 0x01][..], &b[4..]].concat();
        assert_eq!(decode(&v), Err(OmailError::NonShortest));
        // A non-shortest length: the kind's length in one extra byte.
        let v = [&b[..4], &[0x78, 0x04][..], &b[5..]].concat();
        assert_eq!(decode(&v), Err(OmailError::NonShortest));
        // An indefinite-length kind string.
        let v = [&b[..4], &[0x7f][..], &b[4..9], &[0xff][..], &b[9..]].concat();
        assert_eq!(decode(&v), Err(OmailError::Indefinite));
        // `created` as a tagged integer (tag 1, epoch time), as a float,
        // and as a negative integer.
        let mut e = inner_entries();
        let i = e.iter().position(|(k, _)| k == &t("created")).unwrap();
        let int = e[i].1.clone();
        for (what, val) in [
            ("tag", [&[0xc1][..], &int].concat()),
            ("float", vec![0xfb, 0x41, 0xda, 0, 0, 0, 0, 0, 0]),
            ("simple", vec![0xf5]),
        ] {
            e[i].1 = val;
            assert!(
                matches!(
                    decode(&rebuild(&e)),
                    Err(OmailError::WrongType { at: "item", .. })
                ),
                "{what}"
            );
        }
        e[i].1 = vec![0x20];
        assert!(matches!(
            decode(&rebuild(&e)),
            Err(OmailError::WrongType { at: "created", .. })
        ));
        // Text that is not UTF-8.
        let mut v = b.clone();
        let at = v.windows(4).position(|w| w == b"mail").unwrap();
        v[at] = 0xff;
        assert_eq!(decode(&v), Err(OmailError::NotUtf8("kind")));
        // A huge declared length does not allocate.
        let v = [
            &b[..4],
            &[0x7b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff][..],
        ]
        .concat();
        assert_eq!(decode(&v), Err(OmailError::Truncated));
    }

    /// A huge declared `cc` or `components` count is refused at once, and
    /// nothing is reserved from it (Boomer's B1 on #792).
    #[test]
    fn a_huge_declared_count_is_truncated_not_reserved() {
        for key in ["cc", "components"] {
            let mut e = inner_entries();
            let i = e.iter().position(|(k, _)| k == &t(key)).unwrap();
            // 2^32 - 1 elements, then nothing.
            e[i].1 = vec![0x9a, 0xff, 0xff, 0xff, 0xff];
            assert_eq!(decode(&rebuild(&e)), Err(OmailError::Truncated), "{key}");
            // A count the bytes left could hold only at one byte per
            // address: still refused before reading, since an address
            // takes three.
            let left_after = e[i + 1..]
                .iter()
                .map(|(k, v)| k.len() + v.len())
                .sum::<usize>() as u64;
            if key == "cc" {
                e[i].1 = h(ARRAY, left_after);
                assert_eq!(decode(&rebuild(&e)), Err(OmailError::Truncated));
            }
        }
    }

    #[test]
    fn typed_fields_refuse_bad_values() {
        let entry = |key: &str, val: Vec<u8>| {
            let mut e = inner_entries();
            let i = e.iter().position(|(k, _)| k == &t(key)).unwrap();
            e[i].1 = val;
            decode(&rebuild(&e))
        };
        let addr = |tag: u64, s: &str| [h(ARRAY, 2), u(tag), t(s)].concat();
        assert!(matches!(
            entry("to", addr(2, "a@b.c")),
            Err(OmailError::BadValue { field: "to", .. })
        ));
        assert!(matches!(
            entry("to", addr(0, "no-at-sign")),
            Err(OmailError::BadValue { field: "to", .. })
        ));
        assert!(matches!(
            entry("from", addr(0, "a@not a grid name")),
            Err(OmailError::BadValue { field: "from", .. })
        ));
        assert!(matches!(
            entry("to", t("a@b.c")),
            Err(OmailError::WrongType { at: "to", .. })
        ));
        assert!(matches!(
            entry("to", [h(ARRAY, 1), u(0)].concat()),
            Err(OmailError::WrongLength { at: "to", .. })
        ));
        assert!(matches!(
            entry("to", [h(ARRAY, 3), u(0), t("a@b.c"), u(0)].concat()),
            Err(OmailError::WrongLength { at: "to", .. })
        ));
        assert!(matches!(
            entry(
                "msg_id",
                [h(ARRAY, 2), t("bddy"), enc(|v| bytes(v, &[0; 15]))].concat()
            ),
            Err(OmailError::BadValue {
                field: "msg_id",
                ..
            })
        ));
        assert!(matches!(
            entry("compression", t("gzip")),
            Err(OmailError::BadValue {
                field: "compression",
                ..
            })
        ));
        let comp = |id: u64, mt: &str| {
            enc(|v| {
                map(
                    v,
                    vec![("id", u(id)), ("media_type", t(mt)), ("size", u(1))],
                )
            })
        };
        assert!(matches!(
            entry(
                "components",
                [h(ARRAY, 2), comp(1, "a/b"), comp(1, "c/d")].concat()
            ),
            Err(OmailError::BadValue {
                field: "components",
                ..
            })
        ));
        assert!(matches!(
            entry("components", [h(ARRAY, 1), comp(1, "plain")].concat()),
            Err(OmailError::BadValue {
                field: "components",
                ..
            })
        ));
        // Outer: a band that does not match the class, an unknown class.
        let mut obj = sample();
        obj.outer.dest = "-bad".into();
        assert!(matches!(
            encode(&obj),
            Err(OmailError::BadValue { field: "dest", .. })
        ));
        let b = encode(&sample()).unwrap();
        let mut v = b.clone();
        let band = v.windows(5).position(|w| w == t("band")).unwrap() + 5;
        v[band] = 0x02;
        assert!(matches!(
            decode(&v),
            Err(OmailError::BadValue { field: "band", .. })
        ));
    }

    #[test]
    fn the_body_decompresses_only_under_its_cap() {
        let obj = sample();
        assert_eq!(obj.inner.message_upto(MSG.len()).unwrap(), MSG);
        assert_eq!(
            obj.inner.message_upto(MSG.len() - 1),
            Err(OmailError::BodyTooLarge(MSG.len() - 1))
        );
        let mut bad = obj.inner.clone();
        bad.body.truncate(bad.body.len() / 2);
        assert!(matches!(bad.message(), Err(OmailError::BadBody(_))));
        // One byte over the default cap compresses to little but is refused
        // when decompressed.
        let mut big = obj.inner.clone();
        big.body = xz_compress(&vec![b'a'; MAX_MAIL_BYTES + 1]).unwrap();
        assert_eq!(big.message(), Err(OmailError::BodyTooLarge(MAX_MAIL_BYTES)));
        assert_eq!(
            big.set_message(&vec![b'a'; MAX_MAIL_BYTES + 1]),
            Err(OmailError::BodyTooLarge(MAX_MAIL_BYTES))
        );
    }

    #[test]
    fn every_error_has_a_message() {
        let b = encode(&sample()).unwrap();
        for n in 0..b.len() {
            if let Err(e) = decode(&b[..n]) {
                assert!(!e.to_string().is_empty());
            }
        }
    }

    /// The fuzz target's property, on fixed mutations: flip, set, insert and
    /// delete bytes all over a valid object. No panic, and every object
    /// `decode` accepts encodes back to exactly its bytes.
    #[test]
    fn mutated_objects_never_panic_and_accepted_ones_reencode() {
        let b = encode(&sample()).unwrap();
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut accepted = 0;
        for _ in 0..20_000 {
            let mut v = b.clone();
            for _ in 0..1 + next() % 3 {
                let at = (next() % v.len() as u64) as usize;
                match next() % 4 {
                    0 => v[at] ^= 1 << (next() % 8),
                    1 => v[at] = next() as u8,
                    2 => v.insert(at, next() as u8),
                    _ => {
                        v.remove(at);
                    }
                }
            }
            if let Ok(obj) = decode(&v) {
                accepted += 1;
                assert_eq!(encode(&obj).unwrap(), v);
            }
        }
        // Some mutations land in the body, random bits or a name, and stay
        // valid objects; most do not.
        assert!(accepted > 0 && accepted < 20_000, "{accepted}");
    }
}
