use super::*;

fn store() -> RelayStore {
    RelayStore::with_connection(Connection::open_in_memory().unwrap()).unwrap()
}

fn clock(boot: &str, up_s: i64, unix: i64) -> Clock {
    Clock {
        boot_id: boot.into(),
        up_s,
        unix,
    }
}

const H: i64 = 3600;
const LONG: Duration = Duration::from_secs(12 * 3600);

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
    let at = |t| clock("b", t, t);
    let staffing = |s: &RelayStore, t| s.opening(&at(t)).unwrap().staffing();
    assert_eq!(staffing(&s, 0), Staffing::Unattended);
    s.set_staffing(Staffing::Attended, LONG, "skipper", &at(10))
        .unwrap();
    assert_eq!(staffing(&s, 10), Staffing::Attended);
    s.set_staffing(Staffing::Unattended, LONG, "mate", &at(20))
        .unwrap();
    assert_eq!(staffing(&s, 20), Staffing::Unattended);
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
    assert!(s.opening(&clock("b", 0, 0)).is_err());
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

/// A tap opens the radio for its time and then ends by itself. The clock
/// set back or forward in between changes nothing.
#[test]
fn a_timed_tap_runs_out_whatever_the_clock_says() {
    let mut s = store();
    s.unlock(DEFAULT_TAP, "skipper", &clock("b", 100, 1_000_000))
        .unwrap();
    let open = |up, unix| {
        let o = s.opening(&clock("b", up, unix)).unwrap();
        radio_open(Lock::On, o.staffing(), o.tap.is_some())
    };
    for unix in [1_000_000, 5, 90_000_000] {
        assert!(open(100, unix));
        assert!(open(100 + 4 * H - 1, unix));
        assert!(!open(100 + 4 * H, unix));
    }
    let o = s.opening(&clock("b", 100 + H, 0)).unwrap();
    assert_eq!(o.left(), Some(Duration::from_secs(3 * 3600)));
    assert_eq!(o.tap.unwrap().by, "skipper");
}

/// Across a reboot the time off counts by the wall clock. One that went
/// back ends the tap, and the time saved as used is never given back.
#[test]
fn a_reboot_gives_no_time_back() {
    let mut s = store();
    s.unlock(DEFAULT_TAP, "skipper", &clock("b1", 100, 1_000_000))
        .unwrap();
    s.save_used(&clock("b1", 100 + H, 1_000_000 + H)).unwrap();
    let left = |s: &RelayStore, unix| s.opening(&clock("b2", 5, unix)).unwrap().left();
    let h = |n: u64| Some(Duration::from_secs(n * 3600));
    assert_eq!(left(&s, 1_000_000 + 2 * H), h(2));
    assert_eq!(left(&s, 1_000_000 + 4 * H), None);
    assert_eq!(left(&s, 1_000_000), None, "the clock went back");
    assert_eq!(left(&s, 1_000_000 + H), h(3), "never more than was left");

    // The new boot counts on its own running time from then on.
    s.save_used(&clock("b2", 5, 1_000_000 + 2 * H)).unwrap();
    let o = s.opening(&clock("b2", 5 + H, 0)).unwrap();
    assert_eq!(o.left(), h(1));
    s.save_used(&clock("b2", 5 + 3 * H, 0)).unwrap();
    let rows: i64 = s
        .connection
        .query_row("SELECT COUNT(*) FROM relay_timers", [], |r| r.get(0))
        .unwrap();
    assert_eq!(rows, 0, "a tap that ran out is taken out");
}

#[test]
fn attended_ends_by_itself_and_setting_it_again_renews_it() {
    let mut s = store();
    let at = |t| clock("b", t, t);
    let attended = |s: &RelayStore, t| s.opening(&at(t)).unwrap().staffing() == Staffing::Attended;
    s.set_staffing(Staffing::Attended, DEFAULT_ATTENDED, "skipper", &at(0))
        .unwrap();
    assert!(attended(&s, 12 * H - 1) && !attended(&s, 12 * H));
    s.set_staffing(Staffing::Attended, DEFAULT_ATTENDED, "mate", &at(10 * H))
        .unwrap();
    assert!(attended(&s, 22 * H - 1) && !attended(&s, 22 * H));
}

