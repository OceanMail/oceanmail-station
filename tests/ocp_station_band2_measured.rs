//! `oceanmail-ocp station --state-db` costs Band 2 items at each route's
//! measured throughput once a placed call has handed items over (station
//! #805, slice 4 of #21), and at `OCEANMAIL_BAND2_ESTIMATE_BPS` before
//! that. The samples are saved in the state database, so a restart keeps
//! them. Two real Station processes joined by a fake Mercury pair on
//! loopback. No modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use support::{mercury_pair, Spawn, Station};

/// `station` as `mycall` for `domain`, with `peer` as its one known peer,
/// a state database under `root`, and a fake sendmail that takes
/// everything. Peer authentication is off (lab mode). Band 2 estimates at
/// the default 1000 bit/s, and samples are kept for the default window.
fn spawn(root: &Path, mycall: &str, domain: &str, peer: &str, port: u16) -> Station {
    fs::create_dir_all(root.join("spool").join("out").join(peer)).unwrap();
    let sendmail = root.join("sendmail");
    fs::write(&sendmail, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sendmail, fs::Permissions::from_mode(0o755)).unwrap();
    }
    Spawn::station(&root.join("spool"), mycall, port)
        .args(["--poll-s", "1", "--pull-s", "0"])
        .args(["--connect-attempts", "1", "--stop-grace-s", "1"])
        .arg("--sendmail")
        .arg(&sendmail)
        .args(["--peer-auth", "off", "--local-domains", domain])
        .arg("--state-db")
        .arg(root.join("station.db"))
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_CONTROL_CAP_SECS")
        .env_remove("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS")
        .env_remove("OCEANMAIL_BAND2_ESTIMATE_BPS")
        .env_remove("OCEANMAIL_TIER_WINDOW_SAMPLES")
        .spawn()
}

fn temp_root(tag: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "oceanmail-ocp-measured-{tag}-{}",
        uuid::Uuid::new_v4()
    ))
}

/// `(delivered_bytes, elapsed_ms)` of each sample saved for `peer`.
fn samples(db: &Path, peer: &str) -> Vec<(i64, i64)> {
    let Ok(c) = rusqlite::Connection::open(db) else {
        return vec![];
    };
    let Ok(mut stmt) = c.prepare(
        "SELECT delivered_bytes, elapsed_ms FROM ocp_route_throughput \
         WHERE peer = ?1 ORDER BY seq",
    ) else {
        return vec![];
    };
    stmt.query_map([peer], |r| Ok((r.get(0)?, r.get(1)?)))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        .unwrap_or_default()
}

/// Wait up to 60 s for `n` samples for `peer` in `db`.
fn wait_samples(db: &Path, peer: &str, n: usize, a: &Station, b: &Station) -> Vec<(i64, i64)> {
    let t0 = Instant::now();
    loop {
        let found = samples(db, peer);
        if found.len() >= n {
            return found;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "{} sample(s) for {peer} in {}\n--- sender log\n{}\n--- receiver log\n{}",
            found.len(),
            db.display(),
            a.log(),
            b.log()
        );
        thread::sleep(Duration::from_millis(200));
    }
}

fn queue(root: &Path, name: &str) -> usize {
    let item = format!(
        "OCEANMAIL-MAIL 1\nfrom alice@a.test\nrcpt bob@b.test\n\nSubject: {name}\n\n{}\n",
        "x".repeat(400)
    );
    fs::write(
        root.join("spool").join("out").join("peerb").join(name),
        &item,
    )
    .unwrap();
    item.len()
}

#[test]
fn a_handed_over_call_sets_the_routes_rate_and_a_restart_keeps_it() {
    let [port_a, port_b] = mercury_pair();
    let rx_root = temp_root("rx");
    let tx_root = temp_root("tx");
    let receiver = spawn(&rx_root, "peerb", "b.test", "testa", port_b);
    let sender = spawn(&tx_root, "testa", "a.test", "peerb", port_a);
    let db = tx_root.join("station.db");

    // No sample yet: the first call is costed at the estimate.
    assert!(
        sender.wait_log(
            "measured throughput: 0 route(s) sampled, last 5 call(s) each",
            Duration::from_secs(10)
        ),
        "{}",
        sender.log()
    );
    let len = queue(&tx_root, "1000-first");
    let first = wait_samples(&db, "peerb", 1, &sender, &receiver);
    assert!(
        sender.wait_log(
            "call peerb: band 2 offers 1 of 1 queued",
            Duration::from_secs(10)
        ),
        "{}",
        sender.log()
    );
    assert!(
        sender
            .log()
            .contains("payload budget (estimated at 1000 bit/s, tier unknown, survival applied)"),
        "{}",
        sender.log()
    );
    // The sample is the item's bytes over the time until custody came back.
    assert_eq!(first[0].0, len as i64, "{first:?}");
    assert!(first[0].1 > 0, "{first:?}");

    // A new process on the same database: its first call to peerb is
    // costed at the route's measured rate, read back from the database.
    sender.kill_keeping_root();
    let sender = spawn(&tx_root, "testa", "a.test", "peerb", port_a);
    assert!(
        sender.wait_log(
            "measured throughput: 1 route(s) sampled, last 5 call(s) each",
            Duration::from_secs(10)
        ),
        "{}",
        sender.log()
    );
    queue(&tx_root, "1001-second");
    wait_samples(&db, "peerb", 2, &sender, &receiver);
    assert!(
        sender.wait_log("payload budget (measured ", Duration::from_secs(10)),
        "{}",
        sender.log()
    );
    assert!(
        !sender.log().contains("payload budget (estimated"),
        "{}",
        sender.log()
    );
    drop(sender);
    drop(receiver);
    let _ = fs::remove_dir_all(&tx_root);
    let _ = fs::remove_dir_all(&rx_root);
}
