// SPDX-License-Identifier: AGPL-3.0-only
//! OCP 0.3 peer authentication handshake (ADR-026, option B), station #253
//! (slice 1 of #208). The session runs it when both HELLOs list 0.3
//! (station #310); the byte layout is `ocp-draft` §9.
//!
//! The handshake is `Noise_KK_25519_ChaChaPoly_SHA256` (Noise revision 34)
//! with the two documented ADR-026 extensions:
//!
//! ```text
//! prologue = caller HELLO (all fields except e and tag)
//! -> s                       (pre-message: caller link key, from the directory)
//! <- s                       (pre-message: responder link key)
//! -> e, es, ss, MixHash(OFFER), payload tag     (caller HELLO + OFFER turn)
//! <- MixHash(responder HELLO without e and tag), e, ee, se, payload tag
//! Split() -> caller sends with c1, responder sends with c2
//! ```
//!
//! Both payloads are empty, so each "payload tag" is exactly the 16-byte
//! ChaCha20-Poly1305 tag of `EncryptAndHash("")`. `MixHash(x)` is the Noise
//! `MixHash`; with both extension inputs left out the message flow is plain
//! KK, and the tests check that path against the cacophony reference vectors.
//!
//! Caution from ADR-026 §2, which callers must honour when this is wired in:
//! message 1 has no replay protection (Noise §7.7) and is open to key
//! compromise impersonation if the responder's link key leaks. A responder
//! must treat the OFFER as **unauthenticated** until the caller's first
//! transport message verifies with [`Transport::verify`].
//!
//! Primitives are ADR-022's: X25519 (`x25519-dalek`), ChaCha20-Poly1305
//! (`chacha20poly1305`), SHA-256 (`sha2`, already a dependency). HMAC and
//! HKDF are written out here as Noise §4.3 defines them, so no extra crate.
//!
//! Analogy: both boats already hold each other's call sign card from the
//! harbour office. Each shouts a fresh one-time number; only the real boats
//! can turn the two numbers and the two cards into the same secret.

use chacha20poly1305::{
    aead::{AeadInOut, KeyInit},
    ChaCha20Poly1305, Key, Nonce, Tag,
};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

/// Noise protocol name; its bytes seed the handshake hash.
pub const PROTOCOL_NAME: &[u8] = b"Noise_KK_25519_ChaChaPoly_SHA256";
/// X25519 public key length (link key and ephemeral).
pub const KEY_LEN: usize = 32;
/// ChaCha20-Poly1305 tag length: handshake proof tag and per-message tag.
pub const TAG_LEN: usize = 16;

const HASH_LEN: usize = 32;
const BLOCK_LEN: usize = 64;
/// Noise §5.1: nonce 2^64-1 is reserved; reaching it ends the session.
const MAX_NONCE: u64 = u64::MAX;

/// Why a handshake or transport step failed. Every error ends the session
/// (ADR-026 §3: nothing is retried within a session).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    /// A handshake or message tag did not verify: wrong peer key, altered
    /// HELLO/OFFER, replay, or an out-of-order message.
    BadTag,
    /// A Diffie-Hellman result was all zero: the peer sent a low-order
    /// public key. Rejected so that no key is fixed by the peer alone.
    LowOrderKey,
    /// The direction's 2^64-1 message counter is spent.
    NonceExhausted,
    /// An earlier tag or verify on this transport failed, so the session
    /// is over: nothing is tagged or verified after it (ADR-026 §3).
    Closed,
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            AuthError::BadTag => "OCP auth: tag did not verify",
            AuthError::LowOrderKey => "OCP auth: low-order public key",
            AuthError::NonceExhausted => "OCP auth: message counter exhausted",
            AuthError::Closed => "OCP auth: session ended by an earlier tag error",
        })
    }
}

impl std::error::Error for AuthError {}

/// A Station's long-term X25519 OCP link key (ADR-026 §1). Separate from
/// the sealing and TLS keys; its public half is published in the key
/// directory.
#[derive(Clone)]
pub struct LinkKey {
    secret: StaticSecret,
    public: PublicKey,
}

impl LinkKey {
    /// A fresh random link key (OS randomness).
    pub fn generate() -> Self {
        Self::from_secret(StaticSecret::random())
    }

    /// A link key from its 32 secret bytes (as loaded from key storage).
    pub fn from_secret_bytes(bytes: [u8; KEY_LEN]) -> Self {
        Self::from_secret(StaticSecret::from(bytes))
    }

    fn from_secret(secret: StaticSecret) -> Self {
        let public = PublicKey::from(&secret);
        Self { secret, public }
    }

    /// The public half, as published in the key directory.
    pub fn public_bytes(&self) -> [u8; KEY_LEN] {
        self.public.to_bytes()
    }
}

impl std::fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LinkKey")
            .field("public", &hex(self.public.as_bytes()))
            .finish_non_exhaustive()
    }
}

/// What one side adds to its HELLO: the ephemeral public key and the proof
/// tag (ADR-026 §2, about 48 bytes plus the key id).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeMessage {
    /// This side's ephemeral X25519 public key for this session only
    /// ([`KEY_LEN`] bytes); the HELLO's `e` field.
    pub ephemeral: [u8; KEY_LEN],
    /// The proof tag ([`TAG_LEN`] bytes): the AEAD tag that only the holder
    /// of the named link key could make over this HELLO (the caller's also
    /// covers its OFFER); the HELLO's `tag` field. A wrong tag fails the
    /// handshake with an [`AuthError`], and no custody is given.
    pub tag: [u8; TAG_LEN],
}

