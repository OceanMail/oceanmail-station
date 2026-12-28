//! Station #782: pairing by SPAKE2, the code never sent.

use super::*;
use ed25519_dalek::SigningKey;
use std::net::Ipv4Addr;

const STATION_CA: [u8; 32] = [0x5a; 32];
const FAKE_CA: [u8; 32] = [0xfa; 32];

fn setup() -> (PathBuf, PathBuf, DeviceRegistry) {
    let root = std::env::temp_dir().join(format!("oceanmail-exchange-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let db = root.join("station.db");
    let registry = DeviceRegistry::new(db.clone(), "station-a".into()).unwrap();
    (root, db, registry)
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn from(last: u8) -> PairOrigin {
    PairOrigin::network(
        ListenerKind::LanTls,
        IpAddr::V4(Ipv4Addr::new(192, 168, 1, last)),
    )
}

fn failures(reg: &DeviceRegistry) -> usize {
    reg.lock().pair_failures.len()
}

/// What a device holds between the two steps.
struct Device {
    key: [u8; 32],
    secret: pake::Scalar,
    w: pake::Scalar,
    p_a: [u8; 32],
    label: String,
}

impl Device {
    fn new(seed: u8, typed: &str, label: &str) -> Self {
        let w = pake::code_scalar(&normalize_code(typed).unwrap());
        let secret = pake::random_scalar();
        Self {
            key: key(seed).verifying_key().to_bytes(),
            p_a: pake::share(pake::Role::Device, &secret, &w),
            secret,
            w,
            label: label.to_string(),
        }
    }

    fn start(
        &self,
        reg: &DeviceRegistry,
        origin: PairOrigin,
        slot: &str,
        now: i64,
    ) -> Result<ExchangeStarted, PairError> {
        reg.pair_start(
            origin,
            slot,
            &hex(&self.key),
            &self.label,
            &hex(&self.p_a),
            &STATION_CA,
            now,
        )
    }

    /// The device's keys, with the CA it was shown.
    fn keys(&self, started: &ExchangeStarted, ca: &[u8; 32]) -> pake::Keys {
        pake::Exchange {
            role: pake::Role::Device,
            secret: &self.secret,
            w: &self.w,
            device_key: &self.key,
            ca_sha256: ca,
            p_a: &self.p_a,
            p_b: &unhex(&started.p_b).unwrap(),
            aad: &pake::aad(&started.pairing_id, &self.label),
        }
        .keys()
        .unwrap()
    }
}

/// Start and finish, the device seeing `ca`. On success the Station's `cB`
/// must be the one the device expects.
fn exchange(
    reg: &DeviceRegistry,
    origin: PairOrigin,
    device: &Device,
    code: &str,
    ca: &[u8; 32],
    now: i64,
) -> Result<DeviceRecord, PairError> {
    let slot = &normalize_code(code).unwrap()[..2];
    let started = device.start(reg, origin, slot, now)?;
    let keys = device.keys(&started, ca);
    let (paired, c_b) = reg.pair_finish(origin, &started.exchange_id, &hex(&keys.c_a), now)?;
    assert_eq!(c_b, keys.c_b, "the Station proves the code back");
    Ok(paired)
}

#[test]
fn the_exchange_pairs_and_resumes_without_the_code_being_sent() {
    let (root, db, reg) = setup();
    let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let device = Device::new(1, &code.code, " Nav computer ");
    let paired = exchange(&reg, from(5), &device, &code.code, &STATION_CA, 101).unwrap();
    assert!(paired.waiting());
    assert_eq!(paired.label, "Nav computer");
    let detail: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT detail FROM device_events WHERE event_type = 'device_paired'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(detail.contains("\"method\":\"spake2\""), "{detail}");

    // Station #146: the answer was lost; the same key and code run a new
    // exchange and get the same device.
    let again = Device::new(1, &code.code, "Nav computer");
    let resumed = exchange(&reg, from(5), &again, &code.code, &STATION_CA, 150).unwrap();
    assert_eq!(resumed.device_id, paired.device_id);
    // Another key with the used code is refused, and counted.
    let other = Device::new(2, &code.code, "Other");
    assert_eq!(
        exchange(&reg, from(5), &other, &code.code, &STATION_CA, 151).unwrap_err(),
        PairError::Rejected
    );
    assert_eq!(failures(&reg), 1);

    // When the code's lifetime is over, its scalar is gone too.
    assert_eq!(
        exchange(&reg, from(5), &again, &code.code, &STATION_CA, 100 + 300).unwrap_err(),
        PairError::Rejected
    );
    let kept: String = Connection::open(&db)
        .unwrap()
        .query_row("SELECT code_w FROM device_pairing_codes", [], |r| r.get(0))
        .unwrap();
    assert_eq!(kept, "");
    let _ = std::fs::remove_dir_all(root);
}

/// AC 2: a relay that shows the device its own CA gets nowhere, a wrong
/// code fails, and each counts toward the cap. Neither gets the Station's
/// confirmation, and the code still pairs the right device afterwards.
#[test]
fn a_relay_or_a_wrong_code_fails_and_counts() {
    let (root, db, reg) = setup();
    let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let normalized = normalize_code(&code.code).unwrap();

    // The relay: the device saw FAKE_CA; the Station binds its own.
    let relayed = Device::new(1, &code.code, "Nav computer");
    assert_eq!(
        exchange(&reg, from(5), &relayed, &code.code, &FAKE_CA, 101).unwrap_err(),
        PairError::Rejected
    );
    assert_eq!(failures(&reg), 1);

    // A wrong code with the right slot: the last character changed.
    let last = normalized.as_bytes()[9];
    let wrong_last = *CODE_ALPHABET.iter().find(|c| **c != last).unwrap() as char;
    let wrong = format!("{}{}", &normalized[..9], wrong_last);
    let guesser = Device::new(2, &wrong, "Guess");
    assert_eq!(
        exchange(&reg, from(6), &guesser, &wrong, &STATION_CA, 102).unwrap_err(),
        PairError::Rejected
    );
    assert_eq!(failures(&reg), 2);

    // An exchange takes one cA: the right one after a wrong one is too late.
    let device = Device::new(1, &code.code, "Nav computer");
    let started = device.start(&reg, from(5), &normalized[..2], 103).unwrap();
    let keys = device.keys(&started, &STATION_CA);
    let mut bad = keys.c_a;
    bad[0] ^= 1;
    assert_eq!(
        reg.pair_finish(from(5), &started.exchange_id, &hex(&bad), 103)
            .unwrap_err(),
        PairError::Rejected
    );
    assert_eq!(
        reg.pair_finish(from(5), &started.exchange_id, &hex(&keys.c_a), 103)
            .unwrap_err(),
        PairError::Rejected
    );
    assert_eq!(failures(&reg), 4);

    // Nothing was paired, and the code still works for the right device.
    assert!(list_devices(&db).unwrap().is_empty());
    assert_eq!(events(&db, "device_paired"), 0);
    exchange(&reg, from(5), &device, &code.code, &STATION_CA, 104).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

fn events(db: &Path, event_type: &str) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM device_events WHERE event_type = ?1",
            params![event_type],
            |row| row.get(0),
        )
        .unwrap()
}

/// An unknown slot, a slot no code could have and each refused point of the
/// contract file count, with the same refusal. A malformed key or label is
/// a bad request, not a guess.
#[test]
fn unknown_slots_and_refused_points_count() {
    let (root, db, reg) = setup();
    let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let slot = normalize_code(&code.code).unwrap()[..2].to_string();
    let other_slot = ["00", "01"].into_iter().find(|s| *s != slot).unwrap();
    let device = Device::new(1, &code.code, "a");
    let start = |slot: &str, p_a: &str| {
        reg.pair_start(from(7), slot, &hex(&device.key), "a", p_a, &STATION_CA, 101)
            .map(|_| ())
    };
    assert_eq!(
        start(other_slot, &hex(&device.p_a)),
        Err(PairError::Rejected)
    );
    assert_eq!(start("I1", &hex(&device.p_a)), Err(PairError::Rejected));
    let vectors: serde_json::Value =
        serde_json::from_str(include_str!("../../tests/vectors/pairing/spake2.json")).unwrap();
    let refused = vectors["refused_points"].as_array().unwrap();
    for point in refused {
        assert_eq!(
            start(&slot, point.as_str().unwrap()),
            Err(PairError::Rejected)
        );
    }
    assert_eq!(start(&slot, "zz"), Err(PairError::Rejected));
    assert_eq!(failures(&reg), 2 + refused.len() + 1);
    // The slot is case-insensitive, like the code.
    assert_eq!(start(&slot.to_ascii_lowercase(), &hex(&device.p_a)), Ok(()));
    assert_eq!(
        reg.pair_start(
            from(7),
            &slot,
            "00",
            "a",
            &hex(&device.p_a),
            &STATION_CA,
            101
        )
        .unwrap_err(),
        PairError::Invalid
    );
    assert_eq!(failures(&reg), 2 + refused.len() + 1);
    let _ = std::fs::remove_dir_all(root);
}

/// Q78's cap holds for the exchange: a locked-out peer cannot pair with
/// the right code, but may still resume a pairing it made (station #146).
#[test]
fn a_locked_peer_may_only_resume() {
    let (root, db, reg) = setup();
    let first = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let mine = Device::new(1, &first.code, "a");
    let paired = exchange(&reg, from(9), &mine, &first.code, &STATION_CA, 101).unwrap();
    let second = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let slot = &normalize_code(&second.code).unwrap()[..2];
    for _ in 0..PAIR_PEER_FAILURE_LIMIT {
        let started = Device::new(3, &second.code, "b")
            .start(&reg, from(9), slot, 102)
            .unwrap();
        let _ = reg.pair_finish(from(9), &started.exchange_id, &hex(&[0; 32]), 102);
    }
    assert!(reg.peer_locked(Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 9))), 103));
    let counted = failures(&reg);
    let newcomer = Device::new(3, &second.code, "b");
    assert_eq!(
        exchange(&reg, from(9), &newcomer, &second.code, &STATION_CA, 103).unwrap_err(),
        PairError::Rejected
    );
    let again = Device::new(1, &first.code, "a");
    let resumed = exchange(&reg, from(9), &again, &first.code, &STATION_CA, 103).unwrap();
    assert_eq!(resumed.device_id, paired.device_id);
    assert_eq!(failures(&reg), counted, "misses while locked add nothing");
    // Another peer pairs with the second code.
    exchange(&reg, from(10), &newcomer, &second.code, &STATION_CA, 104).unwrap();
    let _ = std::fs::remove_dir_all(root);
}

