use super::*;
use serde_json::Value;

fn unhex(value: &str) -> Vec<u8> {
    (0..value.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&value[i..i + 2], 16).unwrap())
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn b32(value: &Value) -> [u8; 32] {
    unhex(value.as_str().unwrap()).try_into().unwrap()
}

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../tests/vectors/pairing/spake2.json")).unwrap()
}

fn normalized(code: &str) -> String {
    crate::devices::normalize_code(code).unwrap()
}

/// Each vector, both sides: every intermediate value the contract file has,
/// and whether the two confirmations agree.
#[test]
fn reproduces_the_contract_vectors() {
    let all = vectors();
    assert_eq!(all["suite"], "SPAKE2-edwards25519-SHA256-HKDF-HMAC");
    let list = all["vectors"].as_array().unwrap();
    assert_eq!(list.len(), 4);
    for v in list {
        let name = v["name"].as_str().unwrap();
        let device_key = b32(&v["device_public_key"]);
        let pairing_id = v["pairing_id"].as_str().unwrap();
        let label = v["label"].as_str().unwrap();
        let aad = aad(pairing_id, label);
        assert_eq!(hex(&aad), v["aad"], "{name}: aad");
        let (p_a, p_b) = (b32(&v["pA"]), b32(&v["pB"]));
        let mut confirmations = Vec::new();
        for (role, side, code) in [
            (Role::Device, &v["device"], &v["code_typed"]),
            (Role::Station, &v["station"], &v["code_shown"]),
        ] {
            let secret = Option::<Scalar>::from(Scalar::from_canonical_bytes(b32(
                &side["secret_scalar_le"]
            )))
            .unwrap();
            let w = code_scalar(&normalized(code.as_str().unwrap()));
            assert_eq!(hex(&scalar_be(&w)), side["w_be"], "{name}: w");
            assert_eq!(scalar_from_be(&scalar_be(&w)), Some(w));
            let own = share(role, &secret, &w);
            assert_eq!(own, if role == Role::Device { p_a } else { p_b }, "{name}");
            let ca = b32(&side["ca_sha256"]);
            let peer = decode_point(if role == Role::Device { &p_b } else { &p_a }).unwrap();
            let k = shared_point(role, &secret, &w, &peer);
            assert_eq!(hex(&k), side["K"], "{name}: K");
            let tt = transcript(&device_key, &ca, &p_a, &p_b, &k, &w);
            assert_eq!(hex(&tt), side["TT"], "{name}: TT");
            let keys = Exchange {
                role,
                secret: &secret,
                w: &w,
                device_key: &device_key,
                ca_sha256: &ca,
                p_a: &p_a,
                p_b: &p_b,
                aad: &aad,
            }
            .keys()
            .unwrap();
            for (field, got) in [
                ("Ke", &keys.ke[..]),
                ("Ka", &keys.ka[..]),
                ("KcA", &keys.kc_a[..]),
                ("KcB", &keys.kc_b[..]),
                ("cA", &keys.c_a[..]),
                ("cB", &keys.c_b[..]),
            ] {
                assert_eq!(hex(got), side[field], "{name}: {field}");
            }
            confirmations.push((keys.c_a, keys.c_b));
        }
        let agree = confirmation_matches(&confirmations[0].0, &confirmations[1].0)
            && confirmation_matches(&confirmations[0].1, &confirmations[1].1);
        assert_eq!(agree, v["pairs"].as_bool().unwrap(), "{name}");
    }
}

#[test]
fn refuses_the_contract_points() {
    let all = vectors();
    let refused = all["refused_points"].as_array().unwrap();
    assert_eq!(refused.len(), 7);
    for point in refused {
        assert!(decode_point(&b32(point)).is_none(), "{point}");
    }
    // The constants themselves, and a fresh share, are accepted.
    assert!(decode_point(&M).is_some() && decode_point(&N).is_some());
    let w = code_scalar("7K3QW9XH2M");
    assert!(decode_point(&share(Role::Device, &random_scalar(), &w)).is_some());
}

/// RFC 4231 test cases 1, 2 and 6 (a key longer than a block).
#[test]
fn hmac_sha256_matches_rfc_4231() {
    assert_eq!(
        hex(&hmac_sha256(&[0x0b; 20], b"Hi There")),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
    assert_eq!(
        hex(&hmac_sha256(
            &[0xaa; 131],
            b"Test Using Larger Than Block-Size Key - Hash Key First"
        )),
        "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
    );
}

/// RFC 5869 test cases 1 and 3 (no salt), first 32 bytes of output.
#[test]
fn hkdf_sha256_matches_rfc_5869() {
    let ikm = [0x0b; 22];
    assert_eq!(
        hex(&hkdf_sha256_32(
            &unhex("000102030405060708090a0b0c"),
            &ikm,
            &unhex("f0f1f2f3f4f5f6f7f8f9")
        )),
        "3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf"
    );
    assert_eq!(
        hex(&hkdf_sha256_32(&[], &ikm, &[])),
        "8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d"
    );
}