// ------------------------------------------------------------ ephemerals

#[derive(Clone, Copy)]
enum Side {
    Caller,
    Responder,
}

/// Fixed ephemeral secrets for (caller, responder); `None` = random.
#[cfg(test)]
type FixedPair = (Option<[u8; KEY_LEN]>, Option<[u8; KEY_LEN]>);

#[cfg(test)]
thread_local! {
    /// Test builds only: fixed ephemeral secrets (caller, responder) for
    /// this thread, so a whole 0.3 session is byte-for-byte repeatable and
    /// can be published as a test vector (station #338). Never compiled
    /// into a release build.
    pub(crate) static FIXED_EPHEMERALS: std::cell::Cell<FixedPair> =
        const { std::cell::Cell::new((None, None)) };
}

/// A fresh ephemeral secret from OS randomness (or, in tests, the fixed one
/// set in `FIXED_EPHEMERALS`).
fn fresh_ephemeral(side: Side) -> StaticSecret {
    #[cfg(test)]
    {
        let (c, r) = FIXED_EPHEMERALS.with(std::cell::Cell::get);
        if let Some(b) = match side {
            Side::Caller => c,
            Side::Responder => r,
        } {
            return StaticSecret::from(b);
        }
    }
    let _ = side;
    StaticSecret::random()
}

// ---------------------------------------------------------------- caller

/// Caller side after sending HELLO + OFFER, waiting for the responder.
pub struct CallerHandshake {
    init: Initiator,
}

impl CallerHandshake {
    /// Build message 1 for a call to the Station whose link key is
    /// `responder_key` (from the directory). `caller_hello` is our HELLO
    /// without its `e` and `tag` fields (see
    /// [`crate::wire::HelloAuth::hashed`]); `offer` is the OFFER sent in the
    /// same turnaround.
    pub fn start(
        local: &LinkKey,
        responder_key: &[u8; KEY_LEN],
        caller_hello: &[u8],
        offer: &[u8],
    ) -> Result<(Self, HandshakeMessage), AuthError> {
        Self::start_with_ephemeral(
            local,
            responder_key,
            caller_hello,
            offer,
            fresh_ephemeral(Side::Caller),
        )
    }

    fn start_with_ephemeral(
        local: &LinkKey,
        responder_key: &[u8; KEY_LEN],
        caller_hello: &[u8],
        offer: &[u8],
        e: StaticSecret,
    ) -> Result<(Self, HandshakeMessage), AuthError> {
        let rs = PublicKey::from(*responder_key);
        let mut init = Initiator {
            sym: kk_symmetric(caller_hello, &local.public, &rs),
            s: local.secret.clone(),
            e,
            rs,
        };
        let (ephemeral, ct) = init.write_message_1(Some(offer), &[])?;
        let msg = HandshakeMessage {
            ephemeral,
            tag: tag_from(&ct)?,
        };
        Ok((Self { init }, msg))
    }

    /// Verify message 2 against the responder's HELLO (without its
    /// `e` and `tag` fields). On success the peer has proven it holds the link
    /// key we looked up, and the returned transport tags every later
    /// message.
    pub fn finish(
        self,
        responder_hello: &[u8],
        msg2: &HandshakeMessage,
    ) -> Result<Transport, AuthError> {
        let mut init = self.init;
        init.read_message_2(Some(responder_hello), &msg2.ephemeral, &msg2.tag)?;
        Ok(Transport::from_split(init.sym, true))
    }
}

// ------------------------------------------------------------- responder

/// Responder side after message 1 verified. The OFFER is **not yet
/// authenticated** (see the module docs): no durable change for it until the
/// caller's first transport message verifies.
pub struct ResponderHandshake {
    resp: Responder,
}

impl ResponderHandshake {
    /// Check message 1. `caller_key` is the link key the directory holds for
    /// the Station and key id named in the caller's HELLO; `caller_hello` is
    /// that HELLO without its `e` and `tag` fields.
    pub fn accept(
        local: &LinkKey,
        caller_key: &[u8; KEY_LEN],
        caller_hello: &[u8],
        offer: &[u8],
        msg1: &HandshakeMessage,
    ) -> Result<Self, AuthError> {
        Self::accept_with_ephemeral(
            local,
            caller_key,
            caller_hello,
            offer,
            msg1,
            fresh_ephemeral(Side::Responder),
        )
    }

    fn accept_with_ephemeral(
        local: &LinkKey,
        caller_key: &[u8; KEY_LEN],
        caller_hello: &[u8],
        offer: &[u8],
        msg1: &HandshakeMessage,
        e: StaticSecret,
    ) -> Result<Self, AuthError> {
        let rs = PublicKey::from(*caller_key);
        let mut resp = Responder {
            sym: kk_symmetric(caller_hello, &rs, &local.public),
            s: local.secret.clone(),
            e,
            rs,
            re: None,
        };
        resp.read_message_1(Some(offer), &msg1.ephemeral, &msg1.tag)?;
        Ok(Self { resp })
    }