/// Live codes never share a slot, and a cancelled code's scalar is gone at
/// once. Open exchanges are bounded and end with their code.
#[test]
fn slots_are_unique_and_exchanges_bounded() {
    let (root, db, reg) = setup();
    let codes: Vec<PairingCode> = (0..MAX_PENDING_PAIRING_CODES)
        .map(|_| create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap())
        .collect();
    let mut slots: Vec<String> = codes
        .iter()
        .map(|c| normalize_code(&c.code).unwrap()[..2].to_string())
        .collect();
    slots.sort();
    slots.dedup();
    assert_eq!(slots.len(), codes.len());
    assert!(cancel_pairing_code(&db, &codes[0].pairing_id, "t", 101).unwrap());
    let w: String = Connection::open(&db)
        .unwrap()
        .query_row(
            "SELECT code_w FROM device_pairing_codes WHERE pairing_id = ?1",
            params![codes[0].pairing_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(w, "");

    let code = &codes[1];
    let slot = &normalize_code(&code.code).unwrap()[..2];
    let device = Device::new(1, &code.code, "a");
    let first = device.start(&reg, from(4), slot, 102).unwrap();
    for _ in 0..MAX_OPEN_EXCHANGES {
        device.start(&reg, from(4), slot, 102).unwrap();
    }
    assert_eq!(reg.lock().exchanges.len(), MAX_OPEN_EXCHANGES);
    let keys = device.keys(&first, &STATION_CA);
    assert_eq!(
        reg.pair_finish(from(4), &first.exchange_id, &hex(&keys.c_a), 102)
            .unwrap_err(),
        PairError::Rejected,
        "the oldest exchange was dropped"
    );
    let late = device.start(&reg, from(4), slot, 103).unwrap();
    let keys = device.keys(&late, &STATION_CA);
    assert_eq!(
        reg.pair_finish(from(4), &late.exchange_id, &hex(&keys.c_a), 100 + 300)
            .unwrap_err(),
        PairError::Rejected,
        "an exchange ends with its code"
    );
    let _ = std::fs::remove_dir_all(root);
}

/// The browser page's route takes the code itself and still pairs; the
/// stored scalar is what it is checked against.
#[test]
fn the_browser_route_checks_the_code_against_the_scalar() {
    let (root, db, reg) = setup();
    let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
    let lower = code.code.to_ascii_lowercase().replace('-', "");
    let device = reg
        .pair(
            from(3),
            &lower,
            &hex(&key(1).verifying_key().to_bytes()),
            "a",
            101,
        )
        .unwrap();
    assert!(device.waiting());
    let _ = std::fs::remove_dir_all(root);
}

/// Codex P2 on #821: browsers sending one code at the same moment pair one
/// device, never more. Each request reads the code in its own write
/// transaction.
#[test]
fn one_code_pairs_one_device_under_concurrent_browser_requests() {
    for _ in 0..3 {
        let (root, db, reg) = setup();
        let code = create_pairing_code(&db, "t", 100, PairingLimits::default()).unwrap();
        let start = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (1..=4u8)
            .map(|seed| {
                let (reg, code, start) = (reg.clone(), code.code.clone(), start.clone());
                std::thread::spawn(move || {
                    start.wait();
                    reg.pair(
                        from(seed),
                        &code,
                        &hex(&key(seed).verifying_key().to_bytes()),
                        "a",
                        101,
                    )
                })
            })
            .collect();
        let paired = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(Result::is_ok)
            .count();
        assert_eq!(paired, 1);
        assert_eq!(list_devices(&db).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(root);
    }
}
