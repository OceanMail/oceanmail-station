//! The relay lock (station #868, ADR-031): with `OCEANMAIL_RELAY_LOCK=on`
//! and nobody aboard (Unattended, the default), a Station sends its own
//! accounts' mail by radio at once, but mail it carries for another
//! Station waits in the spool until someone taps it. One tap and it goes.
//! Both sides are covered: what a placed call offers, and what an answer
//! offers back. Two real Station processes joined by a fake Mercury pair
//! on loopback. No modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use oceanmail_station::relay_lock::RelayStore;
use support::{mercury_pair, Spawn, Station};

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
        .arg(root.join("station.db"));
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

#[test]
fn carried_mail_waits_for_a_tap_and_own_mail_does_not() {
    let [port_a, port_b] = mercury_pair();
    let a_root = temp_root("a");
    let b_root = temp_root("b");
    // A calls; B only answers. Each has one item of its own and one it carries.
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
    queue(
        &b_root,
        "testa",
        "2000-carried",
        "dave@d.test",
        "alice@a.test",
    );
    let b = spawn(
        &b_root,
        "peerb",
        "b.test",
        "testa",
        port_b,
        Some("on"),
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

    // Own mail goes both ways on the first calls; carried mail does not.
    wait_sent(&a_root, "peerb", "1000-own", &a, &b);
    wait_sent(&b_root, "testa", "1000-own", &a, &b);
    assert!(
        a.wait_log(
            "relay lock: peerb: 1 carried item(s) wait for a tap",
            Duration::from_secs(10)
        ),
        "{}",
        a.log()
    );
    assert!(
        b.wait_log(
            "relay lock: testa: 1 carried item(s) wait for a tap",
            Duration::from_secs(10)
        ),
        "{}",
        b.log()
    );
    // A few more calls: still nothing carried has gone, and each waits in
    // its Station's list, untouched in the queue.
    thread::sleep(Duration::from_secs(4));
    for (root, peer) in [(&a_root, "peerb"), (&b_root, "testa")] {
        assert!(queued(root, peer, "2000-carried"), "{}", a.log());
        assert!(!sent(root, peer, "2000-carried"));
        let held = RelayStore::open(&root.join("station.db"))
            .unwrap()
            .held()
            .unwrap();
        assert_eq!(held.len(), 1, "{held:?}");
        assert_eq!(
            (held[0].peer.as_str(), held[0].item.as_str()),
            (peer, "2000-carried")
        );
    }

    // One tap on each side, and the carried mail goes.
    for (root, peer) in [(&a_root, "peerb"), (&b_root, "testa")] {
        RelayStore::open(&root.join("station.db"))
            .unwrap()
            .tap(peer, "2000-carried", "skipper", now())
            .unwrap();
    }
    wait_sent(&a_root, "peerb", "2000-carried", &a, &b);
    wait_sent(&b_root, "testa", "2000-carried", &a, &b);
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
        Some("on"),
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
