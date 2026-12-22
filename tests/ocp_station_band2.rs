//! `oceanmail-ocp station --state-db` picks the items a placed call offers
//! with Band 2 fairness (station #645, slice 3 of #21): each queued item's
//! scope is its sender's account, the charges are saved in the state
//! database, and a restart keeps them. Real process against a fake Mercury
//! TNC on loopback (control port P, data port P+1) that connects every
//! call, reads the caller's HELLO and OFFER, and hangs up. No modem, no
//! radio: INTEGRATION evidence, not RF.
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};

use oceanmail_ocp::wire;

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// One framed message from `r`: `type`, varint length, body.
fn read_frame(r: &mut impl Read) -> Option<(u8, Vec<u8>)> {
    let mut t = [0u8; 1];
    r.read_exact(&mut t).ok()?;
    let mut len: u64 = 0;
    let mut shift = 0;
    loop {
        let mut c = [0u8; 1];
        r.read_exact(&mut c).ok()?;
        len |= u64::from(c[0] & 0x7f) << shift;
        if c[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0u8; usize::try_from(len).ok()?];
    r.read_exact(&mut body).ok()?;
    Some((t[0], body))
}

/// Fake TNC: every `CONNECT` gets `CONNECTED`; the caller's OFFER is read
/// from the data port and its fingerprints passed to the test, then the
/// link is dropped (`DISCONNECTED`), so the items stay queued.
fn fake_tnc() -> (u16, mpsc::Receiver<Vec<wire::Fingerprint>>) {
    let (ctl, data) = loop {
        let ctl = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = ctl.local_addr().unwrap().port();
        if let Some(next) = port.checked_add(1) {
            if let Ok(data) = TcpListener::bind(("127.0.0.1", next)) {
                break (ctl, data);
            }
        }
    };
    let port = ctl.local_addr().unwrap().port();
    let data_conn: Arc<Mutex<Option<TcpStream>>> = Arc::new(Mutex::new(None));
    let held = data_conn.clone();
    thread::spawn(move || {
        for s in data.incoming().flatten() {
            s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
            *held.lock().unwrap() = Some(s);
        }
    });
    let (offer_tx, offers) = mpsc::channel();
    thread::spawn(move || {
        for s in ctl.incoming().flatten() {
            let mut w = s.try_clone().unwrap();
            let data_conn = data_conn.clone();
            let offer_tx = offer_tx.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(s);
                let mut buf = Vec::new();
                while r
                    .read_until(b'\r', &mut buf)
                    .map(|n| n > 0)
                    .unwrap_or(false)
                {
                    let line = String::from_utf8_lossy(&buf).trim().to_string();
                    buf.clear();
                    if line == "DISCONNECT" {
                        let _ = w.write_all(b"DISCONNECTED\r");
                    } else if line.starts_with("CONNECT ") {
                        let _ = w.write_all(b"CONNECTED testa peerb 2300\r");
                        let mut d = match data_conn.lock().unwrap().as_ref() {
                            Some(d) => d.try_clone().unwrap(),
                            None => continue,
                        };
                        // Anything left from the last session (an ERROR or
                        // BYE) is skipped: only this call's OFFER counts.
                        while let Some((t, body)) = read_frame(&mut d) {
                            if t == wire::OFFER {
                                let fps = wire::decode_offer(&body)
                                    .unwrap()
                                    .iter()
                                    .map(|e| e.fp)
                                    .collect();
                                let _ = offer_tx.send(fps);
                                break;
                            }
                        }
                        let _ = w.write_all(b"DISCONNECTED\r");
                    }
                }
            });
        }
    });
    (port, offers)
}

