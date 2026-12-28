// SPDX-License-Identifier: AGPL-3.0-only
//! Sealing and opening the Band 2 inner of an OMail `mail` object
//! (ADR-022; station #657, slice 2 of #210; gate OCP-13).
//!
//! Lab code, like [`crate::omail`]: the [OMail object spec] is PROPOSED
//! (R8), the keys are lab-only (S1, R5), and no personal mail goes on air.
//!
//! ```text
//! object = [ version, kind, outer, sealed ]      ; outer.band 2, class "ordinary"
//! sealed = { "ct":     bytes,                     ; ChaCha20-Poly1305(inner map) || tag
//!            "kc":     bytes .size 32,            ; commitment to the content key
//!            "nonce":  bytes .size 12,
//!            "sig":    bytes .size 64,            ; Ed25519
//!            "signer": bytes .size 8,             ; signing key id
//!            "wraps":  [ + [ kid:  bytes .size 8,   ; recipient's encryption key id
//!                            enc:  bytes .size 32,  ; HPKE encapsulated key
//!                            wct:  bytes .size 48 ] ] }  ; HPKE ciphertext of the content key
//! header = the encoded version, kind and outer (the bytes after the array head)
//! ```
//!
//! - **Payload** (ADR-022 decision 2): the inner map exactly as
//!   [`crate::omail`] encodes it for Band 0, under ChaCha20-Poly1305 with a
//!   fresh random 256-bit content key and a random 96-bit nonce. The
//!   associated data is `header`, so the payload is bound to `dest`, `band`
//!   and `class` as well as signed with them.
//! - **Wraps** (decision 1): RFC 9180 HPKE, base mode,
//!   DHKEM(X25519, HKDF-SHA256) / HKDF-SHA256 / ChaCha20-Poly1305, one
//!   single-shot seal of the content key per recipient, with info
//!   [`WRAP_INFO`] and associated data `header`. Each wrap is 94 encoded
//!   bytes. Wraps are sorted by key id, and a key id appears once.
//! - **Key commitment** (station #803): `kc` is SHA-256 over a label and
//!   the content key. ChaCha20-Poly1305 does not commit to its key: a
//!   dishonest sender can make one ciphertext that opens to two different
//!   messages under two keys, and wrap a different key for each recipient,
//!   so the Wharf would check one message and the Station deliver another
//!   ("invisible salamanders", Len, Grubbs and Ristenpart 2021). `kc`
//!   names one key, so at most one of them opens.
//! - **Signature** (decision 3, spec §3 "Signature coverage"): Ed25519 by
//!   the sending Station's signing key over [`SIG_CONTEXT`], `header` and
//!   the sealed map without `sig`. So it covers `version`, `kind`, `outer`,
//!   the wraps, the key commitment, the nonce, the signer key id and the ciphertext. `created`
//!   is in the inner map (OPEN-5), so the signature covers it through the
//!   ciphertext.
//! - **Key ids** are the first 8 bytes of SHA-256 over a domain label and
//!   the public key, one label for encryption keys and one for signing
//!   keys ([`enc_key_id`], [`sign_key_id`]). The signer key id is visible
//!   (D4 (2)).
//! - **[`open`] checks before it uses any plaintext**, in this order, each
//!   failure with its own [`SealError`]: the object's form and caps, the
//!   signer key id is one the caller knows, the signature, a wrap for our
//!   key id, the wrap opens, its key is the one `kc` commits to, the payload
//!   opens. Only then is the inner map
//!   read, as strictly as [`crate::omail::decode`] reads a Band 0 one.
//! - **No Wharf-only section.** Bcc recipients travel in a separate
//!   Wharf-only object (R4); a `bcc` key inside the seal is refused, as in
//!   the plain form.
//!
//! HKDF and HPKE's labelled steps are written out here over the HMAC in
//! [`crate::auth`], as `auth` writes out Noise's, so no HPKE or HKDF crate
//! is added. The tests check them against the RFC 9180 A.2.1 vector, which
//! is exactly this suite. Ed25519 is `ed25519-dalek` 3, the major the
//! Station crate already uses (`src/devices.rs`), so `Cargo.lock` keeps one
//! version.
//!
//! Analogy: the letter goes in a locked box; each harbour that may open it
//! gets the box key in its own small envelope only it can open; the
//! sending boat stamps its seal over the label and the lock, so nobody can
//! re-address the box or swap an envelope unseen.
//!
//! [OMail object spec]: https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/omail-object.md

