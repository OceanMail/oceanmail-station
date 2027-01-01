//! The relay lock (station #868 and #878, ADR-031), with
//! `OCEANMAIL_RELAY_LOCK=on` and nobody aboard (Unattended, the default):
//! - mail that someone aboard sent goes by radio at once;
//! - mail the Station carries for another one waits for a tap, for that
//!   item or for a few hours;
//! - the Station answers no call and fetches nothing, so it receives no
//!   mail by radio, until a timed tap or Attended opens the radio.
//!
//! Two real Station processes joined by a fake Mercury pair on loopback, or
//! one against a fake TNC with the test as the peer. No modem, no radio:
//! INTEGRATION evidence, not RF.
mod support;

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use oceanmail_ocp::wire::{self, Hello, V0_1, V0_2};
use oceanmail_station::relay_lock::{Clock, RelayStore, Staffing};
use support::{mercury_pair, read_frame, FakeTnc, Spawn, Station};

/// `station` as `mycall` for `domain`, with `peer` as its one known peer,
/// a state database under `root`, a fake sendmail that takes everything,
/// and the relay lock as `lock` (unset: lab mode's default, off). It calls
/// `peer` every second when `calls`, else never (it only answers): two
/// Stations calling each other at once collide on the fake pair.
fn spawn(
    root: &Path,
    mycall: &str,
    domain: &str,
    peer: &str,
    port: u16,
    lock: Option<&str>,
    calls: bool,
) -> Station {
    fs::create_dir_all(root.join("spool").join("out").join(peer)).unwrap();
    let sendmail = root.join("sendmail");
    fs::write(&sendmail, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sendmail, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let cmd = Spawn::station(&root.join("spool"), mycall, port)
        .args([
            "--poll-s",
            if calls { "1" } else { "3600" },
            "--pull-s",
            "0",
        ])
        .args(["--connect-attempts", "1", "--stop-grace-s", "1"])
        .arg("--sendmail")
        .arg(&sendmail)
        .args(["--peer-auth", "off", "--local-domains", domain])
        .args(["--accept-rcpt-domains", "*"])
        .arg("--state-db")
        .arg(root.join("station.db"))
        // A call that a locked peer doesn't answer backs off; not for a
        // minute here.
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "1")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "2");
    match lock {
        Some(v) => cmd.env("OCEANMAIL_RELAY_LOCK", v),
        None => cmd.env_remove("OCEANMAIL_RELAY_LOCK"),
    }
    .spawn()
}

fn temp_root(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "oceanmail-ocp-relay-lock-{tag}-{}",
        uuid::Uuid::new_v4()
    ))
}

/// Queue one item from `from` to `rcpt` for `peer` under `root`.
fn queue(root: &Path, peer: &str, name: &str, from: &str, rcpt: &str) {
    let item = format!("OCEANMAIL-MAIL 1\nfrom {from}\nrcpt {rcpt}\n\nSubject: {name}\n\nhello\n");
    fs::write(root.join("spool").join("out").join(peer).join(name), item).unwrap();
}

fn sent(root: &Path, peer: &str, name: &str) -> bool {
    root.join("spool")
        .join("sent")
        .join(peer)
        .join(name)
        .is_file()
}

fn queued(root: &Path, peer: &str, name: &str) -> bool {
    root.join("spool")
        .join("out")
        .join(peer)
        .join(name)
        .is_file()
}

/// Wait up to 60 s for `name` to have left `root`'s queue for `peer`.
fn wait_sent(root: &Path, peer: &str, name: &str, a: &Station, b: &Station) {
    let t0 = Instant::now();
    while !sent(root, peer, name) {
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{name} not sent\n--- a\n{}\n--- b\n{}",
            a.log(),
            b.log()
        );
        thread::sleep(Duration::from_millis(200));
    }
}

/// Seconds since the epoch.
fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn store(root: &Path) -> RelayStore {
    RelayStore::open(&root.join("station.db")).unwrap()
}

fn unlock(root: &Path, seconds: u64) {
    store(root)
        .unlock(
            Duration::from_secs(seconds),
            "skipper",
            &Clock::now().unwrap(),
        )
        .unwrap();
}