/// A spool whose queue for `peerb` holds one item per `(name, sender)`,
/// each to `b@b.test`. Returns the root and each item's name by its
/// fingerprint.
fn spool(tag: &str, items: &[(&str, &str)]) -> (PathBuf, HashMap<wire::Fingerprint, String>) {
    let root =
        std::env::temp_dir().join(format!("oceanmail-ocp-band2-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("out").join("peerb")).unwrap();
    let names = items
        .iter()
        .map(|(name, sender)| {
            (
                wire::fingerprint(&queue(&root, name, sender)),
                name.to_string(),
            )
        })
        .collect();
    (root, names)
}

/// Queue one item for `peerb` from `sender`; its bytes.
fn queue(root: &Path, name: &str, sender: &str) -> Vec<u8> {
    let item = format!("OCEANMAIL-MAIL 1\nfrom {sender}\nrcpt b@b.test\n\nmessage {name}\n");
    std::fs::write(root.join("out").join("peerb").join(name), &item).unwrap();
    item.into_bytes()
}

struct Station {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Station {
    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// The log once it holds `want`, or after 10 s, whichever is first:
    /// the station writes a line before the test's reader thread takes it
    /// from the pipe (B1 on #737).
    fn log_with(&self, want: &str) -> String {
        let end = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let log = self.log();
            if log.contains(want) || std::time::Instant::now() >= end {
                return log;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `station` with `--state-db`, `a.test` as its local domain, a poll every
/// second and a 1 s route backoff, so a dropped call is retried soon. Band 2
/// estimates at 8 bit/s: an item of about 55 bytes costs about 55 s, so a
/// charge outlasts the test's few seconds of decay. `max_turns` items per
/// call at most.
fn spawn(root: &Path, port: u16, max_turns: u32) -> Station {
    let mut child = Command::new(BIN)
        .args(["station", "--spool"])
        .arg(root)
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--local-domains", "a.test"])
        .arg("--state-db")
        .arg(root.join("station.db"))
        .env("OCEANMAIL_LAB_MODE", "1")
        .env_remove("OCEANMAIL_TNC_HOST")
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_CONTROL_CAP_SECS")
        .env_remove("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS")
        .env_remove("OCEANMAIL_BAND2_LOCAL_WEIGHT")
        .env_remove("OCEANMAIL_BAND2_RELAY_WEIGHT")
        .env("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "1")
        .env("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "1")
        .env("OCEANMAIL_BAND2_ESTIMATE_BPS", "8")
        .env("OCEANMAIL_BAND2_MAX_TURNS", max_turns.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = Arc::new(Mutex::new(String::new()));
    let sink = stderr.clone();
    let mut pipe = child.stderr.take().unwrap();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock()
                .unwrap()
                .push_str(&String::from_utf8_lossy(&buf[..n]));
        }
    });
    Station { child, stderr }
}

/// The names of the items in the first OFFER within 15 s, in offer order.
fn first_offer(
    offers: &mpsc::Receiver<Vec<wire::Fingerprint>>,
    names: &HashMap<wire::Fingerprint, String>,
    s: &Station,
) -> Vec<String> {
    let fps = offers
        .recv_timeout(Duration::from_secs(15))
        .unwrap_or_else(|_| panic!("no OFFER\n{}", s.log()));
    fps.iter()
        .map(|fp| names.get(fp).cloned().unwrap_or_else(|| "?".into()))
        .collect()
}

/// `(identity, usage_nanos)` per Band 2 scope in the state database.
fn charges(db: &Path) -> Vec<(String, String)> {
    let c = rusqlite::Connection::open(db).unwrap();
    let mut stmt = c
        .prepare(
            "SELECT scope_identity, usage_nanos FROM scheduler_fairness_usage \
             ORDER BY scope_identity",
        )
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    rows
}

/// Two accounts with a backlog share one call: the older account's mail
/// does not go first in a block, as it would oldest first.
#[test]
fn two_accounts_with_backlog_share_a_call() {
    let (root, names) = spool(
        "share",
        &[
            ("1000000000001-a1", "a1@a.test"),
            ("1000000000002-a1", "a1@a.test"),
            ("1000000000003-a1", "a1@a.test"),
            ("1000000000004-a2", "a2@a.test"),
            ("1000000000005-a2", "A2@a.test"),
            ("1000000000006-a2", "a2@a.test"),
        ],
    );
    let (port, offers) = fake_tnc();
    let s = spawn(&root, port, 4);
    let offered = first_offer(&offers, &names, &s);
    // Equal usage at first: a1 goes first (the tie-break), then each turn
    // goes to the account with less airtime charged. Oldest first would be
    // a1, a1, a1, a2.
    assert_eq!(
        offered,
        [
            "1000000000001-a1",
            "1000000000004-a2",
            "1000000000002-a1",
            "1000000000005-a2"
        ],
        "{}",
        s.log()
    );
    for want in [
        "band 2 selection: on, up to 4 item(s) per call, 30s teardown reserve",
        "call peerb: band 2 offers 4 of 6 queued",
    ] {
        let log = s.log_with(want);
        assert!(log.contains(want), "{log}");
    }
    drop(s);
    // Both accounts were charged, in the state database, one scope each
    // however the address was spelt.
    let charged = charges(&root.join("station.db"));
    let ids: Vec<&str> = charged.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(ids, ["a1@a.test", "a2@a.test"], "{charged:?}");
    // Nothing was sent: every item is still queued.
    assert_eq!(
        std::fs::read_dir(root.join("out").join("peerb"))
            .unwrap()
            .filter(|e| !e
                .as_ref()
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with('.'))
            .count(),
        6
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// The charges are saved: after a restart, the account served last time
/// waits for the one that was not, though its mail is older.
#[test]
fn a_restart_keeps_the_charges() {
    let (root, names) = spool(
        "restart",
        &[
            ("1000000000001-a1", "a1@a.test"),
            ("1000000000002-a1", "a1@a.test"),
            ("1000000000003-a2", "a2@a.test"),
        ],
    );
    let (port, offers) = fake_tnc();
    let s = spawn(&root, port, 1);
    assert_eq!(
        first_offer(&offers, &names, &s),
        ["1000000000001-a1"],
        "{}",
        s.log()
    );
    drop(s);
    assert!(
        charges(&root.join("station.db"))
            .iter()
            .any(|(id, _)| id == "a1@a.test"),
        "a1's charge is saved"
    );

    // A new process on the same database. A fresh ledger would tie and
    // serve a1 again (its mail is oldest); the kept charge serves a2.
    let (port, offers) = fake_tnc();
    let s = spawn(&root, port, 1);
    let offered = first_offer(&offers, &names, &s);
    assert_eq!(offered, ["1000000000003-a2"], "{}", s.log());
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
