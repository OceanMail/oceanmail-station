use super::*;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{json, Value};

/// 2026-12-28T08:00:00Z, within the validity of the Server's records.
const NOW: i64 = 1_798_444_800;

fn b64(bytes: &[u8]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(SET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

struct Signs(SigningKey);

impl Signs {
    fn new(seed: u8) -> Self {
        Self(SigningKey::from_bytes(&[seed; 32]))
    }
    fn key(&self) -> DirectoryKey {
        DirectoryKey::parse(&b64(self.0.verifying_key().as_bytes())).unwrap()
    }
    fn bytes(&self, record: &[u8]) -> SignedRecord {
        let signed = [SIGNATURE_CONTEXT, record].concat();
        SignedRecord {
            record: b64(record),
            signature: b64(&self.0.sign(&signed).to_bytes()),
            directory_key_id: self.key().id(),
        }
    }
    fn sign(&self, record: &Value) -> SignedRecord {
        self.bytes(record.to_string().as_bytes())
    }
    fn record(&self, call_sign: &str, serial: i64, key: u8) -> Value {
        json!({
            "format": FORMAT, "v": 1, "kind": "key", "call_sign": call_sign, "serial": serial,
            "key_id": short_id(&[key; 32]),
            "sealing_key": {"alg": "x25519", "public_key": b64(&[key; 32])},
            "tls_cert_sha256": "ab".repeat(32), "ocp_link_key": null,
            "issued_at": "2026-12-28T07:00:00Z", "not_before": "2026-12-28T07:00:00Z",
            "not_after": "2027-12-28T07:00:00Z", "directory_key_id": self.key().id(),
        })
    }
    fn revocation(&self, call_sign: &str, serial: i64) -> Value {
        let mut record = self.record(call_sign, serial, 0);
        record["kind"] = json!("revocation");
        for name in ["key_id", "sealing_key", "tls_cert_sha256", "not_after"] {
            record[name] = Value::Null;
        }
        record
    }
}

fn with(mut record: Value, name: &str, value: Value) -> Value {
    record[name] = value;
    record
}

fn database() -> Connection {
    let connection = Connection::open_in_memory().unwrap();
    initialize(&connection).unwrap();
    connection
}

fn rows(db: &Connection) -> i64 {
    db.query_row("SELECT COUNT(*) FROM station_key_record", [], |r| r.get(0))
        .unwrap()
}

/// The records as `oceanmail-server` signed and served them.
#[test]
fn the_servers_own_records_are_read() {
    let made: Value = serde_json::from_str(include_str!("server-records.json")).unwrap();
    let key = DirectoryKey::parse(made["directory_public_key"].as_str().unwrap()).unwrap();
    let records: Vec<SignedRecord> = serde_json::from_value(made["records"].clone()).unwrap();
    assert_eq!(key.id(), records[0].directory_key_id);

    let (mut db, directory) = (database(), KeyDirectory::new(key));
    let public = |name: &str| -> [u8; 32] { Sha256::digest(name.as_bytes()).into() };
    for (record, name) in records.iter().zip(["one", "two"]) {
        let added = directory
            .add(&mut db, std::slice::from_ref(record), NOW)
            .unwrap();
        assert_eq!(added.changed, ["wdx1234"]);
        let found = directory.sealing_key(&db, "wdx1234", NOW).unwrap().unwrap();
        assert_eq!(found.public, public(name));
        assert_eq!(found.not_after - found.not_before, 365 * 86_400 - 1);
    }
    directory.add(&mut db, &records[2..], NOW).unwrap();
    assert_eq!(
        directory.sealing_key(&db, "wdx1234", NOW).unwrap(),
        Err(NoKey::Revoked)
    );
}

#[test]
fn only_the_directorys_own_well_formed_records_pass() {
    let (ours, other) = (Signs::new(1), Signs::new(2));
    let good = ours.record("wdx1", 1, 7);
    let refused = |signed: &SignedRecord| signed.verify(&ours.key()).unwrap_err();
    assert!(ours.sign(&good).verify(&ours.key()).is_ok());

    assert_eq!(refused(&other.sign(&good)), BadRecord::OtherDirectoryKey);
    let relabelled = SignedRecord {
        directory_key_id: ours.key().id(),
        ..other.sign(&good)
    };
    assert_eq!(refused(&relabelled), BadRecord::Signature);
    let swapped = SignedRecord {
        record: ours.sign(&ours.record("wdx1", 2, 7)).record,
        ..ours.sign(&good)
    };
    assert_eq!(refused(&swapped), BadRecord::Signature);
    // The signature must cover the context, not the record alone.
    let bare = SignedRecord {
        signature: b64(&ours.0.sign(good.to_string().as_bytes()).to_bytes()),
        ..ours.sign(&good)
    };
    assert_eq!(refused(&bare), BadRecord::Signature);

    for (record, signature) in [("!", "AAAA"), ("AAAA", "AAAA"), ("AB", "AAAA")] {
        let garbled = SignedRecord {
            record: record.into(),
            signature: signature.into(),
            directory_key_id: ours.key().id(),
        };
        assert_eq!(refused(&garbled), BadRecord::Encoding);
    }
    let long = with(good.clone(), "note", json!("x".repeat(MAX_RECORD_BYTES)));
    assert_eq!(refused(&ours.sign(&long)), BadRecord::Encoding);

    let withdrawn = ours.revocation("wdx1", 2);
    assert!(ours.sign(&withdrawn).verify(&ours.key()).is_ok());
    for bad in [
        json!([]),
        with(good.clone(), "format", json!("something-else")),
        with(good.clone(), "v", json!(2)),
        with(good.clone(), "kind", json!("other")),
        with(good.clone(), "serial", json!(0)),
        with(good.clone(), "call_sign", json!("")),
        with(good.clone(), "directory_key_id", json!(other.key().id())),
        with(good.clone(), "key_id", json!(short_id(&[8; 32]))),
        with(good.clone(), "key_id", Value::Null),
        with(good.clone(), "sealing_key", Value::Null),
        with(
            good.clone(),
            "sealing_key",
            json!({"alg": "rsa", "public_key": b64(&[7; 32])}),
        ),
        with(
            good.clone(),
            "sealing_key",
            json!({"alg": "x25519", "public_key": b64(&[7; 31])}),
        ),
        with(good.clone(), "tls_cert_sha256", Value::Null),
        with(good.clone(), "not_after", Value::Null),
        with(good.clone(), "not_after", json!("soon")),
        // A revocation with anything that could be taken for a key.
        with(withdrawn.clone(), "key_id", good["key_id"].clone()),
        with(
            withdrawn.clone(),
            "sealing_key",
            good["sealing_key"].clone(),
        ),
        with(withdrawn.clone(), "tls_cert_sha256", json!("ab")),
        with(withdrawn.clone(), "not_after", good["not_after"].clone()),
    ] {
        assert_eq!(refused(&ours.sign(&bad)), BadRecord::Format, "{bad}");
    }
}

#[test]
fn the_highest_serial_counts_in_whatever_order() {
    let (signs, mut db) = (Signs::new(1), database());
    let directory = KeyDirectory::new(signs.key());
    let mut add = |records: &[Value]| {
        let signed: Vec<_> = records.iter().map(|r| signs.sign(r)).collect();
        let added = directory.add(&mut db, &signed, NOW).unwrap();
        let key = directory.sealing_key(&db, "wdx1", NOW).unwrap();
        (added, key.map(|k| k.public[0]), rows(&db))
    };
    let record = |serial, key| signs.record("wdx1", serial, key);

    let (added, key, held) = add(&[record(2, 2), record(1, 1), signs.record("kx9", 9, 9)]);
    assert_eq!(added.changed, ["wdx1", "kx9"]);
    assert_eq!((added.nothing_new, key, held), (1, Ok(2), 2));
    assert_eq!(add(&[record(2, 2)]).0.nothing_new, 1);

    // Rotated, withdrawn, and a late copy of an older record.
    assert_eq!(add(&[record(3, 3)]).1, Ok(3));
    assert_eq!(add(&[signs.revocation("wdx1", 4)]).1, Err(NoKey::Revoked));
    assert_eq!(add(&[record(3, 3)]).1, Err(NoKey::Revoked));
    let (_, key, held) = add(&[record(5, 5)]);
    assert_eq!((key, held), (Ok(5), 2), "older records are not kept");
}

#[test]
fn a_key_counts_only_in_its_time_and_an_older_one_never_steps_in() {
    let (signs, mut db) = (Signs::new(1), database());
    let directory = KeyDirectory::new(signs.key());
    let short = with(
        signs.record("wdx1", 2, 2),
        "not_after",
        json!("2026-12-29T07:00:00Z"),
    );
    directory
        .add(
            &mut db,
            &[signs.sign(&signs.record("wdx1", 1, 1)), signs.sign(&short)],
            NOW,
        )
        .unwrap();
    let at = |now| {
        directory
            .sealing_key(&db, "wdx1", now)
            .unwrap()
            .map(|k| k.public[0])
    };
    let (start, end) = (NOW - 3600, NOW + 23 * 3600);
    assert_eq!(at(start - 1), Err(NoKey::NotYetValid));
    assert_eq!(at(start), Ok(2));
    assert_eq!(at(end - 1), Ok(2));
    assert_eq!(at(end), Err(NoKey::Expired));
    assert_eq!(
        directory.sealing_key(&db, "WDX1", NOW).unwrap(),
        Err(NoKey::Unknown)
    );
}

#[test]
fn two_records_with_one_serial_give_no_key_and_are_kept() {
    let (signs, mut db) = (Signs::new(1), database());
    let directory = KeyDirectory::new(signs.key());
    let mut add = |records: &[Value]| {
        let signed: Vec<_> = records.iter().map(|r| signs.sign(r)).collect();
        let added = directory.add(&mut db, &signed, NOW).unwrap();
        let key = directory.sealing_key(&db, "wdx1", NOW).unwrap();
        (added.conflicts.len(), key.map(|k| k.public[0]), rows(&db))
    };
    let record = |serial, key| signs.record("wdx1", serial, key);
    assert_eq!(add(&[record(1, 1), record(2, 2)]), (0, Ok(2), 1));
    assert_eq!(add(&[record(2, 3)]), (1, Err(NoKey::Conflict), 2));
    // Neither copy again, nor a third, nor an older one changes that.
    for again in [record(2, 2), record(2, 3), record(2, 4), record(1, 1)] {
        assert_eq!(add(&[again]), (0, Err(NoKey::Conflict), 2));
    }
    // A higher serial does, and the evidence stays.
    assert_eq!(add(&[record(3, 5)]), (0, Ok(5), 3));
    assert_eq!(add(&[record(4, 6)]), (0, Ok(6), 3));
    // Of several conflicts the latest is kept.
    let last = add(&[signs.revocation("wdx1", 4)]);
    assert_eq!(last, (1, Err(NoKey::Conflict), 2));
}

#[test]
fn one_bad_record_does_not_stop_the_others() {
    let (signs, other, mut db) = (Signs::new(1), Signs::new(2), database());
    let directory = KeyDirectory::new(signs.key());
    let added = directory
        .add(
            &mut db,
            &[
                other.sign(&other.record("wdx1", 1, 1)),
                signs.sign(&signs.record("wdx2", 1, 2)),
                signs.bytes(b"{}"),
                signs.sign(&signs.record("wdx3", 1, 3)),
            ],
            NOW,
        )
        .unwrap();
    assert_eq!(added.changed, ["wdx2", "wdx3"]);
    assert_eq!(
        added.refused,
        [(0, BadRecord::OtherDirectoryKey), (2, BadRecord::Format)]
    );
}

#[test]
fn records_survive_a_restart_but_not_a_changed_row_or_directory_key() {
    let path = std::env::temp_dir().join(format!("om-keydir-{}.sqlite3", uuid::Uuid::new_v4()));
    let (old, new) = (Signs::new(1), Signs::new(2));
    {
        let mut db = Connection::open(&path).unwrap();
        initialize(&db).unwrap();
        KeyDirectory::new(old.key())
            .add(&mut db, &[old.sign(&old.record("wdx1", 8, 1))], NOW)
            .unwrap();
    }
    let mut db = Connection::open(&path).unwrap();
    initialize(&db).unwrap();
    let key = |db: &Connection, signs: &Signs, call_sign: &str| {
        KeyDirectory::new(signs.key())
            .sealing_key(db, call_sign, NOW)
            .unwrap()
            .map(|k| k.public[0])
    };
    assert_eq!(key(&db, &old, "wdx1"), Ok(1));

    // A row moved to another call sign is not that Station's key, and what
    // that Station's newest record is can't be known.
    db.execute("UPDATE station_key_record SET call_sign = 'wdx2'", [])
        .unwrap();
    assert_eq!(key(&db, &old, "wdx2"), Err(NoKey::Damaged));
    db.execute("UPDATE station_key_record SET call_sign = 'wdx1'", [])
        .unwrap();

    // After the directory key changed, the old key's records do not count,
    // and their higher serial does not keep a new record out.
    assert_eq!(key(&db, &new, "wdx1"), Err(NoKey::Unknown));
    KeyDirectory::new(new.key())
        .add(&mut db, &[new.sign(&new.record("wdx1", 1, 2))], NOW)
        .unwrap();
    assert_eq!(key(&db, &new, "wdx1"), Ok(2));

    db.execute("UPDATE station_key_record SET signature = 'AAAA'", [])
        .unwrap();
    assert_eq!(key(&db, &new, "wdx1"), Err(NoKey::Damaged));
    let _ = std::fs::remove_file(path);
}

/// Codex on #832: a damaged row does not quietly end a conflict, does not
/// let an older record back, and does not keep a higher serial out.
#[test]
fn a_damaged_row_gives_no_key_until_a_higher_serial() {
    let (signs, mut db) = (Signs::new(1), database());
    let directory = KeyDirectory::new(signs.key());
    let record = |serial, key| signs.sign(&signs.record("wdx1", serial, key));
    let key = |db: &Connection| {
        directory
            .sealing_key(db, "wdx1", NOW)
            .unwrap()
            .map(|k| k.public[0])
    };
    let damage = |db: &Connection, key: u8| {
        let changed = db
            .execute(
                "UPDATE station_key_record SET signature = 'AAAA' WHERE record = ?1",
                [record(2, key).record],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };

    // One row of a conflict damaged: still no key.
    directory
        .add(&mut db, &[record(2, 2), record(2, 3)], NOW)
        .unwrap();
    assert_eq!(key(&db), Err(NoKey::Conflict));
    damage(&db, 3);
    assert_eq!(key(&db), Err(NoKey::Damaged));
    // Nor does the same serial again end it.
    let added = directory.add(&mut db, &[record(2, 2)], NOW).unwrap();
    assert_eq!(added.nothing_new, 1);
    assert_eq!(key(&db), Err(NoKey::Damaged));

    // The newest record damaged: the older one does not step in.
    let mut db = database();
    directory.add(&mut db, &[record(1, 1)], NOW).unwrap();
    db.execute(
        "INSERT INTO station_key_record SELECT call_sign, 2, ?1, signature, \
         directory_key_id, received_at_unix FROM station_key_record",
        [record(2, 2).record],
    )
    .unwrap();
    damage(&db, 2);
    assert_eq!(key(&db), Err(NoKey::Damaged));
    // Only a higher serial gives a key again.
    let added = directory.add(&mut db, &[record(2, 4)], NOW).unwrap();
    assert_eq!(added.conflicts, ["wdx1"]);
    assert_eq!(key(&db), Err(NoKey::Damaged));
    directory.add(&mut db, &[record(3, 5)], NOW).unwrap();
    assert_eq!(key(&db), Ok(5));

    // A damaged row below the newest one changes nothing: the damaged row
    // of the old conflict (serial 2) is still there, and one more at 1.
    db.execute(
        "INSERT INTO station_key_record SELECT call_sign, 1, 'AAAA', signature, \
         directory_key_id, received_at_unix FROM station_key_record WHERE serial = 3",
        [],
    )
    .unwrap();
    assert_eq!(rows(&db), 4);
    assert_eq!(key(&db), Ok(5));
}

/// Codex and the #832 reviews: lowering a row's `serial` column does not
/// let an older key back, nor end a conflict. The signed serial counts.
#[test]
fn a_lowered_serial_column_counts_at_its_signed_serial() {
    let (signs, directory) = (Signs::new(1), KeyDirectory::new(Signs::new(1).key()));
    let record = |serial, key| signs.sign(&signs.record("wdx1", serial, key));
    let key = |db: &Connection| {
        directory
            .sealing_key(db, "wdx1", NOW)
            .unwrap()
            .map(|k| k.public[0])
    };
    let lower = |db: &Connection, signed: &SignedRecord| {
        let changed = db
            .execute(
                "UPDATE station_key_record SET serial = 1 WHERE record = ?1",
                [&signed.record],
            )
            .unwrap();
        assert_eq!(changed, 1);
    };

    // The newest record's serial lowered below an older good one.
    let mut db = database();
    directory.add(&mut db, &[record(2, 2)], NOW).unwrap();
    db.execute(
        "INSERT INTO station_key_record SELECT call_sign, 3, ?1, ?2, \
         directory_key_id, received_at_unix FROM station_key_record",
        [record(3, 3).record, record(3, 3).signature],
    )
    .unwrap();
    assert_eq!(key(&db), Ok(3));
    lower(&db, &record(3, 3));
    assert_eq!(key(&db), Err(NoKey::Damaged));

    // One row of a conflict lowered.
    let mut db = database();
    directory
        .add(&mut db, &[record(2, 2), record(2, 3)], NOW)
        .unwrap();
    assert_eq!(key(&db), Err(NoKey::Conflict));
    lower(&db, &record(2, 3));
    assert_eq!(key(&db), Err(NoKey::Damaged));
    // Only a higher serial gives a key again.
    directory.add(&mut db, &[record(3, 4)], NOW).unwrap();
    assert_eq!(key(&db), Ok(4));

    // A lowered row, then a different record at its signed serial: the
    // lowered row is not cleaned away as older, so there is still no key.
    let mut db = database();
    directory.add(&mut db, &[record(2, 2)], NOW).unwrap();
    lower(&db, &record(2, 2));
    assert_eq!(key(&db), Err(NoKey::Damaged));
    let added = directory.add(&mut db, &[record(2, 3)], NOW).unwrap();
    assert_eq!(added.conflicts, ["wdx1"]);
    assert_eq!(key(&db), Err(NoKey::Damaged));
    // A third record at that serial is nothing new.
    let added = directory.add(&mut db, &[record(2, 5)], NOW).unwrap();
    assert_eq!(added.nothing_new, 1);
    assert_eq!(key(&db), Err(NoKey::Damaged));
    directory.add(&mut db, &[record(3, 4)], NOW).unwrap();
    assert_eq!(key(&db), Ok(4));
}

#[test]
fn a_directory_key_is_32_bytes_and_not_a_weak_one() {
    let text = b64(Signs::new(1).0.verifying_key().as_bytes());
    assert!(DirectoryKey::parse(&format!(" {text}\n")).is_some());
    assert_eq!(DirectoryKey::parse(&text[1..]), None);
    assert_eq!(DirectoryKey::parse(&format!("{text}=")), None);
    // The neutral element: every signature would pass a loose check.
    let mut weak = [0; 32];
    weak[0] = 1;
    assert_eq!(DirectoryKey::parse(&b64(&weak)), None);
}
