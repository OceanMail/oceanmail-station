// SPDX-License-Identifier: AGPL-3.0-only
//! Tests for `seal`: the RFC 9180 vector, round trips, every refusal of
//! #657 criterion 1, the strict sealed map, overhead, and the reference
//! vectors file (criterion 3).

use super::*;
use crate::omail::{
    Address, Component, Compression, MailInner, MsgId, Outer, MAX_MAIL_OBJECT_BYTES,
};
use std::fmt::Write as _;

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn arr<const N: usize>(s: &str) -> [u8; N] {
    unhex(s).try_into().unwrap()
}

/// SHA-256 of a label: the fixed secrets of the tests and vectors.
fn secret(label: &str) -> [u8; 32] {
    Sha256::digest(label.as_bytes()).into()
}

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
        cc: vec![Address::Internet("herman@example.com".into())],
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
            class: Class::Ordinary,
            dest: "wharf.oceanmail.fyi".into(),
        },
        inner,
    }
}

struct Keys {
    wharf: OpenKey,
    kslw: OpenKey,
    other: OpenKey,
    bddy: SignKey,
}

fn keys() -> Keys {
    Keys {
        wharf: OpenKey::from_secret_bytes(secret("omail lab wharf encryption")),
        kslw: OpenKey::from_secret_bytes(secret("omail lab kslw encryption")),
        other: OpenKey::from_secret_bytes(secret("omail lab other encryption")),
        bddy: SignKey::from_secret_bytes(secret("omail lab bddy signing")),
    }
}

/// A fixed random stream: SHA-256 of a label and a counter.
fn stream(label: &'static str) -> impl FnMut(&mut [u8]) -> Result<(), SealError> {
    let mut n = 0u32;
    move |b: &mut [u8]| {
        for chunk in b.chunks_mut(32) {
            let d = Sha256::new()
                .chain_update(label)
                .chain_update(n.to_be_bytes())
                .finalize();
            chunk.copy_from_slice(&d[..chunk.len()]);
            n += 1;
        }
        Ok(())
    }
}

fn sealed(k: &Keys) -> Vec<u8> {
    seal_with(
        &sample(),
        &k.bddy,
        &[k.wharf.recipient(), k.kslw.recipient()],
        &mut stream("omail 0.1 vector random"),
    )
    .unwrap()
}

fn signers(k: &Keys) -> impl Fn(&KeyId) -> Option<SignerKey> + '_ {
    move |id| (*id == k.bddy.id()).then(|| k.bddy.verifier())
}

/// Split a sealed object into its header and sealed map.
fn parts(b: &[u8]) -> (Vec<u8>, Sealed, [u8; SIG_LEN]) {
    let (_, mut r) = decode_header(b).unwrap();
    let header = b[1..r.pos].to_vec();
    let (s, sig) = Sealed::read(&mut r).unwrap();
    (header, s, sig)
}

/// Rebuild an object from a header and sealed map; re-signed with `by` if
/// given, else with `sig`.
fn build(header: &[u8], s: &Sealed, sig: [u8; SIG_LEN], by: Option<&SignKey>) -> Vec<u8> {
    let sig = by.map_or(sig, |k| k.key.sign(&signed_message(header, s)).to_bytes());
    [&[0x84][..], header, &s.encode(Some(&sig))].concat()
}

// ------------------------------------------------------------------ HPKE