#[test]
fn lock_now_ends_both_and_is_recorded() {
    let mut s = store();
    let at = |t| clock("b", t, t);
    s.unlock(DEFAULT_TAP, "skipper", &at(1)).unwrap();
    s.set_staffing(Staffing::Attended, LONG, "skipper", &at(2))
        .unwrap();
    s.lock_now("mate", &at(3)).unwrap();
    let o = s.opening(&at(3)).unwrap();
    assert_eq!((o.tap, o.attended), (None, None));
    let log: Vec<(String, Option<i64>, String, i64)> = s
        .connection
        .prepare("SELECT change, length_s, changed_by, changed_at_unix FROM relay_unlock_changes ORDER BY rowid")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        log,
        [
            ("unlock".into(), Some(4 * H), "skipper".into(), 1),
            ("lock".into(), None, "mate".into(), 3)
        ]
    );
}

#[test]
fn the_lock_in_use_is_noted() {
    let mut s = store();
    assert_eq!(s.noted_lock().unwrap(), None);
    s.note_lock(Lock::On, 1).unwrap();
    s.note_lock(Lock::Off, 2).unwrap();
    assert_eq!(s.noted_lock().unwrap(), Some(Lock::Off));
}

#[test]
fn this_machine_has_the_clocks() {
    let a = Clock::now().unwrap();
    let b = Clock::now().unwrap();
    assert_eq!(a.boot_id, b.boot_id);
    assert!(a.up_s > 0 && b.up_s >= a.up_s);
}

/// Station #878: the status API's view, read without changing the
/// database. No tables is `None`; an unknown lock is not a locked radio.
#[test]
fn the_status_view_says_why_the_radio_is_locked() {
    let dir = std::env::temp_dir().join(format!("oceanmail-relay-view-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = dir.join("state.db");
    Connection::open(&db).unwrap();
    let c = clock("b1", 100, 1_000_000);
    assert_eq!(read_view(&db, &c).unwrap(), None, "no relay tables");

    let mut s = RelayStore::open(&db).unwrap();
    let v = read_view(&db, &c).unwrap().unwrap();
    assert_eq!((v.lock, v.radio_open, v.locked_because), (None, None, None));
    assert_eq!(v.staffing, "unattended");

    s.note_lock(Lock::On, c.unix).unwrap();
    let v = read_view(&db, &c).unwrap().unwrap();
    assert_eq!(v.lock, Some("on"));
    assert_eq!(v.radio_open, Some(false));
    assert_eq!(v.locked_because, Some(LOCKED_UNATTENDED));
    assert_eq!((v.attended, v.tap), (None, None));

    s.unlock(Duration::from_secs(4 * H as u64), "skipper", &c)
        .unwrap();
    let later = clock("b1", 100 + H, 1_000_000 + H);
    let v = read_view(&db, &later).unwrap().unwrap();
    assert_eq!(v.radio_open, Some(true));
    assert_eq!(v.locked_because, None);
    let tap = v.tap.unwrap();
    assert_eq!(tap.since_unix, 1_000_000);
    assert_eq!(tap.ends_at_unix, 1_000_000 + 4 * H);
    assert_eq!(v.attended, None);

    s.lock_now("skipper", &later).unwrap();
    s.set_staffing(Staffing::Attended, LONG, "mate", &later)
        .unwrap();
    let v = read_view(&db, &later).unwrap().unwrap();
    assert_eq!(
        (v.staffing, v.radio_open, v.tap),
        ("attended", Some(true), None)
    );
    assert_eq!(v.attended.unwrap().ends_at_unix, later.unix + 12 * H);

    s.lock_now("skipper", &later).unwrap();
    s.note_lock(Lock::Off, later.unix).unwrap();
    let v = read_view(&db, &later).unwrap().unwrap();
    assert_eq!(
        (v.lock, v.radio_open, v.locked_because),
        (Some("off"), Some(true), None)
    );

    drop(s);
    let before = std::fs::read(&db).unwrap();
    read_view(&db, &later).unwrap();
    assert_eq!(
        std::fs::read(&db).unwrap(),
        before,
        "the view writes nothing"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}