    /// Build message 2 over our HELLO (without its `e` and `tag` fields).
    pub fn reply(
        mut self,
        responder_hello: &[u8],
    ) -> Result<(Transport, HandshakeMessage), AuthError> {
        let (ephemeral, ct) = self.resp.write_message_2(Some(responder_hello), &[])?;
        let msg = HandshakeMessage {
            ephemeral,
            tag: tag_from(&ct)?,
        };
        Ok((Transport::from_split(self.resp.sym, false), msg))
    }
}

// ------------------------------------------------------------- transport

/// Per-direction keys after `Split()` (ADR-026 §3). Each OCP message gets a
/// 16-byte tag: ChaCha20-Poly1305 over an empty plaintext with the message
/// as associated data and the direction's counter as nonce. The message
/// itself stays readable on air.
///
/// Fails closed (ADR-026 §3: any tag failure ends the session): after the
/// first error from [`Transport::tag`] or [`Transport::verify`], in either
/// direction, every later call returns [`AuthError::Closed`] without
/// touching either key or counter. A caller that ignored an error cannot
/// go on to accept a retried tag or tag another message.
pub struct Transport {
    send: CipherState,
    recv: CipherState,
    handshake_hash: [u8; HASH_LEN],
    closed: bool,
}

impl Transport {
    fn from_split(sym: SymmetricState, is_caller: bool) -> Self {
        let handshake_hash = sym.h;
        let (c1, c2) = sym.split();
        let (send, recv) = if is_caller { (c1, c2) } else { (c2, c1) };
        Self {
            send,
            recv,
            handshake_hash,
            closed: false,
        }
    }

    /// Tag for the next message we send. After any earlier tag or verify
    /// error this returns [`AuthError::Closed`].
    pub fn tag(&mut self, message: &[u8]) -> Result<[u8; TAG_LEN], AuthError> {
        if self.closed {
            return Err(AuthError::Closed);
        }
        let result = self
            .send
            .encrypt_with_ad(message, &[])
            .and_then(|ct| tag_from(&ct));
        self.closed = result.is_err();
        result
    }

    /// Check the tag of the next message received. Any failure ends the
    /// session: this and every later call on the transport fail
    /// ([`AuthError::Closed`]), so no message is accepted after it.
    pub fn verify(&mut self, message: &[u8], tag: &[u8; TAG_LEN]) -> Result<(), AuthError> {
        if self.closed {
            return Err(AuthError::Closed);
        }
        let result = self.recv.decrypt_with_ad(message, tag).map(|_| ());
        self.closed = result.is_err();
        result
    }

    /// The Noise handshake hash: identical on both sides, unique to this
    /// session (channel binding).
    pub fn handshake_hash(&self) -> [u8; HASH_LEN] {
        self.handshake_hash
    }
}

// --------------------------------------------------- Noise KK internals

/// KK with general payloads and optional ADR-026 extension inputs, so the
/// same code runs the reference vectors (no extensions) and the OCP flow.
struct Initiator {
    sym: SymmetricState,
    s: StaticSecret,
    e: StaticSecret,
    rs: PublicKey,
}

impl Initiator {
    /// `-> e, es, ss` [MixHash(extra)] payload. Returns (e, ciphertext).
    fn write_message_1(
        &mut self,
        extra: Option<&[u8]>,
        payload: &[u8],
    ) -> Result<([u8; KEY_LEN], Vec<u8>), AuthError> {
        let e_pub = PublicKey::from(&self.e).to_bytes();
        self.sym.mix_hash(&e_pub);
        self.sym.mix_key(&dh(&self.e, &self.rs)?); // es
        self.sym.mix_key(&dh(&self.s, &self.rs)?); // ss
        if let Some(x) = extra {
            self.sym.mix_hash(x);
        }
        Ok((e_pub, self.sym.encrypt_and_hash(payload)?))
    }

    /// [MixHash(extra)] `<- e, ee, se` payload. Returns the payload.
    fn read_message_2(
        &mut self,
        extra: Option<&[u8]>,
        re: &[u8; KEY_LEN],
        ct: &[u8],
    ) -> Result<Vec<u8>, AuthError> {
        if let Some(x) = extra {
            self.sym.mix_hash(x);
        }
        self.sym.mix_hash(re);
        let re = PublicKey::from(*re);
        self.sym.mix_key(&dh(&self.e, &re)?); // ee
        self.sym.mix_key(&dh(&self.s, &re)?); // se
        self.sym.decrypt_and_hash(ct)
    }
}

struct Responder {
    sym: SymmetricState,
    s: StaticSecret,
    e: StaticSecret,
    rs: PublicKey,
    re: Option<PublicKey>,
}

impl Responder {
    fn read_message_1(
        &mut self,
        extra: Option<&[u8]>,
        re: &[u8; KEY_LEN],
        ct: &[u8],
    ) -> Result<Vec<u8>, AuthError> {
        self.sym.mix_hash(re);
        let re = PublicKey::from(*re);
        self.sym.mix_key(&dh(&self.s, &re)?); // es
        self.sym.mix_key(&dh(&self.s, &self.rs)?); // ss
        if let Some(x) = extra {
            self.sym.mix_hash(x);
        }
        let payload = self.sym.decrypt_and_hash(ct)?;
        self.re = Some(re);
        Ok(payload)
    }