/// RFC 9180 A.2.1: DHKEM(X25519, HKDF-SHA256), HKDF-SHA256,
/// ChaCha20-Poly1305, base mode. Values from the CFRG test-vectors.json.
#[test]
fn hpke_matches_rfc_9180_a_2_1() {
    let info = unhex("4f6465206f6e2061204772656369616e2055726e");
    let sk_e: [u8; 32] = arr("f4ec9b33b792c372c1d2c2063507b684ef925b8c75a42dbcbf57d63ccd381600");
    let pk_e: [u8; 32] = arr("1afa08d3dec047a643885163f1180476fa7ddb54c6a8029ea33f95796bf2ac4a");
    let sk_r: [u8; 32] = arr("8057991eef8f1f1af18f4a9491d16a1ce333f695d4db8e38da75975c4478e0fb");
    let pk_r: [u8; 32] = arr("4310ee97d88cc1f088a5576c77ab0cf5c3ac797f3d95139c6c84b5429c59662a");
    let shared: [u8; 32] = arr("0bbe78490412b4bbea4812666f7916932b828bba79942424abb65244930d69a7");
    let key: [u8; 32] = arr("ad2744de8e17f4ebba575b3f5f5a8fa1f69c2a07f6e7500bc60ca6e3e3ec1c91");
    let base_nonce: [u8; 12] = arr("5c4d98150661b848853b547f");
    let aad = unhex("436f756e742d30");
    let pt = unhex("4265617574792069732074727574682c20747275746820626561757479");
    let ct = unhex(
        "1c5250d8034ec2b784ba2cfd69dbdb8af406cfe3ff938e131f0def8c8b60b4db21993c62ce81883d2dd1b51a28",
    );

    let sk_e_s = StaticSecret::from(sk_e);
    assert_eq!(PublicKey::from(&sk_e_s).to_bytes(), pk_e);
    let d = dh(&sk_e_s, &pk_r).unwrap();
    assert_eq!(*kem_shared_secret(&d, &pk_e, &pk_r), shared);
    let (k, n) = key_schedule(&shared, &info);
    assert_eq!((*k, n), (key, base_nonce));

    let (enc, got) = hpke_seal(&pk_r, sk_e, &info, &aad, &pt).unwrap();
    assert_eq!(enc, pk_e);
    assert_eq!(got, ct);
    let sk_r_s = StaticSecret::from(sk_r);
    assert_eq!(
        *hpke_open(&sk_r_s, &pk_r, &enc, &info, &aad, &ct).unwrap(),
        pt
    );
    // Any other aad or info, or a changed byte, does not open.
    assert!(hpke_open(&sk_r_s, &pk_r, &enc, &info, b"Count-1", &ct).is_err());
    assert!(hpke_open(&sk_r_s, &pk_r, &enc, b"other", &aad, &ct).is_err());
    let mut bad = ct.clone();
    bad[0] ^= 1;
    assert!(hpke_open(&sk_r_s, &pk_r, &enc, &info, &aad, &bad).is_err());
}

#[test]
fn a_low_order_key_is_refused_both_ways() {
    let k = keys();
    // The all-zero point has small order; every DH with it is zero.
    let zero = Recipient::new([0; 32]);
    assert_eq!(
        seal_with(&sample(), &k.bddy, &[zero], &mut stream("x")),
        Err(SealError::LowOrderKey)
    );
    let b = sealed(&k);
    let (header, mut s, _) = parts(&b);
    let i = s.wraps.iter().position(|w| w.kid == k.wharf.id()).unwrap();
    s.wraps[i].enc = [0; 32];
    let b = build(&header, &s, [0; 64], Some(&k.bddy));
    assert_eq!(open(&b, &k.wharf, signers(&k)), Err(SealError::LowOrderKey));
}

// ------------------------------------------------------------ round trip

#[test]
fn each_recipient_opens_the_same_object() {
    let k = keys();
    let b = seal(
        &sample(),
        &k.bddy,
        &[k.wharf.recipient(), k.kslw.recipient()],
    )
    .unwrap();
    for me in [&k.wharf, &k.kslw] {
        let o = open(&b, me, signers(&k)).unwrap();
        assert_eq!(o.object, sample());
        assert_eq!(o.signer, k.bddy.id());
        assert_eq!(o.object.inner.message().unwrap(), MSG);
    }
    // Fresh randomness each time: same object, different bytes.
    let b2 = seal(
        &sample(),
        &k.bddy,
        &[k.wharf.recipient(), k.kslw.recipient()],
    )
    .unwrap();
    assert_ne!(b, b2);
    // The same randomness gives the same bytes, whatever the recipients' order.
    let again = seal_with(
        &sample(),
        &k.bddy,
        &[k.kslw.recipient(), k.wharf.recipient()],
        &mut stream("omail 0.1 vector random"),
    )
    .unwrap();
    assert_eq!(again, sealed(&k));
}

#[test]
fn no_plaintext_is_in_the_sealed_bytes() {
    let k = keys();
    let b = sealed(&k);
    let plain = encode_inner(&sample().inner);
    for needle in [
        &b"joe@bddy"[..],
        b"clark@kslw",
        b"herman@example.com",
        b"<abc@bddy>",
        b"0123456789abcdef",
        b"text/plain",
        &plain[..16],
    ] {
        assert!(!b.windows(needle.len()).any(|w| w == needle), "{needle:?}");
    }
    // The clear outer map is there, as the spec has it.
    assert!(b.windows(19).any(|w| w == b"wharf.oceanmail.fyi"));
}