use crate::auth::hmac_sha256;
use crate::omail::{
    bytes, cap_mail, check, decode_header, encode_header, encode_inner, head, map, need,
    read_inner, Class, MailObject, OmailError, Reader, ARRAY,
};
use chacha20poly1305::{
    aead::{AeadInOut, KeyInit},
    ChaCha20Poly1305, Key, Nonce, Tag,
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use sha2::{Digest, Sha256};
use std::fmt;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::{Zeroize, Zeroizing};

/// Key id length in bytes.
pub const KEY_ID_LEN: usize = 8;
/// A key id: see [`enc_key_id`] and [`sign_key_id`].
pub type KeyId = [u8; KEY_ID_LEN];
/// X25519 public key length.
pub const PUBLIC_LEN: usize = 32;
/// Content key length (ChaCha20-Poly1305).
pub const CONTENT_KEY_LEN: usize = 32;
/// Payload nonce length.
pub const NONCE_LEN: usize = 12;
/// AEAD tag length.
pub const TAG_LEN: usize = 16;
/// Ed25519 signature length.
pub const SIG_LEN: usize = 64;
/// HPKE ciphertext of a content key: the key and its tag.
pub const WRAP_CT_LEN: usize = CONTENT_KEY_LEN + TAG_LEN;
/// Length of the content key commitment (SHA-256).
pub const COMMIT_LEN: usize = 32;
/// Most wraps one object carries: the Wharf and the known boats that get a
/// direct manifest (spec §5 "Wraps").
pub const MAX_WRAPS: usize = 64;

/// HPKE `info` for every wrap.
pub const WRAP_INFO: &[u8] = b"OceanMail omail-object 0.1 content key";
/// Signed before the header and the sealed map, so an OMail signature is
/// never valid for anything else signed with the same key.
pub const SIG_CONTEXT: &[u8] = b"OceanMail omail-object 0.1 signature\0";
/// Hashed before the content key in the key commitment `kc`.
pub const COMMIT_LABEL: &[u8] = b"OceanMail omail-object 0.1 key commitment\0";
const ENC_KEY_ID_LABEL: &[u8] = b"OceanMail omail encryption key id\0";
const SIGN_KEY_ID_LABEL: &[u8] = b"OceanMail omail signing key id\0";

/// Key id of an X25519 encryption public key.
pub fn enc_key_id(public: &[u8; PUBLIC_LEN]) -> KeyId {
    key_id(ENC_KEY_ID_LABEL, public)
}

/// Key id of an Ed25519 signing public key.
pub fn sign_key_id(public: &[u8; PUBLIC_LEN]) -> KeyId {
    key_id(SIGN_KEY_ID_LABEL, public)
}

fn key_id(label: &[u8], public: &[u8; PUBLIC_LEN]) -> KeyId {
    let d = Sha256::new()
        .chain_update(label)
        .chain_update(public)
        .finalize();
    d[..KEY_ID_LEN].try_into().expect("8 of 32 bytes")
}

/// The commitment to content key `cek` that travels as `kc`.
fn key_commitment(cek: &[u8; CONTENT_KEY_LEN]) -> [u8; COMMIT_LEN] {
    Sha256::new()
        .chain_update(COMMIT_LABEL)
        .chain_update(cek)
        .finalize()
        .into()
}

/// A Station's encryption key pair: opens objects sealed to it. `Debug`
/// shows the key id only, never the secret.
pub struct OpenKey {
    secret: StaticSecret,
    public: [u8; PUBLIC_LEN],
    id: KeyId,
}

impl OpenKey {
    /// The key pair for a 32-byte X25519 secret.
    pub fn from_secret_bytes(secret: [u8; PUBLIC_LEN]) -> Self {
        let secret = StaticSecret::from(secret);
        let public = PublicKey::from(&secret).to_bytes();
        Self {
            secret,
            public,
            id: enc_key_id(&public),
        }
    }

    /// The published half, to seal to.
    pub fn recipient(&self) -> Recipient {
        Recipient {
            id: self.id,
            public: self.public,
        }
    }

    /// The key id.
    pub fn id(&self) -> KeyId {
        self.id
    }
}

impl fmt::Debug for OpenKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenKey")
            .field("id", &hex(&self.id))
            .finish()
    }
}

