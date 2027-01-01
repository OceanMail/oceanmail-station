use super::*;
use std::path::PathBuf;

const PIN: &str = "482915";
const WRONG: &str = "482916";

struct Db(PathBuf);

impl Db {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("oceanmail-pin-{}.db", uuid::Uuid::new_v4())))
    }

    fn with_pin() -> Self {
        let db = Self::new();
        set_pin(&db.0, PIN, "station-console", 1_000).unwrap();
        db
    }

    fn check(&self, pin: &str, now: i64) -> Result<(), PinError> {
        check_pin(&self.0, Some(pin), "dev-1", "device:dev-1", now)
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}

fn rejected(wait: i64) -> Result<(), PinError> {
    Err(PinError::Rejected {
        retry_after_seconds: wait,
    })
}

fn locked(left: i64) -> Result<(), PinError> {
    Err(PinError::Locked {
        retry_after_seconds: left,
    })
}

#[test]
fn only_a_pin_of_six_to_twelve_digits_that_is_not_obvious_can_be_set() {
    let db = Db::new();
    for pin in [
        "",
        "12345",
        "1234567890123",
        "48291a",
        "48 2915",
        "\u{664}82915",
    ] {
        assert_eq!(
            set_pin(&db.0, pin, "c", 1),
            Err(SetPinError::Format),
            "{pin}"
        );
    }
    for pin in ["000000", "123456", "3456789", "987654"] {
        assert_eq!(
            set_pin(&db.0, pin, "c", 1),
            Err(SetPinError::TooSimple),
            "{pin}"
        );
    }
    assert_eq!(db.check("000000", 1), Err(PinError::Required), "none set");
    for pin in ["112233", "890123", "482915482915"] {
        set_pin(&db.0, pin, "c", 1).unwrap();
        assert_eq!(db.check(pin, 1), Ok(()), "{pin}");
    }
}

#[test]
fn the_pin_is_kept_only_as_a_salted_hash() {
    let (a, b) = (Db::with_pin(), Db::with_pin());
    let row = |db: &Db| read(&open(&db.0).unwrap()).unwrap().unwrap();
    let (a, b) = (row(&a), row(&b));
    assert_ne!(a.salt, b.salt);
    assert_ne!(a.hash, b.hash, "the same PIN gives another hash");
    assert_eq!(a.iterations, ITERATIONS.get());
    // PBKDF2-HMAC-SHA256 as Python's hashlib computes it, so the stored
    // hash is the standard function and not only its own inverse.
    let mut out = [0u8; HASH_LEN];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        NonZeroU32::new(1_000).unwrap(),
        b"0123456789abcdef",
        PIN.as_bytes(),
        &mut out,
    );
    let hex: String = out.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "2481e84236aa6a8f78842747c5e98b7a1ee1a7ba97c4016ae4e7310228d76b34"
    );
}

#[test]
fn waits_start_at_the_fifth_wrong_pin_double_and_stop_growing_at_an_hour() {
    let waits: Vec<i64> = (1..=13).map(wait_after).collect();
    assert_eq!(
        waits,
        [0, 0, 0, 0, 60, 120, 240, 480, 960, 1920, 3600, 3600, 3600]
    );
    assert_eq!(wait_after(i64::MAX), 3600);

    let db = Db::with_pin();
    for _ in 0..4 {
        assert_eq!(db.check(WRONG, 2_000), rejected(0));
    }
    assert_eq!(db.check(WRONG, 2_000), rejected(60));
    // During the wait even the right PIN is not looked at, and a wrong one
    // doesn't make the wait longer.
    assert_eq!(db.check(PIN, 2_000), locked(60));
    assert_eq!(db.check(WRONG, 2_059), locked(1));
    // After it, one guess; wrong again, and the next wait is twice as long.
    assert_eq!(db.check(WRONG, 2_060), rejected(120));
    assert_eq!(db.check(PIN, 2_179), locked(1));
    assert_eq!(db.check(PIN, 2_180), Ok(()));
    assert_eq!(db.check(WRONG, 2_181), rejected(0), "counted from zero");
}

#[test]
fn a_right_pin_clears_the_count_and_a_malformed_one_adds_to_it() {
    let db = Db::with_pin();
    for _ in 0..4 {
        assert_eq!(db.check(WRONG, 1_000), rejected(0));
    }
    assert_eq!(db.check(PIN, 1_000), Ok(()));
    for bad in ["", "1", "abcdef", "4829150000000"] {
        assert_eq!(db.check(bad, 1_000), rejected(0), "{bad:?}");
    }
    assert_eq!(db.check("x", 1_000), rejected(60));
}

