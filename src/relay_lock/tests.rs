use super::*;

fn store() -> RelayStore {
    RelayStore::with_connection(Connection::open_in_memory().unwrap()).unwrap()
}

/// The four cells of ADR-031's table, by radio, with and without a tap.
#[test]
fn the_four_cells_of_the_table() {
    use Lock::*;
    use Staffing::*;
    for tapped in [false, true] {
        assert!(may_relay(Off, Attended, Path::Radio, tapped));
        assert!(may_relay(Off, Unattended, Path::Radio, tapped));
        assert!(may_relay(On, Attended, Path::Radio, tapped));
    }
    assert!(!may_relay(On, Unattended, Path::Radio, false), "held");
    assert!(
        may_relay(On, Unattended, Path::Radio, true),
        "one tap relays it"
    );
}

/// Handing an item to the Wharf over the Internet never waits, whatever
/// the lock and the staffing.
#[test]
fn the_internet_path_never_waits() {
    for lock in [Lock::On, Lock::Off] {
        for staffing in [Staffing::Attended, Staffing::Unattended] {
            assert!(may_relay(lock, staffing, Path::Internet, false));
        }
    }
}

#[test]
fn settings_read_as_written() {
    assert_eq!(Lock::parse("on"), Some(Lock::On));
    assert_eq!(Lock::parse("off"), Some(Lock::Off));
    assert_eq!(Lock::parse("On"), None);
    assert_eq!(Lock::parse(""), None);
    for s in [Staffing::Attended, Staffing::Unattended] {
        assert_eq!(Staffing::parse(s.as_str()), Some(s));
    }
    assert_eq!(Staffing::parse("yes"), None);
}

/// Nobody is assumed aboard until someone says so; each change records
/// who made it and when.
#[test]
fn staffing_is_unattended_until_set_and_each_change_is_recorded() {
    let mut s = store();
    assert_eq!(s.staffing().unwrap(), Staffing::Unattended);
    s.set_staffing(Staffing::Attended, "skipper", 10).unwrap();
    assert_eq!(s.staffing().unwrap(), Staffing::Attended);
    s.set_staffing(Staffing::Unattended, "mate", 20).unwrap();
    assert_eq!(s.staffing().unwrap(), Staffing::Unattended);
    let changes: Vec<(String, String, i64)> = s
        .connection
        .prepare("SELECT staffing, changed_by, changed_at_unix FROM relay_staffing_changes ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        changes,
        [
            ("attended".into(), "skipper".into(), 10),
            ("unattended".into(), "mate".into(), 20)
        ]
    );
}

/// A value nobody wrote through this module is no answer, so the caller
/// holds: it is never read as "attended".
#[test]
fn an_unknown_staffing_value_is_an_error() {
    let s = store();
    s.connection
        .execute_batch("DROP TABLE relay_staffing; CREATE TABLE relay_staffing (id INTEGER, staffing TEXT, changed_by TEXT, changed_at_unix INTEGER); INSERT INTO relay_staffing VALUES (1, 'yes', 'x', 0);")
        .unwrap();
    assert!(s.staffing().is_err());
}

/// One tap covers the item with every retry, also after a restart, and
/// only that item for that peer.
#[test]
fn a_tap_survives_a_restart() {
    let dir = std::env::temp_dir().join(format!("oceanmail-relay-lock-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("state.db");
    {
        let mut s = RelayStore::open(&db).unwrap();
        s.hold("peerb", "0001-aa", 5).unwrap();
        assert!(!s.tapped("peerb", "0001-aa").unwrap());
        s.tap("peerb", "0001-aa", "skipper", 7).unwrap();
        s.tap("peerb", "0001-aa", "mate", 8).unwrap();
    }
    let s = RelayStore::open(&db).unwrap();
    assert!(s.tapped("peerb", "0001-aa").unwrap());
    assert!(
        !s.tapped("peerc", "0001-aa").unwrap(),
        "another peer's queue"
    );
    assert!(!s.tapped("peerb", "0002-bb").unwrap(), "another item");
    let by: String = s
        .connection
        .query_row("SELECT tapped_by FROM relay_taps", [], |r| r.get(0))
        .unwrap();
    assert_eq!(by, "skipper", "the first tap is kept");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The waiting list: the longest waiting first, a tapped item no longer in
/// it, and a forgotten item gone with its tap.
#[test]
fn the_waiting_list() {
    let mut s = store();
    s.hold("peerc", "0002-bb", 20).unwrap();
    s.hold("peerb", "0001-aa", 10).unwrap();
    s.hold("peerb", "0001-aa", 30).unwrap();
    assert_eq!(
        s.held().unwrap(),
        [
            Held {
                peer: "peerb".into(),
                item: "0001-aa".into(),
                since_unix: 10
            },
            Held {
                peer: "peerc".into(),
                item: "0002-bb".into(),
                since_unix: 20
            },
        ]
    );
    s.tap("peerb", "0001-aa", "skipper", 40).unwrap();
    assert_eq!(s.held().unwrap().len(), 1);
    s.forget("peerb", "0001-aa").unwrap();
    assert!(!s.tapped("peerb", "0001-aa").unwrap());
    s.hold("peerb", "0001-aa", 50).unwrap();
    assert_eq!(
        s.held().unwrap()[1].since_unix,
        50,
        "held anew after forget"
    );
}