/// A recipient's published encryption key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recipient {
    /// [`enc_key_id`] of `public`.
    pub id: KeyId,
    /// X25519 public key.
    pub public: [u8; PUBLIC_LEN],
}

impl Recipient {
    /// The recipient for a published X25519 key.
    pub fn new(public: [u8; PUBLIC_LEN]) -> Self {
        Self {
            id: enc_key_id(&public),
            public,
        }
    }
}

/// A Station's signing key. `Debug` shows the key id only.
pub struct SignKey {
    key: SigningKey,
    id: KeyId,
}

impl SignKey {
    /// The signing key for a 32-byte Ed25519 secret.
    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        let key = SigningKey::from_bytes(&secret);
        let id = sign_key_id(key.verifying_key().as_bytes());
        Self { key, id }
    }

    /// The published half, to verify with.
    pub fn verifier(&self) -> SignerKey {
        SignerKey {
            id: self.id,
            key: self.key.verifying_key(),
        }
    }

    /// The key id.
    pub fn id(&self) -> KeyId {
        self.id
    }
}

impl fmt::Debug for SignKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignKey")
            .field("id", &hex(&self.id))
            .finish()
    }
}

/// A sender's published signing key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignerKey {
    /// [`sign_key_id`] of `key`.
    pub id: KeyId,
    /// Ed25519 public key.
    pub key: VerifyingKey,
}

impl SignerKey {
    /// The signer for published Ed25519 key bytes; `None` if they are not a
    /// valid point.
    pub fn from_public_bytes(public: &[u8; PUBLIC_LEN]) -> Option<Self> {
        let key = VerifyingKey::from_bytes(public).ok()?;
        Some(Self {
            id: sign_key_id(public),
            key,
        })
    }
}

/// What [`open`] returns: the object and who signed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The object, with its inner map opened.
    pub object: MailObject,
    /// The signer's key id, which the caller's lookup knew.
    pub signer: KeyId,
}

/// Why sealing or opening failed. Each cause has its own variant; none
/// panics, and none carries key or plaintext bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SealError {
    /// The object's form, a cap, or the inner map inside the seal.
    Format(OmailError),
    /// [`seal`] was given no recipient.
    NoRecipients,
    /// [`seal`] was given more than [`MAX_WRAPS`] recipients.
    TooManyRecipients,
    /// The same recipient key twice.
    DuplicateRecipient,
    /// The signer key id is not one the caller's lookup knows.
    UnknownSigner(KeyId),
    /// The signature does not verify: the header, a wrap, the nonce or the
    /// ciphertext was changed, or another key signed it.
    BadSignature,
    /// No wrap carries our key id: not sealed to this Station.
    NotSealedToUs,
    /// Our wrap did not open: the wrong secret for that key id, or a wrap
    /// changed after signing.
    WrapDidNotOpen,
    /// The content key in our wrap is not the one the object commits to
    /// (`kc`): the sender gave recipients different keys.
    KeyCommitmentMismatch,
    /// The payload did not open under the content key.
    PayloadDidNotOpen,
    /// An X25519 result was all zero (RFC 9180 §7.1.4): a low-order key.
    LowOrderKey,
    /// The system random source failed.
    Random(String),
}

impl fmt::Display for SealError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use SealError::*;
        match self {
            Format(e) => write!(f, "{e}"),
            NoRecipients => write!(f, "no recipient to seal to"),
            TooManyRecipients => write!(f, "more than {MAX_WRAPS} recipients"),
            DuplicateRecipient => write!(f, "a recipient key repeats"),
            UnknownSigner(id) => write!(f, "unknown signer key {}", hex(id)),
            BadSignature => write!(f, "the sender signature does not verify"),
            NotSealedToUs => write!(f, "not sealed to this Station's key"),
            WrapDidNotOpen => write!(f, "the content key wrap did not open"),
            KeyCommitmentMismatch => {
                write!(f, "the content key is not the one the object commits to")
            }
            PayloadDidNotOpen => write!(f, "the payload did not open"),
            LowOrderKey => write!(f, "low-order X25519 key"),
            Random(e) => write!(f, "random source failed: {e}"),
        }
    }
}