// -------------------------------------------------- criterion 1 refusals

#[test]
fn only_a_station_it_was_sealed_to_opens_it() {
    let k = keys();
    let b = sealed(&k);
    assert_eq!(
        open(&b, &k.other, signers(&k)),
        Err(SealError::NotSealedToUs)
    );
    // A wrong secret under a recipient's key id: the wrap does not open.
    let impostor = OpenKey {
        id: k.wharf.id(),
        ..OpenKey::from_secret_bytes(secret("omail lab other encryption"))
    };
    assert_eq!(
        open(&b, &impostor, signers(&k)),
        Err(SealError::WrapDidNotOpen)
    );
}

#[test]
fn a_changed_dest_band_or_ciphertext_byte_fails_the_signature() {
    let k = keys();
    let b = sealed(&k);
    let (header, s, sig) = parts(&b);
    assert_eq!(build(&header, &s, sig, None), b);

    // dest: same length, so the CBOR stays well-formed.
    let at = b
        .windows(19)
        .position(|w| w == b"wharf.oceanmail.fyi")
        .unwrap();
    let mut v = b.clone();
    v[at] = b'x';
    assert_eq!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );

    // band: 2 to 0 alone breaks the band/class rule; both band and class
    // to Emergency is a Band 0 object, which is never sealed.
    let band = b
        .windows(5)
        .position(|w| w == [0x64, b'b', b'a', b'n', b'd'])
        .unwrap()
        + 5;
    let mut v = b.clone();
    v[band] = 0x00;
    assert!(matches!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::BadValue {
            field: "band",
            ..
        }))
    ));

    // A ciphertext byte, a key commitment byte, a nonce byte, a wrap byte, the signer's own
    // signature bytes.
    let mut s2 = s.clone();
    s2.ct[3] ^= 0x01;
    assert_eq!(
        open(&build(&header, &s2, sig, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
    let mut s2 = s.clone();
    s2.kc[0] ^= 0x01;
    assert_eq!(
        open(&build(&header, &s2, sig, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
    let mut s2 = s.clone();
    s2.nonce[0] ^= 0x01;
    assert_eq!(
        open(&build(&header, &s2, sig, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
    let mut s2 = s.clone();
    s2.wraps[0].wct[0] ^= 0x01;
    assert_eq!(
        open(&build(&header, &s2, sig, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
    // A wrap removed: the signature covers the list.
    let mut s2 = s.clone();
    s2.wraps.retain(|w| w.kid != k.kslw.id());
    assert_eq!(
        open(&build(&header, &s2, sig, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
    let mut bad = sig;
    bad[10] ^= 0x01;
    assert_eq!(
        open(&build(&header, &s, bad, None), &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
}

#[test]
fn another_signer_or_an_unknown_one_is_refused() {
    let k = keys();
    let b = sealed(&k);
    // The lookup does not know the signer.
    assert_eq!(
        open(&b, &k.wharf, |_| None),
        Err(SealError::UnknownSigner(k.bddy.id()))
    );
    // The lookup returns a key whose id is not the one asked for.
    let mallory = SignKey::from_secret_bytes(secret("omail lab mallory signing"));
    assert_eq!(
        open(&b, &k.wharf, |_| Some(mallory.verifier())),
        Err(SealError::UnknownSigner(k.bddy.id()))
    );
    // Re-signed by another key under the sender's key id.
    let (header, s, _) = parts(&b);
    let forged = build(&header, &s, [0; 64], Some(&mallory));
    assert_eq!(
        open(&forged, &k.wharf, signers(&k)),
        Err(SealError::BadSignature)
    );
}

#[test]
fn the_payload_and_wraps_are_bound_to_the_header_too() {
    // Even a validly signed object fails if its header is not the one the
    // content key and payload were sealed under: the signer cannot move a
    // sealed payload to another dest without sealing it again.
    let k = keys();
    let b = sealed(&k);
    let (_, s, _) = parts(&b);
    let other = encode_header(&Outer {
        class: Class::Ordinary,
        dest: "kslw.oceanmail.fyi".into(),
    });
    let moved = build(&other, &s, [0; 64], Some(&k.bddy));
    assert_eq!(
        open(&moved, &k.wharf, signers(&k)),
        Err(SealError::WrapDidNotOpen)
    );
}

#[test]
fn a_payload_that_does_not_open_is_named() {
    // Sealed by hand with a content key the wraps do not carry.
    let k = keys();
    let b = sealed(&k);
    let (header, mut s, _) = parts(&b);
    let (enc, wct) = hpke_seal(&k.wharf.public, secret("e"), WRAP_INFO, &header, &[9; 32]).unwrap();
    let i = s.wraps.iter().position(|w| w.kid == k.wharf.id()).unwrap();
    s.wraps[i].enc = enc;
    s.wraps[i].wct = wct.try_into().unwrap();
    s.kc = key_commitment(&[9; 32]);
    let v = build(&header, &s, [0; 64], Some(&k.bddy));
    assert_eq!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::PayloadDidNotOpen)
    );
}

/// Station #803: a dishonest sender wraps a different content key for each
/// recipient and signs it all. Whatever `kc` says, no two recipients get
/// past it with different keys.
#[test]
fn recipients_with_different_content_keys_are_refused() {
    let k = keys();
    let (header, mut s, _) = parts(&sealed(&k));
    let ceks = [(&k.wharf, [1u8; 32]), (&k.kslw, [2u8; 32])];
    for (me, cek) in &ceks {
        let (enc, wct) = hpke_seal(&me.public, secret("e"), WRAP_INFO, &header, cek).unwrap();
        let w = s.wraps.iter_mut().find(|w| w.kid == me.id()).unwrap();
        (w.enc, w.wct) = (enc, wct.try_into().unwrap());
    }
    // `kc` as the honest seal left it, and as SHA-256 of some third key.
    for kc in [s.kc, key_commitment(&[3; 32])] {
        s.kc = kc;
        let v = build(&header, &s, [0; 64], Some(&k.bddy));
        for (me, _) in &ceks {
            assert_eq!(
                open(&v, me, signers(&k)),
                Err(SealError::KeyCommitmentMismatch)
            );
        }
    }
    // Committed to one of the two: the other recipient is refused before
    // the payload is touched.
    s.kc = key_commitment(&ceks[0].1);
    let v = build(&header, &s, [0; 64], Some(&k.bddy));
    assert_eq!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::PayloadDidNotOpen)
    );
    assert_eq!(
        open(&v, &k.kslw, signers(&k)),
        Err(SealError::KeyCommitmentMismatch)
    );
}

#[test]
fn the_inner_map_inside_the_seal_is_read_strictly() {
    // A validly sealed and signed payload whose plaintext carries `bcc`.
    let k = keys();
    let mut plain = encode_inner(&sample().inner);
    // Add a "bcc" entry: the map head goes from 9 to 10 entries, and "bcc"
    // sorts after "to" and before "body" by encoded length (3 < 4).
    assert_eq!(plain[0], 0xa9);
    plain[0] = 0xaa;
    let mut r = Reader {
        buf: &plain,
        pos: 1,
    };
    // Past the 2-letter keys ("cc", "to") to the first longer one.
    let cut = loop {
        let start = r.pos;
        if r.text("k").unwrap().len() > 2 {
            break start;
        }
        skip(&mut r);
    };
    let bcc = [vec![0x63], b"bcc".to_vec(), vec![0x80]].concat();
    plain.splice(cut..cut, bcc);
    let header = encode_header(&sample().outer);
    let cek = [5u8; 32];
    let nonce = [6u8; 12];
    let mut ct = plain.clone();
    let tag = ChaCha20Poly1305::new(&Key::from(cek))
        .encrypt_inout_detached(&Nonce::from(nonce), &header, ct.as_mut_slice().into())
        .unwrap();
    ct.extend_from_slice(&tag);
    let (enc, wct) = hpke_seal(&k.wharf.public, secret("e"), WRAP_INFO, &header, &cek).unwrap();
    let s = Sealed {
        ct,
        kc: key_commitment(&cek),
        nonce,
        signer: k.bddy.id(),
        wraps: vec![Wrap {
            kid: k.wharf.id(),
            enc,
            wct: wct.try_into().unwrap(),
        }],
    };
    let v = build(&header, &s, [0; 64], Some(&k.bddy));
    assert_eq!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::BccInSharedInner))
    );
}

fn skip(r: &mut Reader<'_>) {
    use crate::omail::{BYTES, MAP, TEXT, UINT};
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

// ------------------------------------------------------ sealed map form

#[test]
fn the_sealed_map_is_canonical_and_strict() {
    let k = keys();
    let b = sealed(&k);
    let (header, s, sig) = parts(&b);
    let reopen = |s: &Sealed| open(&build(&header, s, sig, None), &k.wharf, signers(&k));

    // Keys in canonical order: "ct", "kc", "sig", "nonce", "wraps",
    // "signer".
    let m = s.encode(Some(&sig));
    assert_eq!(m[0], 0xa6);
    let mut r = Reader { buf: &m, pos: 1 };
    let mut keys_seen = Vec::new();
    for _ in 0..6 {
        keys_seen.push(r.text("k").unwrap().to_string());
        skip(&mut r);
    }
    assert_eq!(keys_seen, ["ct", "kc", "sig", "nonce", "wraps", "signer"]);

    // No wraps, and wraps out of order or repeated.
    let mut s2 = s.clone();
    s2.wraps.clear();
    assert!(matches!(
        reopen(&s2),
        Err(SealError::Format(OmailError::BadValue {
            field: "wraps",
            ..
        }))
    ));
    let mut s2 = s.clone();
    s2.wraps.reverse();
    assert!(matches!(
        reopen(&s2),
        Err(SealError::Format(OmailError::BadValue {
            field: "wraps",
            ..
        }))
    ));
    let mut s2 = s.clone();
    s2.wraps[1] = s2.wraps[0].clone();
    assert!(matches!(
        reopen(&s2),
        Err(SealError::Format(OmailError::BadValue {
            field: "wraps",
            ..
        }))
    ));

    // An unknown key, a missing key, a bcc key, a wrong size, trailing bytes.
    let with_entry = |key: &str, val: &[u8]| {
        let mut m = s.encode(Some(&sig));
        m[0] += 1;
        let mut kv = Vec::new();
        crate::omail::text(&mut kv, key);
        kv.extend_from_slice(val);
        // Shorter keys sort first; put it after the 2- or 3-letter ones.
        let mut r = Reader { buf: &m, pos: 1 };
        let mut at = m.len();
        for _ in 0..6 {
            let start = r.pos;
            let k = r.text("k").unwrap().to_string();
            if (k.len(), k.as_str()) > (key.len(), key) {
                at = start;
                break;
            }
            skip(&mut r);
        }
        m.splice(at..at, kv);
        [&[0x84][..], &header, &m].concat()
    };
    assert!(matches!(
        open(&with_entry("zz", &[0x00]), &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::UnknownKey {
            map: "sealed",
            ..
        }))
    ));
    assert_eq!(
        open(&with_entry("bcc", &[0x80]), &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::BccInSharedInner))
    );
    let mut no_sig = vec![0x84];
    no_sig.extend_from_slice(&header);
    no_sig.extend_from_slice(&s.encode(None));
    assert_eq!(
        open(&no_sig, &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::MissingKey {
            map: "sealed",
            key: "sig"
        }))
    );
    let mut short = s.encode(Some(&sig));
    let at = short
        .windows(6)
        .position(|w| w == [0x65, b'n', b'o', b'n', b'c', b'e'])
        .unwrap();
    assert_eq!(short[at + 6], 0x4c); // bytes(12)
    short[at + 6] = 0x4b;
    short.remove(at + 7);
    assert!(matches!(
        open(
            &[&[0x84][..], &header, &short].concat(),
            &k.wharf,
            signers(&k)
        ),
        Err(SealError::Format(OmailError::BadValue {
            field: "nonce",
            ..
        }))
    ));
    let mut v = b.clone();
    v.push(0);
    assert_eq!(
        open(&v, &k.wharf, signers(&k)),
        Err(SealError::Format(OmailError::TrailingBytes(1)))
    );
    // The plain decoder refuses it as sealed; the plain form is not opened.
    assert_eq!(crate::omail::decode(&b), Err(OmailError::MustBeSealed));
}

#[test]
fn seal_refuses_what_it_must_not_write() {
    let k = keys();
    let mut e = sample();
    e.outer.class = Class::Emergency;
    assert_eq!(
        seal(&e, &k.bddy, &[k.wharf.recipient()]),
        Err(SealError::Format(OmailError::MustNotBeSealed))
    );
    assert_eq!(seal(&sample(), &k.bddy, &[]), Err(SealError::NoRecipients));
    assert_eq!(
        seal(
            &sample(),
            &k.bddy,
            &[k.wharf.recipient(), k.wharf.recipient()]
        ),
        Err(SealError::DuplicateRecipient)
    );
    let many: Vec<Recipient> = (0..=MAX_WRAPS)
        .map(|i| OpenKey::from_secret_bytes(secret(&format!("r{i}"))).recipient())
        .collect();
    assert_eq!(
        seal(&sample(), &k.bddy, &many),
        Err(SealError::TooManyRecipients)
    );
    assert!(seal(&sample(), &k.bddy, &many[..MAX_WRAPS]).is_ok());
    let mut bad = sample();
    bad.outer.dest = "-x".into();
    assert!(matches!(
        seal(&bad, &k.bddy, &[k.wharf.recipient()]),
        Err(SealError::Format(OmailError::BadValue {
            field: "dest",
            ..
        }))
    ));
    let mut big = sample();
    let a = Address::Internet(format!("{}@example.com", "x".repeat(60)));
    big.inner.cc = vec![a; MAX_MAIL_OBJECT_BYTES / 60];
    assert!(matches!(
        seal(&big, &k.bddy, &[k.wharf.recipient()]),
        Err(SealError::Format(OmailError::ObjectTooLarge { .. }))
    ));
}

#[test]
fn debug_never_shows_a_secret() {
    let k = keys();
    let d = format!("{:?} {:?}", k.wharf, k.bddy);
    assert!(d.contains(&hex(&k.wharf.id())), "{d}");
    for s in ["omail lab wharf encryption", "omail lab bddy signing"] {
        assert!(!d.contains(&hex(&secret(s))), "{d}");
    }
}

// --------------------------------------------------------------- overhead

/// ADR-022 asks the implementing PR to measure the overhead: the sealed
/// object less the same object with its inner map in the clear. Each wrap
/// is 94 bytes (array head, 8-byte key id, 32-byte enc, 48-byte wrapped key
/// with tag, each with its head). The rest is 172 bytes for an inner map of
/// 256 to 65,535 bytes: the sealed map's head and keys (27), the
/// ciphertext's own byte-string head (3) and tag (16), the key commitment
/// with its key (37, station #803), the nonce (13), the signer key id (9), the signature (66) and the wraps array head (1).
#[test]
fn overhead_is_172_bytes_plus_94_a_wrap() {
    let k = keys();
    let inner_len = encode_inner(&sample().inner).len();
    assert!((256..65_536).contains(&inner_len));
    let header_len = encode_header(&sample().outer).len();
    let mut rs = Vec::new();
    for n in 1..=4usize {
        rs.push(OpenKey::from_secret_bytes(secret(&format!("r{n}"))).recipient());
        let b = seal(&sample(), &k.bddy, &rs).unwrap();
        assert_eq!(
            b.len() - (1 + header_len + inner_len),
            172 + 94 * n,
            "{n} wraps"
        );
    }
}

// ---------------------------------------------------------------- vectors

const VECTORS: &str = include_str!("../../tests/vectors/omail-0.1-sealed.hex");

/// The vectors file, as this code makes it.
fn vectors_text() -> String {
    let k = keys();
    let mut s = String::new();
    s.push_str(
        "# OMail object 0.1 sealed mail test vectors (oceanmail-station #657).\n\
         # ADR-022 version 1 suite: HPKE base mode DHKEM(X25519, HKDF-SHA256) /\n\
         # HKDF-SHA256 / ChaCha20-Poly1305 wraps, ChaCha20-Poly1305 payload,\n\
         # Ed25519 signature; content key commitment (oceanmail-station #803).\n\
         # Layout: ocp/src/seal.rs module docs.\n\
         # Every secret is SHA-256 of the quoted label. Random bytes are drawn\n\
         # from SHA-256(\"omail 0.1 vector random\" || n), n a 4-byte big-endian\n\
         # counter from 0, one 32-byte block per draw, truncated: the content\n\
         # key, the 12-byte nonce, then one ephemeral X25519 secret per wrap in\n\
         # key id order.\n\
         # Generated by ocp/src/seal/tests.rs (OCP_WRITE_VECTORS=1); do not\n\
         # edit by hand.\n",
    );
    let line = |s: &mut String, k: &str, v: &[u8]| {
        let _ = writeln!(s, "{k} {}", hex(v));
    };
    let _ = writeln!(s, "\nkeys");
    let _ = writeln!(
        s,
        "# wharf encryption secret: \"omail lab wharf encryption\""
    );
    line(&mut s, "wharf_enc_public", &k.wharf.public);
    line(&mut s, "wharf_enc_id", &k.wharf.id());
    let _ = writeln!(s, "# kslw encryption secret: \"omail lab kslw encryption\"");
    line(&mut s, "kslw_enc_public", &k.kslw.public);
    line(&mut s, "kslw_enc_id", &k.kslw.id());
    let _ = writeln!(s, "# bddy signing secret: \"omail lab bddy signing\"");
    line(&mut s, "bddy_sign_public", k.bddy.verifier().key.as_bytes());
    line(&mut s, "bddy_sign_id", &k.bddy.id());

    let b = sealed(&k);
    let _ = writeln!(
        s,
        "\nvector S1\n# Band 2 mail from joe@bddy.oceanmail.fyi to the Wharf, sealed to the\n\
         # Wharf and kslw, signed by bddy. Both open it to the plain inner map."
    );
    line(&mut s, "plain_inner", &encode_inner(&sample().inner));
    line(&mut s, "object", &b);

    let at = b
        .windows(19)
        .position(|w| w == b"wharf.oceanmail.fyi")
        .unwrap();
    let mut v = b.clone();
    v[at] = b'x';
    let _ = writeln!(
        s,
        "\nvector S2\n# S1 with dest changed to xharf.oceanmail.fyi: the signature fails."
    );
    line(&mut s, "object", &v);

    let (header, mut sl, sig) = parts(&b);
    sl.ct[0] ^= 0x01;
    let _ = writeln!(
        s,
        "\nvector S3\n# S1 with bit 0 of ciphertext byte 0 flipped: the signature fails."
    );
    line(&mut s, "object", &build(&header, &sl, sig, None));
    s
}

fn vector(name: &str, key: &str) -> Vec<u8> {
    let mut on = name.is_empty();
    for l in VECTORS.lines() {
        if let Some(v) = l.strip_prefix("vector ") {
            on = v == name;
        } else if l == "keys" {
            on = name.is_empty();
        } else if on {
            if let Some(h) = l.strip_prefix(&format!("{key} ")) {
                return unhex(h);
            }
        }
    }
    panic!("no {key} in vector {name:?}")
}

#[test]
fn vectors_file_is_what_the_sealer_makes() {
    if std::env::var_os("OCP_WRITE_VECTORS").is_some() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/vectors/omail-0.1-sealed.hex"
        );
        std::fs::write(path, vectors_text()).unwrap();
        return;
    }
    assert_eq!(VECTORS, vectors_text());
}

#[test]
fn vectors_open_as_documented() {
    // Only the file and the labelled secrets: no call to `seal`.
    let wharf = OpenKey::from_secret_bytes(secret("omail lab wharf encryption"));
    let kslw = OpenKey::from_secret_bytes(secret("omail lab kslw encryption"));
    assert_eq!(wharf.public.to_vec(), vector("", "wharf_enc_public"));
    assert_eq!(wharf.id().to_vec(), vector("", "wharf_enc_id"));
    assert_eq!(kslw.id().to_vec(), vector("", "kslw_enc_id"));
    let pubkey: [u8; 32] = vector("", "bddy_sign_public").try_into().unwrap();
    let bddy = SignerKey::from_public_bytes(&pubkey).unwrap();
    assert_eq!(bddy.id.to_vec(), vector("", "bddy_sign_id"));
    let lookup = |id: &KeyId| (*id == bddy.id).then(|| bddy.clone());

    let plain = vector("S1", "plain_inner");
    for me in [&wharf, &kslw] {
        let o = open(&vector("S1", "object"), me, lookup).unwrap();
        assert_eq!(encode_inner(&o.object.inner), plain);
        assert_eq!(o.object.outer.dest, "wharf.oceanmail.fyi");
    }
    assert_eq!(
        open(&vector("S2", "object"), &wharf, lookup),
        Err(SealError::BadSignature)
    );
    assert_eq!(
        open(&vector("S3", "object"), &wharf, lookup),
        Err(SealError::BadSignature)
    );
}