/// A locked Station that calls: the mail sent from aboard goes at once, and
/// nothing else moves in that call. The mail it carries waits for its tap.
/// What the peer has for it stays with the peer until a timed tap.
#[test]
fn a_locked_station_sends_own_mail_and_receives_none() {
    let [port_a, port_b] = mercury_pair();
    let a_root = temp_root("a");
    let b_root = temp_root("b");
    // A calls and is locked. B only answers, with its lock off.
    fs::create_dir_all(a_root.join("spool").join("out").join("peerb")).unwrap();
    fs::create_dir_all(b_root.join("spool").join("out").join("testa")).unwrap();
    queue(&a_root, "peerb", "1000-own", "alice@a.test", "bob@b.test");
    queue(
        &a_root,
        "peerb",
        "2000-carried",
        "carol@c.test",
        "bob@b.test",
    );
    queue(&b_root, "testa", "1000-own", "bob@b.test", "alice@a.test");
    let b = spawn(
        &b_root,
        "peerb",
        "b.test",
        "testa",
        port_b,
        Some("off"),
        false,
    );
    let a = spawn(
        &a_root,
        "testa",
        "a.test",
        "peerb",
        port_a,
        Some("on"),
        true,
    );
    assert!(
        a.wait_log("relay lock: on (", Duration::from_secs(10)),
        "{}",
        a.log()
    );

    wait_sent(&a_root, "peerb", "1000-own", &a, &b);
    assert!(
        a.wait_log(
            "relay lock: peerb: 1 carried item(s) wait for a tap",
            Duration::from_secs(10)
        ),
        "{}",
        a.log()
    );
    // A few more polls: nothing carried has gone, nothing came in.
    thread::sleep(Duration::from_secs(4));
    assert!(queued(&a_root, "peerb", "2000-carried"), "{}", a.log());
    assert!(queued(&b_root, "testa", "1000-own"), "{}", b.log());
    let held = store(&a_root).held().unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(
        (held[0].peer.as_str(), held[0].item.as_str()),
        ("peerb", "2000-carried")
    );

    // A tap for that one item: it goes, and B's mail still does not come.
    store(&a_root)
        .tap("peerb", "2000-carried", "skipper", now())
        .unwrap();
    wait_sent(&a_root, "peerb", "2000-carried", &a, &b);
    assert!(queued(&b_root, "testa", "1000-own"), "{}", b.log());

    // A timed tap: the next carried item needs none of its own, and the
    // call brings B's mail too.
    unlock(&a_root, 600);
    queue(
        &a_root,
        "peerb",
        "3000-carried",
        "carol@c.test",
        "bob@b.test",
    );
    wait_sent(&a_root, "peerb", "3000-carried", &a, &b);
    wait_sent(&b_root, "testa", "1000-own", &a, &b);
}

/// A locked Station does not answer. A timed tap opens it, also across a
/// restart; "lock now" closes it again; Attended opens it.
#[test]
fn a_locked_station_answers_no_call() {
    let [port_a, port_b] = mercury_pair();
    let a_root = temp_root("call-a");
    let b_root = temp_root("call-b");
    fs::create_dir_all(a_root.join("spool").join("out").join("peerb")).unwrap();
    let send = |name: &str| queue(&a_root, "peerb", name, "alice@a.test", "bob@b.test");
    let start_b = || {
        spawn(
            &b_root,
            "peerb",
            "b.test",
            "testa",
            port_b,
            Some("on"),
            false,
        )
    };
    let locked = "the radio is locked: no calls are answered";
    let open = "the radio is open: calls are answered";
    let wait = Duration::from_secs(20);

    send("1000");
    let b = start_b();
    assert!(b.wait_log(locked, wait), "{}", b.log());
    let a = spawn(
        &a_root,
        "testa",
        "a.test",
        "peerb",
        port_a,
        Some("off"),
        true,
    );
    assert!(a.wait_log("call peerb: no session", wait), "{}", a.log());
    thread::sleep(Duration::from_secs(3));
    assert!(queued(&a_root, "peerb", "1000"), "{}", a.log());
    assert!(!b.log().contains("CONNECTED"), "{}", b.log());

    unlock(&b_root, 600);
    assert!(b.wait_log(open, wait), "{}", b.log());
    wait_sent(&a_root, "peerb", "1000", &a, &b);

    b.kill_keeping_root();
    let b = start_b();
    assert!(b.wait_log(open, wait), "{}", b.log());
    send("2000");
    wait_sent(&a_root, "peerb", "2000", &a, &b);

    let clock = Clock::now().unwrap();
    store(&b_root).lock_now("mate", &clock).unwrap();
    assert!(b.wait_log(locked, wait), "{}", b.log());
    send("3000");
    thread::sleep(Duration::from_secs(4));
    assert!(queued(&a_root, "peerb", "3000"), "{}", a.log());

    store(&b_root)
        .set_staffing(
            Staffing::Attended,
            Duration::from_secs(600),
            "mate",
            &Clock::now().unwrap(),
        )
        .unwrap();
    wait_sent(&a_root, "peerb", "3000", &a, &b);
}