impl std::error::Error for SealError {}

impl From<OmailError> for SealError {
    fn from(e: OmailError) -> Self {
        SealError::Format(e)
    }
}

/// Seal `obj` (Band 2) to every key in `to`, signed with `signer`, with
/// fresh randomness. Refuses a Band 0 object
/// ([`OmailError::MustNotBeSealed`]), an object the plain form would refuse
/// for its fields, an empty, oversized or repeating `to`, and a result over
/// [`crate::omail::MAX_MAIL_OBJECT_BYTES`].
pub fn seal(obj: &MailObject, signer: &SignKey, to: &[Recipient]) -> Result<Vec<u8>, SealError> {
    seal_with(obj, signer, to, &mut |b| {
        getrandom::fill(b).map_err(|e| SealError::Random(e.to_string()))
    })
}

/// [`seal`] with the randomness drawn from `fill`: the content key, then
/// the nonce, then one ephemeral X25519 secret per wrap in key id order.
/// The reference vectors pass a fixed stream.
pub(crate) fn seal_with(
    obj: &MailObject,
    signer: &SignKey,
    to: &[Recipient],
    fill: &mut dyn FnMut(&mut [u8]) -> Result<(), SealError>,
) -> Result<Vec<u8>, SealError> {
    if obj.outer.class != Class::Ordinary {
        return Err(OmailError::MustNotBeSealed.into());
    }
    check(obj)?;
    if to.is_empty() {
        return Err(SealError::NoRecipients);
    }
    if to.len() > MAX_WRAPS {
        return Err(SealError::TooManyRecipients);
    }
    let mut to: Vec<&Recipient> = to.iter().collect();
    to.sort_by_key(|r| r.id);
    if to.windows(2).any(|w| w[0].id == w[1].id) {
        return Err(SealError::DuplicateRecipient);
    }
    let header = encode_header(&obj.outer);

    let mut cek = Zeroizing::new([0u8; CONTENT_KEY_LEN]);
    fill(&mut cek[..])?;
    let mut nonce = [0u8; NONCE_LEN];
    fill(&mut nonce)?;
    let mut ct = Zeroizing::new(encode_inner(&obj.inner));
    let tag = ChaCha20Poly1305::new(&Key::from(*cek))
        .encrypt_inout_detached(&Nonce::from(nonce), &header, ct.as_mut_slice().into())
        .map_err(|_| SealError::PayloadDidNotOpen)?;
    let mut ct = std::mem::take(&mut *ct);
    ct.extend_from_slice(&tag);

    let mut wraps = Vec::with_capacity(to.len());
    for r in to {
        let mut eph = Zeroizing::new([0u8; 32]);
        fill(&mut eph[..])?;
        let (enc, wct) = hpke_seal(&r.public, *eph, WRAP_INFO, &header, &cek[..])?;
        let wct: [u8; WRAP_CT_LEN] = wct.try_into().expect("32-byte key and tag");
        wraps.push(Wrap {
            kid: r.id,
            enc,
            wct,
        });
    }

    let body = Sealed {
        ct,
        kc: key_commitment(&cek),
        nonce,
        signer: signer.id,
        wraps,
    };
    let sig = signer.key.sign(&signed_message(&header, &body)).to_bytes();
    let mut out = Vec::new();
    head(&mut out, ARRAY, 4);
    out.extend_from_slice(&header);
    out.extend_from_slice(&body.encode(Some(&sig)));
    cap_mail(out.len())?;
    Ok(out)
}

