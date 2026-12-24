//! `oceanmail-ocp station --state-db` saves each OCP session's airtime and
//! the item bytes it moved per local account (station #788): the sender's
//! account for mail it sent, each local recipient's for mail it took. Two
//! real Station processes joined by a fake Mercury pair on loopback. No
//! modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use support::{mercury_pair, Spawn, Station};

/// `station` as `mycall` for `domain`, with `peer` as its one known peer,
/// a state database, and a fake sendmail that takes everything. Peer
/// authentication is off (lab mode). Returns the root and the Station.
fn spawn(tag: &str, mycall: &str, domain: &str, peer: &str, port: u16) -> (PathBuf, Station) {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-usage-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(root.join("spool").join("out").join(peer)).unwrap();
    let sendmail = root.join("sendmail");
    fs::write(&sendmail, "#!/bin/sh\ncat >/dev/null\nexit 0\n").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sendmail, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let s = Spawn::station(&root.join("spool"), mycall, port)
        .owns_root(&root)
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
        .spawn();
    (root, s)
}

/// One saved session: `(peer, side, airtime_ms, sent, received)`.
type Session = (String, String, i64, i64, i64);

/// One account row: `(account, direction, bytes)`.
type AccountRow = (String, String, i64);

/// The first saved session that moved item bytes, and its account rows.
fn first_busy_session(db: &Path) -> Option<(Session, Vec<AccountRow>)> {
    let c = rusqlite::Connection::open(db).ok()?;
    let (id, session) = c
        .query_row(
            "SELECT session_id, peer, side, airtime_ms, item_bytes_sent, item_bytes_received \
             FROM ocp_session_usage WHERE item_bytes_sent + item_bytes_received > 0 \
             ORDER BY session_id LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?),
                ))
            },
        )
        .ok()?;
    let mut stmt = c
        .prepare(
            "SELECT account, direction, bytes FROM ocp_session_account_bytes \
             WHERE session_id = ?1 ORDER BY account, direction",
        )
        .ok()?;
    let rows = stmt
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .ok()?
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    Some((session, rows))
}

/// Wait up to 60 s for a busy session in `db`, then fail with both logs.
fn wait_session(db: &Path, a: &Station, b: &Station) -> (Session, Vec<AccountRow>) {
    let t0 = Instant::now();
    loop {
        if let Some(found) = first_busy_session(db) {
            return found;
        }
        assert!(
            t0.elapsed() < Duration::from_secs(60),
            "no session saved in {}\n--- sender log\n{}\n--- receiver log\n{}",
            db.display(),
            a.log(),
            b.log()
        );
        thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn each_station_saves_the_session_per_account_and_a_restart_keeps_it() {
    let [port_a, port_b] = mercury_pair();
    let (rx_root, receiver) = spawn("rx", "peerb", "b.test", "testa", port_b);
    let (tx_root, sender) = spawn("tx", "testa", "a.test", "peerb", port_a);

    // One item from a local account to two local accounts there (Bob named
    // twice, once with a +tag: one account), one relayed through us from
    // another domain.
    let local = "OCEANMAIL-MAIL 1\nfrom Alice@a.test\nrcpt bob@b.test\nrcpt carol@b.test\n\
                 rcpt Bob+news@B.test\n\nSubject: one\n\nhello\n";
    let relayed = "OCEANMAIL-MAIL 1\nfrom zed@c.test\nrcpt dan@b.test\n\nSubject: two\n\nhi\n";
    let out = tx_root.join("spool").join("out").join("peerb");
    fs::write(out.join("1000-local"), local).unwrap();
    fs::write(out.join("1001-relayed"), relayed).unwrap();
    let (l, r) = (local.len() as i64, relayed.len() as i64);

    let rx_db = rx_root.join("station.db");
    let tx_db = tx_root.join("station.db");
    let (placed, sent_rows) = wait_session(&tx_db, &sender, &receiver);
    let (answered, received_rows) = wait_session(&rx_db, &sender, &receiver);

    // The caller: both items' bytes sent, alice's alone on her account.
    assert_eq!((placed.0.as_str(), placed.1.as_str()), ("peerb", "placed"));
    assert_eq!((placed.3, placed.4), (l + r, 0), "{placed:?}");
    assert!(placed.2 > 0, "{placed:?}");
    let row = |a: &str, d: &str, n: i64| (a.to_string(), d.to_string(), n);
    assert_eq!(sent_rows, [row("alice", "sent", l)]);

    // The answering side: both items' bytes taken, each local recipient's
    // account once.
    assert_eq!(
        (answered.0.as_str(), answered.1.as_str()),
        ("testa", "answered")
    );
    assert_eq!((answered.3, answered.4), (0, l + r), "{answered:?}");
    assert_eq!(
        received_rows,
        [
            row("bob", "received", l),
            row("carol", "received", l),
            row("dan", "received", r),
        ]
    );
    assert!(
        receiver.log().contains("session usage: answered testa #"),
        "{}",
        receiver.log()
    );

    // A restart keeps them: after a kill, a new process on the same
    // database finds the session where it was.
    sender.kill_keeping_root();
    let sender = Spawn::station(&tx_root.join("spool"), "testa", port_a)
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--peer-auth", "off", "--local-domains", "a.test"])
        .arg("--state-db")
        .arg(&tx_db)
        .owns_root(&tx_root)
        .spawn();
    assert!(
        sender.wait_log("band 2 selection: on", Duration::from_secs(10)),
        "{}",
        sender.log()
    );
    assert_eq!(
        first_busy_session(&tx_db),
        Some((placed, sent_rows)),
        "{}",
        sender.log()
    );
}