/// A session that is running when the tap ends may finish. After it the
/// Station stops listening, and a call the modem took in that moment is
/// taken down with nothing sent.
#[test]
fn a_session_may_outlast_the_tap() {
    let tnc = FakeTnc::setup().start();
    let root = temp_root("outlast");
    unlock_before_start(&root, 6);
    let s = spawn(
        &root,
        "testa",
        "a.test",
        "peerb",
        tnc.port,
        Some("on"),
        false,
    );
    let wait = Duration::from_secs(10);
    assert!(tnc.wait_line("LISTEN ON", wait), "{}", s.log());
    let mut ctl = tnc.control.recv_timeout(wait).unwrap();
    let mut data = tnc.data.recv_timeout(wait).unwrap();
    data.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let hello = Hello {
        versions: vec![V0_1, V0_2],
        caps: vec![],
        station: "peerb".into(),
        band: 1,
        sealing: false,
    };
    data.write_all(&hello.encode()).unwrap();
    data.write_all(&wire::encode_offer(&[])).unwrap();
    let mut from_station = data.try_clone().unwrap();
    let mut read_until = |want: u8| loop {
        match read_frame(&mut from_station) {
            Some((t, _)) if t == want => break,
            Some(_) => {}
            None => panic!("no {}\n{}", wire::type_name(want), s.log()),
        }
    };
    read_until(wire::OFFER);

    // The tap runs out, and the session is left alone.
    thread::sleep(Duration::from_secs(8));
    let left = store(&root).opening(&Clock::now().unwrap()).unwrap().left();
    assert_eq!(left, None);
    let lines: Vec<String> = tnc.lines.try_iter().collect();
    assert!(lines.is_empty(), "{lines:?}\n{}", s.log());
    let mut flight = wire::encode_want(&[]);
    flight.extend(wire::encode_empty(wire::END));
    flight.extend(wire::encode_custody(&[]));
    flight.extend(wire::encode_empty(wire::BYE));
    data.write_all(&flight).unwrap();
    read_until(wire::CUSTODY);
    // The peer hangs up. (A lone `BUFFER 0` is not a drain: the Station
    // waits for a non-zero reading first, so it would sit out its drain
    // limit before hanging up itself.)
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    assert!(
        s.wait_log("end: complete", wait),
        "it finished\n{}",
        s.log()
    );
    assert!(tnc.wait_line("LISTEN OFF", wait), "{}", s.log());

    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    assert!(
        s.wait_log("answer peerb: not answered: the radio is locked", wait),
        "{}",
        s.log()
    );
    assert!(tnc.wait_line("DISCONNECT", wait), "{}", s.log());
    assert!(tnc.wait_line("LISTEN OFF", wait), "{}", s.log());
}

/// [`unlock`] before the Station has made its directory.
fn unlock_before_start(root: &Path, seconds: u64) {
    fs::create_dir_all(root).unwrap();
    unlock(root, seconds);
}

/// Lab mode, and so the simulator, runs with the lock off: carried mail
/// goes without a tap.
#[test]
fn lab_mode_runs_with_the_lock_off() {
    let [port_a, port_b] = mercury_pair();
    let a_root = temp_root("lab-a");
    let b_root = temp_root("lab-b");
    fs::create_dir_all(a_root.join("spool").join("out").join("peerb")).unwrap();
    queue(
        &a_root,
        "peerb",
        "2000-carried",
        "carol@c.test",
        "bob@b.test",
    );
    let b = spawn(&b_root, "peerb", "b.test", "testa", port_b, None, false);
    let a = spawn(&a_root, "testa", "a.test", "peerb", port_a, None, true);
    assert!(
        a.wait_log("relay lock: off", Duration::from_secs(10)),
        "{}",
        a.log()
    );
    wait_sent(&a_root, "peerb", "2000-carried", &a, &b);
}

/// Tyrol on #870: carried mail that waits for a tap is no reason to call.
/// With only such mail queued, the Station places no call at all, so it
/// keys nothing for an empty session; after the tap it calls and the item
/// goes.
#[test]
fn held_mail_alone_places_no_call() {
    let [port_a, port_b] = mercury_pair();
    let a_root = temp_root("idle-a");
    let b_root = temp_root("idle-b");
    fs::create_dir_all(a_root.join("spool").join("out").join("peerb")).unwrap();
    queue(
        &a_root,
        "peerb",
        "2000-carried",
        "carol@c.test",
        "bob@b.test",
    );
    let b = spawn(
        &b_root,
        "peerb",
        "b.test",
        "testa",
        port_b,
        Some("off"),
        false,
    );
    let a = spawn(
        &a_root,
        "testa",
        "a.test",
        "peerb",
        port_a,
        Some("on"),
        true,
    );
    assert!(
        a.wait_log("relay lock: on (", Duration::from_secs(10)),
        "{}",
        a.log()
    );
    // Several polls (one a second) with nothing that may go.
    thread::sleep(Duration::from_secs(5));
    let log = a.log();
    assert!(!log.contains("session usage: placed call"), "{log}");
    assert!(!log.contains("CONNECTED"), "{log}");
    assert!(queued(&a_root, "peerb", "2000-carried"));
    // Codex P2 on #870: with no call placed, the item is still listed as
    // waiting for a tap.
    let held = RelayStore::open(&a_root.join("station.db"))
        .unwrap()
        .held()
        .unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(
        (held[0].peer.as_str(), held[0].item.as_str()),
        ("peerb", "2000-carried")
    );

    RelayStore::open(&a_root.join("station.db"))
        .unwrap()
        .tap("peerb", "2000-carried", "skipper", now())
        .unwrap();
    wait_sent(&a_root, "peerb", "2000-carried", &a, &b);
}