#[test]
fn a_request_without_a_pin_uses_no_guess() {
    let db = Db::with_pin();
    for _ in 0..10 {
        assert_eq!(
            check_pin(&db.0, None, "dev-1", "a", 1_000),
            Err(PinError::Required)
        );
    }
    assert_eq!(pin_status(&db.0, 1_000).unwrap()["wrong_pins_in_a_row"], 0);
}

/// A boat computer without a battery clock can start in the past.
#[test]
fn a_clock_set_back_does_not_stretch_a_wait() {
    let db = Db::with_pin();
    for _ in 0..5 {
        let _ = db.check(WRONG, 1_000_000);
    }
    assert_eq!(db.check(PIN, 500), locked(60), "never more than the wait");
    assert_eq!(db.check(PIN, 530), locked(30));
    assert_eq!(db.check(PIN, 560), Ok(()));
}

#[test]
fn the_console_resets_and_clears_the_pin_and_each_change_is_recorded() {
    let db = Db::with_pin();
    for _ in 0..5 {
        let _ = db.check(WRONG, 1_000);
    }
    assert_eq!(
        pin_status(&db.0, 1_010).unwrap(),
        json!({ "pin_set": true, "set_at_unix": 1_000, "wrong_pins_in_a_row": 5, "retry_after_seconds": 50 })
    );
    set_pin(&db.0, "739204", "station-console", 1_010).unwrap();
    assert_eq!(db.check(PIN, 1_010), rejected(0), "the old PIN is gone");
    assert_eq!(db.check("739204", 1_010), Ok(()));
    assert!(clear_pin(&db.0, "station-console", 1_020).unwrap());
    assert!(!clear_pin(&db.0, "station-console", 1_020).unwrap());
    assert_eq!(db.check("739204", 1_020), Err(PinError::Required));

    let connection = open(&db.0).unwrap();
    let mut statement = connection
        .prepare("SELECT event_type, device_id, actor, detail FROM device_events ORDER BY event_id")
        .unwrap();
    type Event = (String, Option<String>, String, Option<String>);
    let events: Vec<Event> = statement
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e.0.as_str()).collect();
    let mut expected = vec!["admin_pin_set"];
    expected.extend(["admin_pin_rejected"; 5]);
    expected.extend(["admin_pin_set", "admin_pin_rejected", "admin_pin_cleared"]);
    assert_eq!(kinds, expected);
    assert_eq!(events[0].2, "station-console");
    assert_eq!(events[5].1.as_deref(), Some("dev-1"));
    assert_eq!(events[5].2, "device:dev-1");
    let all = format!("{events:?}");
    for pin in [PIN, WRONG, "739204"] {
        assert!(!all.contains(pin), "a PIN is in the record");
    }
}

#[test]
fn two_requests_at_once_get_no_extra_guess() {
    let db = Db::with_pin();
    let registry = crate::devices::DeviceRegistry::new(db.0.clone(), "s".into()).unwrap();
    let results: Vec<_> = std::thread::scope(|scope| {
        let tries: Vec<_> = (0..8)
            .map(|_| {
                let registry = registry.clone();
                scope.spawn(move || registry.check_admin_pin(Some(WRONG), "dev-1", "a", 1_000))
            })
            .collect();
        tries.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let checked = results
        .iter()
        .filter(|r| matches!(r, Err(PinError::Rejected { .. })))
        .count();
    assert_eq!(checked, 5, "{results:?}");
    assert_eq!(results.len(), 8);
}

#[test]
fn a_repeated_or_unreadable_header_is_a_wrong_pin_not_a_missing_one() {
    let mut headers = HeaderMap::new();
    assert_eq!(presented_pin(&headers), None);
    headers.insert(PIN_HEADER, PIN.parse().unwrap());
    assert_eq!(presented_pin(&headers).as_deref(), Some(PIN));
    headers.append(PIN_HEADER, WRONG.parse().unwrap());
    assert_eq!(presented_pin(&headers).as_deref(), Some(""));
    headers.insert(
        PIN_HEADER,
        axum::http::HeaderValue::from_bytes(&[0xff]).unwrap(),
    );
    assert_eq!(presented_pin(&headers).as_deref(), Some(""));
}
