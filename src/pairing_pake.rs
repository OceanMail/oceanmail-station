//! SPAKE2 (RFC 9382) for device pairing (station #782).
//!
//! The one-time pairing code never crosses the network. The device and the
//! Station each blind a fresh point with a scalar derived from the code, and
//! both derive the same keys only if they used the same code. Each side
//! proves it with a confirmation MAC over the transcript, which also binds
//! the device's Ed25519 public key (`A`), the SHA-256 of the Station CA the
//! device received (`B`), and the pairing id and label (the AAD). A relay
//! that shows the device another CA, or a guess of the code, gives keys that
//! do not match, and the Station counts the failed confirmation.
//!
//! Suite: edwards25519, SHA-256, HKDF-SHA256, HMAC-SHA256, with the
//! edwards25519 `M` and `N` of RFC 9382 section 4. The test vectors in
//! `tests/vectors/pairing/spake2.json` come from an independent
//! implementation (`spake2.mjs` beside them) and are the contract the
//! Desktop's implementation is tested against too.
//!
//! HMAC and HKDF are written here over `sha2` (RFC 2104, RFC 5869): the
//! dependency policy (ADR-028) allowed this exchange without a new crate.

use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
pub use curve25519_dalek::scalar::Scalar;
use sha2::{Digest, Sha256, Sha512};
use subtle::ConstantTimeEq;

/// Context string: the code's scalar and the AAD start with it.
pub const CONTEXT: &str = "oceanmail-pairing-1";

/// RFC 9382 section 4, edwards25519 `M`.
const M: [u8; 32] = [
    0xd0, 0x48, 0x03, 0x2c, 0x6e, 0xa0, 0xb6, 0xd6, 0x97, 0xdd, 0xc2, 0xe8, 0x6b, 0xda, 0x85, 0xa3,
    0x3a, 0xda, 0xc9, 0x20, 0xf1, 0xbf, 0x18, 0xe1, 0xb0, 0xc6, 0xd1, 0x66, 0xa5, 0xce, 0xcd, 0xaf,
];
/// RFC 9382 section 4, edwards25519 `N`.
const N: [u8; 32] = [
    0xd3, 0xbf, 0xb5, 0x18, 0xf4, 0x4f, 0x34, 0x30, 0xf2, 0x9d, 0x0c, 0x92, 0xaf, 0x50, 0x38, 0x65,
    0xa1, 0xed, 0x32, 0x81, 0xdc, 0x69, 0xb3, 0x5d, 0xd8, 0x68, 0xba, 0x85, 0xf8, 0x86, 0xc4, 0xab,
];

fn constant(bytes: &[u8; 32]) -> EdwardsPoint {
    decode_point(bytes).expect("RFC 9382 constant is a valid point")
}

/// A peer's point, or `None` for anything a peer must not send: a
/// non-canonical encoding, a value off the curve, the identity, or a point
/// outside the prime-order group.
pub fn decode_point(bytes: &[u8; 32]) -> Option<EdwardsPoint> {
    CompressedEdwardsY(*bytes).decompress_nist_full()
}

/// `w`: SHA-512(`oceanmail-pairing-1`, a zero byte, the normalized code),
/// read as a big-endian number, modulo the group order. The code is random,
/// single use and lives minutes, and the exchange allows no offline test of
/// a guess, so no memory-hard function is needed.
pub fn code_scalar(normalized_code: &str) -> Scalar {
    let mut hash = Sha512::new();
    hash.update(CONTEXT.as_bytes());
    hash.update([0u8]);
    hash.update(normalized_code.as_bytes());
    let mut wide: [u8; 64] = hash.finalize().into();
    wide.reverse();
    Scalar::from_bytes_mod_order_wide(&wide)
}

/// A scalar as the 32 big-endian bytes the transcript uses.
pub fn scalar_be(scalar: &Scalar) -> [u8; 32] {
    let mut bytes = scalar.to_bytes();
    bytes.reverse();
    bytes
}

/// A scalar from its 32 big-endian bytes, if canonical.
pub fn scalar_from_be(bytes: &[u8; 32]) -> Option<Scalar> {
    let mut le = *bytes;
    le.reverse();
    Option::from(Scalar::from_canonical_bytes(le))
}

/// A fresh secret scalar from the operating system's random source.
pub fn random_scalar() -> Scalar {
    let mut wide = [0u8; 64];
    getrandom::fill(&mut wide).expect("operating system random source");
    Scalar::from_bytes_mod_order_wide(&wide)
}

fn length_prefixed(out: &mut Vec<u8>, part: &[u8]) {
    out.extend_from_slice(&(part.len() as u64).to_le_bytes());
    out.extend_from_slice(part);
}

/// The AAD: the context, the pairing id and the label, each with its 8-byte
/// little-endian length in front.
pub fn aad(pairing_id: &str, label: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for part in [CONTEXT, pairing_id, label] {
        length_prefixed(&mut out, part.as_bytes());
    }
    out
}