    fn write_message_2(
        &mut self,
        extra: Option<&[u8]>,
        payload: &[u8],
    ) -> Result<([u8; KEY_LEN], Vec<u8>), AuthError> {
        let re = self.re.ok_or(AuthError::BadTag)?;
        if let Some(x) = extra {
            self.sym.mix_hash(x);
        }
        let e_pub = PublicKey::from(&self.e).to_bytes();
        self.sym.mix_hash(&e_pub);
        self.sym.mix_key(&dh(&self.e, &re)?); // ee
        self.sym.mix_key(&dh(&self.e, &self.rs)?); // se
        Ok((e_pub, self.sym.encrypt_and_hash(payload)?))
    }
}

/// InitializeSymmetric, MixHash(prologue), then the KK pre-messages
/// (initiator static, then responder static).
fn kk_symmetric(
    prologue: &[u8],
    initiator_s: &PublicKey,
    responder_s: &PublicKey,
) -> SymmetricState {
    let mut sym = SymmetricState::new(PROTOCOL_NAME);
    sym.mix_hash(prologue);
    sym.mix_hash(initiator_s.as_bytes());
    sym.mix_hash(responder_s.as_bytes());
    sym
}

fn dh(secret: &StaticSecret, public: &PublicKey) -> Result<[u8; KEY_LEN], AuthError> {
    let shared = secret.diffie_hellman(public);
    if !shared.was_contributory() {
        return Err(AuthError::LowOrderKey);
    }
    Ok(shared.to_bytes())
}

fn tag_from(ct: &[u8]) -> Result<[u8; TAG_LEN], AuthError> {
    ct.try_into().map_err(|_| AuthError::BadTag)
}

struct CipherState {
    k: Option<[u8; 32]>,
    n: u64,
}

impl CipherState {
    fn empty() -> Self {
        Self { k: None, n: 0 }
    }

    fn with_key(k: [u8; 32]) -> Self {
        Self { k: Some(k), n: 0 }
    }

    fn nonce(n: u64) -> Nonce {
        let mut b = [0u8; 12];
        b[4..].copy_from_slice(&n.to_le_bytes());
        Nonce::from(b)
    }

    fn encrypt_with_ad(&mut self, ad: &[u8], plaintext: &[u8]) -> Result<Vec<u8>, AuthError> {
        let Some(k) = self.k else {
            return Ok(plaintext.to_vec());
        };
        if self.n == MAX_NONCE {
            return Err(AuthError::NonceExhausted);
        }
        let aead = ChaCha20Poly1305::new(&Key::from(k));
        let mut buf = plaintext.to_vec();
        let tag = aead
            .encrypt_inout_detached(&Self::nonce(self.n), ad, buf.as_mut_slice().into())
            .map_err(|_| AuthError::BadTag)?;
        buf.extend_from_slice(&tag);
        self.n += 1;
        Ok(buf)
    }

    /// Noise DecryptWithAd: on failure the counter does not advance.
    fn decrypt_with_ad(&mut self, ad: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, AuthError> {
        let Some(k) = self.k else {
            return Ok(ciphertext.to_vec());
        };
        if self.n == MAX_NONCE {
            return Err(AuthError::NonceExhausted);
        }
        let split = ciphertext
            .len()
            .checked_sub(TAG_LEN)
            .ok_or(AuthError::BadTag)?;
        let (body, tag) = ciphertext.split_at(split);
        let tag = Tag::try_from(tag).map_err(|_| AuthError::BadTag)?;
        let aead = ChaCha20Poly1305::new(&Key::from(k));
        let mut buf = body.to_vec();
        aead.decrypt_inout_detached(&Self::nonce(self.n), ad, buf.as_mut_slice().into(), &tag)
            .map_err(|_| AuthError::BadTag)?;
        self.n += 1;
        Ok(buf)
    }
}

struct SymmetricState {
    cs: CipherState, // zeroized by its own Drop
    ck: [u8; HASH_LEN],
    h: [u8; HASH_LEN],
}

impl Drop for CipherState {
    fn drop(&mut self) {
        self.k.zeroize();
    }
}

impl Drop for SymmetricState {
    fn drop(&mut self) {
        self.ck.zeroize();
        self.h.zeroize();
    }
}

impl SymmetricState {
    fn new(protocol_name: &[u8]) -> Self {
        let mut h = [0u8; HASH_LEN];
        if protocol_name.len() <= HASH_LEN {
            h[..protocol_name.len()].copy_from_slice(protocol_name);
        } else {
            h = Sha256::digest(protocol_name).into();
        }
        Self {
            cs: CipherState::empty(),
            ck: h,
            h,
        }
    }

    fn mix_hash(&mut self, data: &[u8]) {
        let mut d = Sha256::new();
        d.update(self.h);
        d.update(data);
        self.h = d.finalize().into();
    }

    fn mix_key(&mut self, ikm: &[u8]) {
        let (ck, k) = hkdf2(&self.ck, ikm);
        self.ck = ck;
        self.cs = CipherState::with_key(k);
    }