/// Open a sealed `mail` object with our key `me`. `signers` maps a signer
/// key id to its published key, or `None` if unknown. Checks, in this
/// order, before any plaintext is used: the form and caps, a known signer,
/// the signature, a wrap for `me`, the wrap, the key commitment, the payload. Then the inner
/// map is read strictly.
pub fn open(
    b: &[u8],
    me: &OpenKey,
    signers: impl Fn(&KeyId) -> Option<SignerKey>,
) -> Result<Opened, SealError> {
    let (outer, mut r) = decode_header(b)?;
    if outer.class != Class::Ordinary {
        return Err(OmailError::MustNotBeSealed.into());
    }
    let header = &b[1..r.pos];
    let (body, sig) = Sealed::read(&mut r)?;
    if r.left() > 0 {
        return Err(OmailError::TrailingBytes(r.left()).into());
    }
    let signer = signers(&body.signer)
        .filter(|k| k.id == body.signer)
        .ok_or(SealError::UnknownSigner(body.signer))?;
    signer
        .key
        .verify_strict(&signed_message(header, &body), &Signature::from_bytes(&sig))
        .map_err(|_| SealError::BadSignature)?;
    let wrap = body
        .wraps
        .iter()
        .find(|w| w.kid == me.id)
        .ok_or(SealError::NotSealedToUs)?;
    let cek = hpke_open(
        &me.secret, &me.public, &wrap.enc, WRAP_INFO, header, &wrap.wct,
    )
    .map_err(|e| match e {
        SealError::LowOrderKey => e,
        _ => SealError::WrapDidNotOpen,
    })?;
    let cek: Zeroizing<[u8; CONTENT_KEY_LEN]> =
        Zeroizing::new(cek[..].try_into().map_err(|_| SealError::WrapDidNotOpen)?);
    // Compared without a data-dependent exit.
    let diff = key_commitment(&cek)
        .iter()
        .zip(&body.kc)
        .fold(0u8, |d, (a, b)| d | (a ^ b));
    if diff != 0 {
        return Err(SealError::KeyCommitmentMismatch);
    }
    let split = body
        .ct
        .len()
        .checked_sub(TAG_LEN)
        .ok_or(SealError::PayloadDidNotOpen)?;
    let (ct, tag) = body.ct.split_at(split);
    let tag = Tag::try_from(tag).map_err(|_| SealError::PayloadDidNotOpen)?;
    let mut plain = Zeroizing::new(ct.to_vec());
    ChaCha20Poly1305::new(&Key::from(*cek))
        .decrypt_inout_detached(
            &Nonce::from(body.nonce),
            header,
            plain.as_mut_slice().into(),
            &tag,
        )
        .map_err(|_| SealError::PayloadDidNotOpen)?;
    let mut pr = Reader {
        buf: &plain,
        pos: 0,
    };
    let inner = read_inner(&mut pr)?;
    if pr.left() > 0 {
        return Err(OmailError::TrailingBytes(pr.left()).into());
    }
    let object = MailObject { outer, inner };
    check(&object)?;
    Ok(Opened {
        object,
        signer: body.signer,
    })
}

/// One content key wrap.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wrap {
    kid: KeyId,
    enc: [u8; PUBLIC_LEN],
    wct: [u8; WRAP_CT_LEN],
}

/// The sealed map without its signature.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Sealed {
    ct: Vec<u8>,
    kc: [u8; COMMIT_LEN],
    nonce: [u8; NONCE_LEN],
    signer: KeyId,
    wraps: Vec<Wrap>,
}

impl Sealed {
    /// The map, with `sig` if given (the signed form leaves it out).
    fn encode(&self, sig: Option<&[u8; SIG_LEN]>) -> Vec<u8> {
        let mut entries = vec![
            ("ct", enc(|v| bytes(v, &self.ct))),
            ("kc", enc(|v| bytes(v, &self.kc))),
            ("nonce", enc(|v| bytes(v, &self.nonce))),
            ("signer", enc(|v| bytes(v, &self.signer))),
            (
                "wraps",
                enc(|v| {
                    head(v, ARRAY, self.wraps.len() as u64);
                    for w in &self.wraps {
                        head(v, ARRAY, 3);
                        bytes(v, &w.kid);
                        bytes(v, &w.enc);
                        bytes(v, &w.wct);
                    }
                }),
            ),
        ];
        if let Some(sig) = sig {
            entries.push(("sig", enc(|v| bytes(v, sig))));
        }
        let mut out = Vec::new();
        map(&mut out, entries);
        out
    }