/// Which side of the exchange: the device sends `pA` (blinded with `M`), the
/// Station `pB` (blinded with `N`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Device,
    Station,
}

impl Role {
    fn own_blind(self) -> EdwardsPoint {
        constant(match self {
            Role::Device => &M,
            Role::Station => &N,
        })
    }

    fn peer_blind(self) -> EdwardsPoint {
        constant(match self {
            Role::Device => &N,
            Role::Station => &M,
        })
    }
}

/// This side's share: `secret·G + w·(M or N)`.
pub fn share(role: Role, secret: &Scalar, w: &Scalar) -> [u8; 32] {
    (EdwardsPoint::mul_base(secret) + w * role.own_blind())
        .compress()
        .to_bytes()
}

/// `K = h·secret·(peer − w·(N or M))`, encoded.
pub fn shared_point(role: Role, secret: &Scalar, w: &Scalar, peer: &EdwardsPoint) -> [u8; 32] {
    (secret * (peer - w * role.peer_blind()))
        .mul_by_cofactor()
        .compress()
        .to_bytes()
}

/// What both sides derive from the transcript (RFC 9382 section 4).
#[derive(Clone)]
pub struct Keys {
    /// The shared secret. Pairing uses only the confirmations.
    pub ke: [u8; 16],
    pub ka: [u8; 16],
    pub kc_a: [u8; 16],
    pub kc_b: [u8; 16],
    /// The device's confirmation, sent first.
    pub c_a: [u8; 32],
    /// The Station's confirmation, sent only after `c_a` checks out.
    pub c_b: [u8; 32],
}

/// The transcript TT: `A`, `B`, `pA`, `pB`, `K` and `w`, each length
/// prefixed.
pub fn transcript(
    device_key: &[u8; 32],
    ca_sha256: &[u8; 32],
    p_a: &[u8; 32],
    p_b: &[u8; 32],
    k: &[u8; 32],
    w: &Scalar,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(6 * 40);
    for part in [device_key, ca_sha256, p_a, p_b, k, &scalar_be(w)] {
        length_prefixed(&mut out, part);
    }
    out
}

/// The key schedule over a transcript and the AAD.
pub fn schedule(transcript: &[u8], aad: &[u8]) -> Keys {
    let hash: [u8; 32] = Sha256::digest(transcript).into();
    let mut ke = [0u8; 16];
    let mut ka = [0u8; 16];
    ke.copy_from_slice(&hash[..16]);
    ka.copy_from_slice(&hash[16..]);
    let mut info = b"ConfirmationKeys".to_vec();
    info.extend_from_slice(aad);
    let kc = hkdf_sha256_32(&[], &ka, &info);
    let mut kc_a = [0u8; 16];
    let mut kc_b = [0u8; 16];
    kc_a.copy_from_slice(&kc[..16]);
    kc_b.copy_from_slice(&kc[16..]);
    Keys {
        ke,
        ka,
        c_a: hmac_sha256(&kc_a, transcript),
        c_b: hmac_sha256(&kc_b, transcript),
        kc_a,
        kc_b,
    }
}

/// Everything one side needs once it has the peer's share.
pub struct Exchange<'a> {
    pub role: Role,
    pub secret: &'a Scalar,
    pub w: &'a Scalar,
    pub device_key: &'a [u8; 32],
    pub ca_sha256: &'a [u8; 32],
    pub p_a: &'a [u8; 32],
    pub p_b: &'a [u8; 32],
    pub aad: &'a [u8],
}

impl Exchange<'_> {
    /// The keys, or `None` if the peer's share is a refused point.
    pub fn keys(&self) -> Option<Keys> {
        let peer = decode_point(match self.role {
            Role::Device => self.p_b,
            Role::Station => self.p_a,
        })?;
        let k = shared_point(self.role, self.secret, self.w, &peer);
        Some(schedule(
            &transcript(
                self.device_key,
                self.ca_sha256,
                self.p_a,
                self.p_b,
                &k,
                self.w,
            ),
            self.aad,
        ))
    }
}

/// Constant-time comparison of two confirmations.
pub fn confirmation_matches(expected: &[u8; 32], received: &[u8; 32]) -> bool {
    bool::from(expected.ct_eq(received))
}

const BLOCK: usize = 64;

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|b| b ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// HKDF-SHA256 (RFC 5869) with 32 bytes of output: one expand block.
pub fn hkdf_sha256_32(salt: &[u8], ikm: &[u8], info: &[u8]) -> [u8; 32] {
    let salt: &[u8] = if salt.is_empty() { &[0u8; 32] } else { salt };
    let prk = hmac_sha256(salt, ikm);
    let mut input = info.to_vec();
    input.push(1);
    hmac_sha256(&prk, &input)
}

#[cfg(test)]
mod tests;