    fn encrypt_and_hash(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, AuthError> {
        let h = self.h;
        let ct = self.cs.encrypt_with_ad(&h, plaintext)?;
        self.mix_hash(&ct);
        Ok(ct)
    }

    fn decrypt_and_hash(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, AuthError> {
        let h = self.h;
        let pt = self.cs.decrypt_with_ad(&h, ciphertext)?;
        self.mix_hash(ciphertext);
        Ok(pt)
    }

    fn split(&self) -> (CipherState, CipherState) {
        let (k1, k2) = hkdf2(&self.ck, &[]);
        (CipherState::with_key(k1), CipherState::with_key(k2))
    }
}

/// HMAC-SHA256 (RFC 2104), as Noise §4.3 uses it.
pub(crate) fn hmac_sha256(key: &[u8; HASH_LEN], parts: &[&[u8]]) -> [u8; HASH_LEN] {
    let mut block = [0u8; BLOCK_LEN];
    block[..HASH_LEN].copy_from_slice(key);
    let mut ipad = block.map(|b| b ^ 0x36);
    let mut opad = block.map(|b| b ^ 0x5c);
    let mut inner = Sha256::new();
    inner.update(ipad);
    for p in parts {
        inner.update(p);
    }
    let inner: [u8; HASH_LEN] = inner.finalize().into();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    block.zeroize();
    ipad.zeroize();
    opad.zeroize();
    outer.finalize().into()
}

/// Noise HKDF with two outputs (§4.3).
fn hkdf2(ck: &[u8; HASH_LEN], ikm: &[u8]) -> ([u8; HASH_LEN], [u8; HASH_LEN]) {
    let mut temp = hmac_sha256(ck, &[ikm]);
    let o1 = hmac_sha256(&temp, &[&[0x01]]);
    let o2 = hmac_sha256(&temp, &[&o1, &[0x02]]);
    temp.zeroize();
    (o1, o2)
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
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

    fn key32(s: &str) -> [u8; 32] {
        unhex(s).try_into().unwrap()
    }

    fn secret(s: &str) -> StaticSecret {
        StaticSecret::from(key32(s))
    }

    // Reference vector: `Noise_KK_25519_ChaChaPoly_SHA256`, the only KK /
    // 25519 / ChaChaPoly / SHA256 entry in cacophony's `vectors/cacophony.txt`
    // (https://github.com/haskell-cryptography/cacophony, commit 8ee9d41e34a1a596cfa3ab12aa4069ff87dc1247,
    // the Haskell Noise implementation's published test vectors, also used
    // by snow and noise-c). Copied verbatim; init and resp use the same
    // prologue.
    const V_PROLOGUE: &str = "4a6f686e2047616c74";
    const V_INIT_STATIC: &str = "e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1";
    const V_INIT_EPHEMERAL: &str =
        "893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a";
    const V_RESP_STATIC: &str = "4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893";
    const V_RESP_EPHEMERAL: &str =
        "bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b";
    const V_INIT_REMOTE_STATIC: &str =
        "31e0303fd6418d2f8c0e78b91f22e8caed0fbe48656dcf4767e4834f701b8f62";
    const V_RESP_REMOTE_STATIC: &str =
        "6bc3822a2aa7f4e6981d6538692b3cdf3e6df9eea6ed269eb41d93c22757b75a";
    const V_HANDSHAKE_HASH: &str =
        "24c6b51ecb76277140ca018b5985bc9f03de321dae2d34dcae433dafef0131d9";
    const V_MESSAGES: [(&str, &str); 6] = [
        (
            "4c756477696720766f6e204d69736573",
            "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79440177015efc1fe7a37c629af7120a96274e6ab7afcc9261901d0e09ae32a5bb96",
        ),
        (
            "4d757272617920526f746862617264",
            "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f144808843b274d3429adc47ca093ba63ef90f8da89fda108db471dccfa4894aa7b00003",
        ),
        ("462e20412e20486179656b", "966b05bc69ec01b8454d3160a214e6f24a3d884eb31ec2408af63f"),
        ("4361726c204d656e676572", "0ad887fba4f611bbb4afe44ba3556b8164332ca7d5934634d63d80"),
        (
            "4a65616e2d426170746973746520536179",
            "012b28ae646ae7830e2c5472cb023eab071c1db3d8413ec69b513b83832f974c2d",
        ),
        (
            "457567656e2042f6686d20766f6e2042617765726b",
            "bb3e6a48160d9c5971d37f975727294e0d868342db31832e54d07191ab0ca3c3703b5ed3d9",
        ),
    ];

    #[test]
    fn cacophony_kk_vector() {
        let init_s = LinkKey::from_secret_bytes(key32(V_INIT_STATIC));
        let resp_s = LinkKey::from_secret_bytes(key32(V_RESP_STATIC));
        // The vector's remote statics are the publics of the other side's key.
        assert_eq!(init_s.public_bytes(), key32(V_RESP_REMOTE_STATIC));
        assert_eq!(resp_s.public_bytes(), key32(V_INIT_REMOTE_STATIC));
        let prologue = unhex(V_PROLOGUE);

        let mut init = Initiator {
            sym: kk_symmetric(&prologue, &init_s.public, &resp_s.public),
            s: init_s.secret.clone(),
            e: secret(V_INIT_EPHEMERAL),
            rs: resp_s.public,
        };
        let mut resp = Responder {
            sym: kk_symmetric(&prologue, &init_s.public, &resp_s.public),
            s: resp_s.secret.clone(),
            e: secret(V_RESP_EPHEMERAL),
            rs: init_s.public,
            re: None,
        };

        // Message 1: initiator -> responder.
        let (p, c) = V_MESSAGES[0];
        let (e, ct) = init.write_message_1(None, &unhex(p)).unwrap();
        assert_eq!([&e[..], &ct[..]].concat(), unhex(c));
        let got = resp.read_message_1(None, &e, &ct).unwrap();
        assert_eq!(got, unhex(p));

        // Message 2: responder -> initiator.
        let (p, c) = V_MESSAGES[1];
        let (e, ct) = resp.write_message_2(None, &unhex(p)).unwrap();
        assert_eq!([&e[..], &ct[..]].concat(), unhex(c));
        assert_eq!(init.read_message_2(None, &e, &ct).unwrap(), unhex(p));

        assert_eq!(init.sym.h, key32(V_HANDSHAKE_HASH));
        assert_eq!(resp.sym.h, key32(V_HANDSHAKE_HASH));

        // Transport messages alternate, starting with the initiator.
        let mut ti = Transport::from_split(init.sym, true);
        let mut tr = Transport::from_split(resp.sym, false);
        for (i, (p, c)) in V_MESSAGES[2..].iter().enumerate() {
            let (tx, rx) = if i % 2 == 0 {
                (&mut ti, &mut tr)
            } else {
                (&mut tr, &mut ti)
            };
            let ct = tx.send.encrypt_with_ad(&[], &unhex(p)).unwrap();
            assert_eq!(ct, unhex(c), "transport message {}", i + 3);
            assert_eq!(rx.recv.decrypt_with_ad(&[], &ct).unwrap(), unhex(p));
        }
    }

    #[test]
    fn hmac_sha256_rfc4231_case_2_shape() {
        // RFC 4231 test case 2 uses a 4-byte key ("Jefe"); our HMAC takes a
        // 32-byte key (Noise ck), which zero-pads to the same 64-byte block.
        let mut key = [0u8; 32];
        key[..4].copy_from_slice(b"Jefe");
        assert_eq!(
            hmac_sha256(&key, &[b"what do ya want ", b"for nothing?"]).to_vec(),
            unhex("5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843")
        );
    }

    // ---------------------------------------------------- OCP flow

    const CALLER_HELLO: &[u8] = b"HELLO ocp=0.3 station=WKRP key=lk-1";
    const RESP_HELLO: &[u8] = b"HELLO ocp=0.3 station=KBOAT key=lk-7";
    const OFFER: &[u8] = b"OFFER fp=0011223344556677";

    fn keys() -> (LinkKey, LinkKey) {
        (
            LinkKey::from_secret_bytes(key32(V_INIT_STATIC)),
            LinkKey::from_secret_bytes(key32(V_RESP_STATIC)),
        )
    }

    fn handshake() -> (Transport, Transport, HandshakeMessage, HandshakeMessage) {
        let (c, r) = keys();
        let (ch, m1) = CallerHandshake::start_with_ephemeral(
            &c,
            &r.public_bytes(),
            CALLER_HELLO,
            OFFER,
            secret(V_INIT_EPHEMERAL),
        )
        .unwrap();
        let rh = ResponderHandshake::accept_with_ephemeral(
            &r,
            &c.public_bytes(),
            CALLER_HELLO,
            OFFER,
            &m1,
            secret(V_RESP_EPHEMERAL),
        )
        .unwrap();
        let (tr, m2) = rh.reply(RESP_HELLO).unwrap();
        let tc = ch.finish(RESP_HELLO, &m2).unwrap();
        (tc, tr, m1, m2)
    }

    /// Vector for the ADR-026 flow (cacophony keys, the HELLO/OFFER strings
    /// above). No reference Noise library runs the HELLO/OFFER extension, so
    /// these values were cross-checked once against an independent ~30-line
    /// Python implementation on pyca/cryptography 50.0.1 (X25519,
    /// ChaCha20Poly1305, hashlib/hmac SHA-256), quoted in station PR for #253.
    /// Pins the byte layout so later slices cannot change it silently.
    #[test]
    fn ocp_flow_regression_vector() {
        let (mut tc, mut tr, m1, m2) = handshake();
        assert_eq!(
            m1.ephemeral,
            PublicKey::from(&secret(V_INIT_EPHEMERAL)).to_bytes()
        );
        assert_eq!(
            m2.ephemeral,
            PublicKey::from(&secret(V_RESP_EPHEMERAL)).to_bytes()
        );
        assert_eq!(tc.handshake_hash(), tr.handshake_hash());
        let pinned = (hex(&m1.tag), hex(&m2.tag), hex(&tc.handshake_hash()));
        assert_eq!(
            pinned,
            (
                REG_TAG1.to_string(),
                REG_TAG2.to_string(),
                REG_HASH.to_string()
            )
        );
        let t = tc.tag(b"ITEM 1").unwrap();
        assert_eq!(hex(&t), REG_ITEM_TAG);
        tr.verify(b"ITEM 1", &t).unwrap();
    }

    const REG_TAG1: &str = "12de4a2c51f29b88171d6e0ba2329305";
    const REG_TAG2: &str = "d80d0ffc06cfddf4ce6721191a6c9c7a";
    const REG_HASH: &str = "62f10c997240e8ed5a77decf238d1f4ded5efde30a5576e49beb65b147d18406";
    const REG_ITEM_TAG: &str = "333d5a6bb82f5ba80c86d954e651c43e";

    #[test]
    fn random_keys_agree_and_tag_both_ways() {
        let (c, r) = (LinkKey::generate(), LinkKey::generate());
        let (ch, m1) = CallerHandshake::start(&c, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
        let rh =
            ResponderHandshake::accept(&r, &c.public_bytes(), CALLER_HELLO, OFFER, &m1).unwrap();
        let (mut tr, m2) = rh.reply(RESP_HELLO).unwrap();
        let mut tc = ch.finish(RESP_HELLO, &m2).unwrap();
        assert_eq!(tc.handshake_hash(), tr.handshake_hash());
        for i in 0..3u8 {
            let msg = [b'C', i];
            tr.verify(&msg, &tc.tag(&msg).unwrap()).unwrap();
            let msg = [b'R', i];
            tc.verify(&msg, &tr.tag(&msg).unwrap()).unwrap();
        }
    }

    #[test]
    fn message_1_rejected_on_any_change() {
        let (c, r) = keys();
        let imp = LinkKey::generate();
        let (_, m1) = CallerHandshake::start(&c, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
        let accept = |key: &LinkKey, hello: &[u8], offer: &[u8], m: &HandshakeMessage| {
            ResponderHandshake::accept(&r, &key.public_bytes(), hello, offer, m).map(|_| ())
        };
        assert_eq!(accept(&c, CALLER_HELLO, OFFER, &m1), Ok(()));
        // Directory says the caller has a different key (impostor or wrong id).
        assert_eq!(
            accept(&imp, CALLER_HELLO, OFFER, &m1),
            Err(AuthError::BadTag)
        );
        // HELLO or OFFER altered in flight.
        assert_eq!(
            accept(&c, b"HELLO ocp=0.2", OFFER, &m1),
            Err(AuthError::BadTag)
        );
        assert_eq!(
            accept(&c, CALLER_HELLO, b"OFFER fp=ff", &m1),
            Err(AuthError::BadTag)
        );
        // Ephemeral or tag altered.
        let mut m = m1;
        m.ephemeral[0] ^= 1;
        assert_eq!(accept(&c, CALLER_HELLO, OFFER, &m), Err(AuthError::BadTag));
        let mut m = m1;
        m.tag[15] ^= 1;
        assert_eq!(accept(&c, CALLER_HELLO, OFFER, &m), Err(AuthError::BadTag));
        // An impostor without the caller's link key cannot make a message 1
        // that verifies under the caller's directory key.
        let (_, forged) =
            CallerHandshake::start(&imp, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
        assert_eq!(
            accept(&c, CALLER_HELLO, OFFER, &forged),
            Err(AuthError::BadTag)
        );
    }

    #[test]
    fn message_2_rejected_on_any_change() {
        let (c, r) = keys();
        let imp = LinkKey::generate();
        let run = |resp_key: &LinkKey, hello_seen: &[u8], tamper: fn(&mut HandshakeMessage)| {
            let (ch, m1) =
                CallerHandshake::start(&c, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
            // The impostor answers with its own key; it cannot pass message 1
            // checks for r, so it builds its reply as if it were r.
            let rh =
                ResponderHandshake::accept(resp_key, &c.public_bytes(), CALLER_HELLO, OFFER, &m1);
            let mut m2 = match rh {
                Ok(rh) => rh.reply(RESP_HELLO).unwrap().1,
                Err(e) => return Err(e),
            };
            tamper(&mut m2);
            ch.finish(hello_seen, &m2).map(|_| ())
        };
        assert_eq!(run(&r, RESP_HELLO, |_| {}), Ok(()));
        assert_eq!(run(&r, b"HELLO ocp=0.2", |_| {}), Err(AuthError::BadTag));
        assert_eq!(
            run(&r, RESP_HELLO, |m| m.tag[0] ^= 1),
            Err(AuthError::BadTag)
        );
        assert_eq!(
            run(&r, RESP_HELLO, |m| m.ephemeral[3] ^= 1),
            Err(AuthError::BadTag)
        );
        // An impostor responder fails already at message 1 (ss and es use
        // the real responder key).
        assert_eq!(run(&imp, RESP_HELLO, |_| {}), Err(AuthError::BadTag));
    }

    /// ADR-026 §2: a recorded HELLO + OFFER replays and passes message 1,
    /// but the replayer cannot produce the caller's first transport tag,
    /// because the responder's fresh ephemeral changes every later key.
    #[test]
    fn replayed_message_1_fails_at_first_transport_message() {
        let (c, r) = keys();
        let (ch, m1) = CallerHandshake::start(&c, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
        // Original session.
        let rh =
            ResponderHandshake::accept(&r, &c.public_bytes(), CALLER_HELLO, OFFER, &m1).unwrap();
        let (_, m2) = rh.reply(RESP_HELLO).unwrap();
        let mut tc = ch.finish(RESP_HELLO, &m2).unwrap();
        let recorded = (b"WANT none".to_vec(), tc.tag(b"WANT none").unwrap());
        // Replay: message 1 passes (it carries no freshness) ...
        let rh =
            ResponderHandshake::accept(&r, &c.public_bytes(), CALLER_HELLO, OFFER, &m1).unwrap();
        let (mut tr, _) = rh.reply(RESP_HELLO).unwrap();
        // ... but the replayed (or any guessed) first message does not.
        assert_eq!(tr.verify(&recorded.0, &recorded.1), Err(AuthError::BadTag));
        // A guess on another replayed session (this one is closed now).
        let rh =
            ResponderHandshake::accept(&r, &c.public_bytes(), CALLER_HELLO, OFFER, &m1).unwrap();
        let (mut tr, _) = rh.reply(RESP_HELLO).unwrap();
        assert_eq!(
            tr.verify(b"WANT none", &[0u8; TAG_LEN]),
            Err(AuthError::BadTag)
        );
    }

    #[test]
    fn transport_rejects_altered_reordered_and_reflected_messages() {
        // Each case on a fresh session: the first failure closes a transport.
        let (mut tc, mut tr, _, _) = handshake();
        let _t0 = tc.tag(b"ITEM 0").unwrap();
        let t1 = tc.tag(b"ITEM 1").unwrap();
        // Out of order: message 1's tag is checked at counter 0.
        assert_eq!(tr.verify(b"ITEM 1", &t1), Err(AuthError::BadTag));

        let (mut tc, mut tr, _, _) = handshake();
        let t0 = tc.tag(b"ITEM 0").unwrap();
        // Altered message.
        assert_eq!(tr.verify(b"ITEM 9", &t0), Err(AuthError::BadTag));

        let (mut tc, mut tr, _, _) = handshake();
        let t0 = tc.tag(b"ITEM 0").unwrap();
        let t1 = tc.tag(b"ITEM 1").unwrap();
        tr.verify(b"ITEM 0", &t0).unwrap();
        // Replay of message 0 at counter 1.
        assert_eq!(tr.verify(b"ITEM 0", &t0), Err(AuthError::BadTag));
        assert_eq!(tr.verify(b"ITEM 1", &t1), Err(AuthError::Closed));

        // Reflection: a caller tag sent back to the caller fails (own key per direction).
        let (mut tc, _, _, _) = handshake();
        let t2 = tc.tag(b"ITEM 2").unwrap();
        assert_eq!(tc.verify(b"ITEM 2", &t2), Err(AuthError::BadTag));
    }

    /// ADR-026 §3: a bad tag ends the session. The correct tag for the same
    /// message and counter is refused after it, and so is any later one.
    #[test]
    fn a_bad_tag_then_the_correct_tag_is_refused() {
        let (mut tc, mut tr, _, _) = handshake();
        let t0 = tc.tag(b"ITEM 0").unwrap();
        let t1 = tc.tag(b"ITEM 1").unwrap();
        let mut forged = t0;
        forged[0] ^= 1;
        assert_eq!(tr.verify(b"ITEM 0", &forged), Err(AuthError::BadTag));
        assert_eq!(tr.verify(b"ITEM 0", &t0), Err(AuthError::Closed));
        assert_eq!(tr.verify(b"ITEM 1", &t1), Err(AuthError::Closed));
        // The keys and counters were not touched after the failure.
        assert_eq!(tr.recv.n, 0);
        assert_eq!(tr.send.n, 0);
    }

    /// ADR-026 §3: after a receive failure nothing more is tagged, so a
    /// side that ignored the error cannot answer under the session's keys.
    #[test]
    fn tag_after_a_receive_failure_is_refused() {
        let (mut tc, mut tr, _, _) = handshake();
        assert_eq!(
            tr.verify(b"WANT none", &[0u8; TAG_LEN]),
            Err(AuthError::BadTag)
        );
        assert_eq!(tr.tag(b"ITEM 0"), Err(AuthError::Closed));
        assert_eq!(tr.send.n, 0, "no counter spent on a refused tag");
        // The other side is unaffected: it is its own transport.
        tc.tag(b"WANT none").unwrap();
    }

    /// A send-side error (counter spent) closes the receive side too.
    #[test]
    fn a_tag_error_closes_verify_too() {
        let (mut tc, mut tr, _, _) = handshake();
        let t0 = tr.tag(b"ITEM 0").unwrap();
        tc.send.n = MAX_NONCE;
        assert_eq!(tc.tag(b"x"), Err(AuthError::NonceExhausted));
        assert_eq!(tc.verify(b"ITEM 0", &t0), Err(AuthError::Closed));
        assert_eq!(tc.tag(b"x"), Err(AuthError::Closed));
    }

    #[test]
    fn nonce_exhaustion_is_an_error() {
        let (mut tc, mut tr, _, _) = handshake();
        tc.send.n = MAX_NONCE;
        assert_eq!(tc.tag(b"x"), Err(AuthError::NonceExhausted));
        tr.recv.n = MAX_NONCE;
        assert_eq!(
            tr.verify(b"x", &[0; TAG_LEN]),
            Err(AuthError::NonceExhausted)
        );
    }

    #[test]
    fn low_order_ephemeral_is_rejected() {
        let (c, r) = keys();
        // The all-zero point has small order; every DH with it is zero.
        let m1 = HandshakeMessage {
            ephemeral: [0u8; KEY_LEN],
            tag: [0u8; TAG_LEN],
        };
        assert_eq!(
            ResponderHandshake::accept(&r, &c.public_bytes(), CALLER_HELLO, OFFER, &m1).map(|_| ()),
            Err(AuthError::LowOrderKey)
        );
        let (ch, _) = CallerHandshake::start(&c, &r.public_bytes(), CALLER_HELLO, OFFER).unwrap();
        let m2 = HandshakeMessage {
            ephemeral: [0u8; KEY_LEN],
            tag: [0u8; TAG_LEN],
        };
        assert_eq!(
            ch.finish(RESP_HELLO, &m2).map(|_| ()),
            Err(AuthError::LowOrderKey)
        );
    }

    #[test]
    fn debug_does_not_print_secret() {
        let k = LinkKey::from_secret_bytes(key32(V_INIT_STATIC));
        let s = format!("{k:?}");
        assert!(!s.contains(V_INIT_STATIC), "{s}");
        assert!(s.contains(&hex(&k.public_bytes())));
    }
}