    /// Read the sealed map strictly: every key, in canonical order, fixed
    /// sizes, wraps sorted by key id with none repeated, at most
    /// [`MAX_WRAPS`].
    fn read(r: &mut Reader<'_>) -> Result<(Sealed, [u8; SIG_LEN]), OmailError> {
        let mut m = r.map("sealed")?;
        let (mut ct, mut kc, mut nonce) = (None, None, None);
        let (mut sig, mut signer, mut wraps) = (None, None, None);
        while let Some(k) = m.key(r)? {
            match k {
                "ct" => ct = Some(r.bytes("ct")?.to_vec()),
                "kc" => kc = Some(fixed::<COMMIT_LEN>(r, "kc")?),
                "nonce" => nonce = Some(fixed::<NONCE_LEN>(r, "nonce")?),
                "sig" => sig = Some(fixed::<SIG_LEN>(r, "sig")?),
                "signer" => signer = Some(fixed::<KEY_ID_LEN>(r, "signer")?),
                "wraps" => {
                    // A wrap is 94 bytes encoded.
                    let n = r.array("wraps", 94)?;
                    if n == 0 || n > MAX_WRAPS {
                        return Err(bad_value(
                            "wraps",
                            format!("{n} wraps, not 1 to {MAX_WRAPS}"),
                        ));
                    }
                    let mut v: Vec<Wrap> = Vec::new();
                    for _ in 0..n {
                        r.array_of("wrap", 3)?;
                        let w = Wrap {
                            kid: fixed(r, "wrap kid")?,
                            enc: fixed(r, "wrap enc")?,
                            wct: fixed(r, "wrap ct")?,
                        };
                        if v.last().is_some_and(|l| l.kid >= w.kid) {
                            return Err(bad_value("wraps", "key ids repeated or out of order"));
                        }
                        v.push(w);
                    }
                    wraps = Some(v);
                }
                "bcc" => return Err(OmailError::BccInSharedInner),
                k => {
                    return Err(OmailError::UnknownKey {
                        map: "sealed",
                        key: k.to_string(),
                    })
                }
            }
        }
        Ok((
            Sealed {
                ct: need(ct, "sealed", "ct")?,
                kc: need(kc, "sealed", "kc")?,
                nonce: need(nonce, "sealed", "nonce")?,
                signer: need(signer, "sealed", "signer")?,
                wraps: need(wraps, "sealed", "wraps")?,
            },
            need(sig, "sealed", "sig")?,
        ))
    }
}

fn enc(f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut v = Vec::new();
    f(&mut v);
    v
}

fn bad_value(field: &'static str, why: impl Into<String>) -> OmailError {
    OmailError::BadValue {
        field,
        why: why.into(),
    }
}

fn fixed<const N: usize>(r: &mut Reader<'_>, at: &'static str) -> Result<[u8; N], OmailError> {
    let b = r.bytes(at)?;
    b.try_into()
        .map_err(|_| bad_value(at, format!("{} bytes, not {N}", b.len())))
}

/// What the sender signs: [`SIG_CONTEXT`], the header, the sealed map
/// without `sig`.
fn signed_message(header: &[u8], body: &Sealed) -> Vec<u8> {
    [SIG_CONTEXT, header, &body.encode(None)].concat()
}

// ---------------------------------------------------------------------------
// RFC 9180 HPKE, base mode, single shot: DHKEM(X25519, HKDF-SHA256) 0x0020,
// HKDF-SHA256 0x0001, ChaCha20-Poly1305 0x0003.

const KEM_SUITE: &[u8] = b"KEM\x00\x20";
const HPKE_SUITE: &[u8] = b"HPKE\x00\x20\x00\x01\x00\x03";
const ZERO_SALT: [u8; 32] = [0; 32];

/// HKDF-Extract. HMAC pads its key with zeros to the block, so the empty
/// salt RFC 9180 uses is the same as 32 zero bytes.
fn extract(salt: &[u8; 32], ikm: &[&[u8]]) -> [u8; 32] {
    hmac_sha256(salt, ikm)
}

fn labeled_extract(suite: &[u8], salt: &[u8; 32], label: &[u8], ikm: &[u8]) -> [u8; 32] {
    extract(salt, &[b"HPKE-v1", suite, label, ikm])
}

/// LabeledExpand for `L` up to 32, one HKDF-Expand block.
fn labeled_expand<const L: usize>(
    suite: &[u8],
    prk: &[u8; 32],
    label: &[u8],
    info: &[u8],
) -> [u8; L] {
    const { assert!(L <= 32) };
    let len = (L as u16).to_be_bytes();
    let mut t = hmac_sha256(prk, &[&len, b"HPKE-v1", suite, label, info, &[1]]);
    let out = t[..L].try_into().expect("L <= 32");
    t.zeroize();
    out
}

/// DHKEM ExtractAndExpand.
fn kem_shared_secret(dh: &[u8; 32], enc: &[u8; 32], pk_r: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let mut prk = labeled_extract(KEM_SUITE, &ZERO_SALT, b"eae_prk", dh);
    let ctx = [&enc[..], &pk_r[..]].concat();
    let ss = labeled_expand::<32>(KEM_SUITE, &prk, b"shared_secret", &ctx);
    prk.zeroize();
    Zeroizing::new(ss)
}

/// KeySchedule for mode_base: the AEAD key and base nonce.
fn key_schedule(shared: &[u8; 32], info: &[u8]) -> (Zeroizing<[u8; 32]>, [u8; 12]) {
    let psk_id_hash = labeled_extract(HPKE_SUITE, &ZERO_SALT, b"psk_id_hash", b"");
    let info_hash = labeled_extract(HPKE_SUITE, &ZERO_SALT, b"info_hash", info);
    let ctx = [&[0u8][..], &psk_id_hash, &info_hash].concat();
    let mut secret = labeled_extract(HPKE_SUITE, shared, b"secret", b"");
    let key = labeled_expand::<32>(HPKE_SUITE, &secret, b"key", &ctx);
    let nonce = labeled_expand::<12>(HPKE_SUITE, &secret, b"base_nonce", &ctx);
    secret.zeroize();
    (Zeroizing::new(key), nonce)
}

fn dh(secret: &StaticSecret, public: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, SealError> {
    let s = secret.diffie_hellman(&PublicKey::from(*public));
    if !s.was_contributory() {
        return Err(SealError::LowOrderKey);
    }
    Ok(Zeroizing::new(s.to_bytes()))
}

/// SealBase(pkR, info, aad, pt) with the ephemeral secret given: returns
/// `enc` and the ciphertext with its tag (sequence number 0).
fn hpke_seal(
    pk_r: &[u8; 32],
    eph: [u8; 32],
    info: &[u8],
    aad: &[u8],
    pt: &[u8],
) -> Result<([u8; 32], Vec<u8>), SealError> {
    let sk_e = StaticSecret::from(eph);
    let enc = PublicKey::from(&sk_e).to_bytes();
    let d = dh(&sk_e, pk_r)?;
    let shared = kem_shared_secret(&d, &enc, pk_r);
    let (key, nonce) = key_schedule(&shared, info);
    let mut ct = pt.to_vec();
    let tag = ChaCha20Poly1305::new(&Key::from(*key))
        .encrypt_inout_detached(&Nonce::from(nonce), aad, ct.as_mut_slice().into())
        .map_err(|_| SealError::WrapDidNotOpen)?;
    ct.extend_from_slice(&tag);
    Ok((enc, ct))
}

/// OpenBase(enc, skR, info, aad, ct) (sequence number 0).
fn hpke_open(
    sk_r: &StaticSecret,
    pk_r: &[u8; 32],
    enc: &[u8; 32],
    info: &[u8],
    aad: &[u8],
    ct: &[u8],
) -> Result<Zeroizing<Vec<u8>>, SealError> {
    let d = dh(sk_r, enc)?;
    let shared = kem_shared_secret(&d, enc, pk_r);
    let (key, nonce) = key_schedule(&shared, info);
    let split = ct
        .len()
        .checked_sub(TAG_LEN)
        .ok_or(SealError::WrapDidNotOpen)?;
    let (body, tag) = ct.split_at(split);
    let tag = Tag::try_from(tag).map_err(|_| SealError::WrapDidNotOpen)?;
    let mut pt = Zeroizing::new(body.to_vec());
    ChaCha20Poly1305::new(&Key::from(*key))
        .decrypt_inout_detached(&Nonce::from(nonce), aad, pt.as_mut_slice().into(), &tag)
        .map_err(|_| SealError::WrapDidNotOpen)?;
    Ok(pt)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests;
