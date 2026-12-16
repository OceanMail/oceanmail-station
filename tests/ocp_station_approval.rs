//! Station #345 (ADR-016, gate OCP-10): `oceanmail-ocp station` with
//! `--approval-db` wants only the items the approval store has approved.
//! Real process against a fake Mercury TNC on loopback (control port P,
//! data port P+1); the test plays the calling peer with the OCP library.
//!
//! The peer offers three registered items: one approved, one waiting, one
//! declined. Only the approved item gets custody; the other two get no WANT
//! and no CUSTODY and stay on offer. Once the waiting item is approved, the
//! next session pulls it. Without `--approval-db` (the default, and the S0
//! lab runs) every offered item is pulled.
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use oceanmail_station::delivery_approval::{store, Notice, SizeLimits, WaitReason};
use oceanmail_station::ocp::session::{
    call_exchange, CallerConfig, CallerReport, LinkSignals, OutItem, SessionEnd,
};
use oceanmail_station::ocp::store::ItemStore;
use oceanmail_station::ocp::wire::{fingerprint, CustodyStatus};
use rusqlite::Connection;

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// Fake TNC: answers `DISCONNECT` with `DISCONNECTED` and hands the test
/// the control stream and the data connection.
struct FakeTnc {
    port: u16,
    control: mpsc::Receiver<TcpStream>,
    data: mpsc::Receiver<TcpStream>,
}

fn fake_tnc() -> FakeTnc {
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
    let (data_tx, data_rx) = mpsc::channel();
    thread::spawn(move || {
        for s in data.incoming().flatten() {
            let _ = data_tx.send(s);
        }
    });
    let (ctl_tx, control) = mpsc::channel();
    thread::spawn(move || {
        for s in ctl.incoming().flatten() {
            let mut w = s.try_clone().unwrap();
            let _ = ctl_tx.send(s.try_clone().unwrap());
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
                    }
                }
            });
        }
    });
    FakeTnc {
        port,
        control,
        data: data_rx,
    }
}

struct Station {
    child: Child,
    root: PathBuf,
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-approval-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    root
}

/// `station` for `testa` with `peerb` as its one known peer (nothing queued
/// for it), never calling on its own; `approval_db` adds `--approval-db`.
fn spawn(root: &Path, port: u16, approval_db: Option<&Path>) -> Station {
    std::fs::create_dir_all(root.join("spool").join("out").join("peerb")).unwrap();
    let mut cmd = Command::new(BIN);
    cmd.args(["station", "--spool"])
        .arg(root.join("spool"))
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        .args(["--poll-s", "3600", "--pull-s", "0", "--stop-grace-s", "1"])
        .args(["--sendmail", "/bin/false", "--peer-auth", "off"])
        .args(["--accept-rcpt-domains", "*"])
        .env("OCEANMAIL_LAB_MODE", "1")
        .env_remove("OCEANMAIL_TNC_HOST")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(root.join("station.log")).unwrap());
    if let Some(db) = approval_db {
        cmd.arg("--approval-db").arg(db);
    }
    Station {
        child: cmd.spawn().unwrap(),
        root: root.to_path_buf(),
    }
}

fn mail(n: u8) -> OutItem {
    OutItem {
        data: format!(
            "OCEANMAIL-MAIL 1\nfrom skipper@peerb.test\nrcpt ann@testa.test\n\nmessage {n}: {}\n",
            "x".repeat(200 * n as usize)
        )
        .into_bytes(),
        band: 1,
        sealed: false,
    }
}

/// The TNC as the station opened it: the control stream, and the fake's
/// data connections (the station opens a fresh one for each session).
struct Link {
    tnc: FakeTnc,
    ctl: TcpStream,
}

fn connect(tnc: FakeTnc) -> Link {
    let ctl = tnc
        .control
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened the TNC control port");
    Link { tnc, ctl }
}

/// `peerb` calls `testa`, offers `items` and hangs up; returns the
/// caller's report.
async fn session(link: &mut Link, items: &[OutItem]) -> CallerReport {
    let data = link
        .tnc
        .data
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened a TNC data connection");
    data.set_nonblocking(true).unwrap();
    let mut data = tokio::net::TcpStream::from_std(data).unwrap();
    link.ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let cfg = CallerConfig::new("peerb", 1, false);
    let (r, w) = data.split();
    let report = tokio::time::timeout(
        Duration::from_secs(30),
        call_exchange(&cfg, items, None, LinkSignals::default(), r, w),
    )
    .await
    .expect("session finished")
    .expect("items accepted");
    // The caller hangs up, as the far end does over the air.
    link.ctl.write_all(b"DISCONNECTED\r").unwrap();
    report
}

fn register(db: &Path, items: &[OutItem]) -> Connection {
    let mut conn = Connection::open(db).unwrap();
    store::initialize(&conn).unwrap();
    for it in items {
        let notice = Notice {
            sender: "skipper@peerb.test".into(),
            message_bytes: it.data.len() as u64,
            attachment_bytes: vec![],
        };
        store::register(
            &mut conn,
            "ann",
            &fingerprint(&it.data),
            &notice,
            &SizeLimits::default(),
            WaitReason::Queued,
            100,
        )
        .unwrap();
    }
    conn
}

/// Item files the station holds in its inbound spool.
fn held(root: &Path) -> usize {
    std::fs::read_dir(root.join("spool").join("in"))
        .map(|d| d.flatten().count())
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread")]
async fn station_wants_only_approved_items_and_pulls_a_later_approval() {
    let root = temp_root("on");
    let db = root.join("station.db");
    let items = [mail(1), mail(2), mail(3)];
    let fps: Vec<_> = items.iter().map(|i| fingerprint(&i.data)).collect();
    let mut conn = register(&db, &items);
    store::user_approve(&mut conn, "ann", &fps[0], WaitReason::Queued, "ann", 101).unwrap();
    store::user_decline(&mut conn, "ann", &fps[2], "ann", 102).unwrap();

    let tnc = fake_tnc();
    let _station = spawn(&root, tnc.port, Some(&db));
    let mut link = connect(tnc);

    // Approved: custody. Waiting and declined: no WANT, no CUSTODY.
    let c = session(&mut link, &items).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored), None, None]);
    assert_eq!(c.item_bytes_sent, items[0].data.len() as u64);
    // #358: the approved item's record shows it arrived (custody 0); the
    // others are untouched.
    wait_state(&conn, &fps[0], "downloaded");
    assert_eq!(state(&conn, &fps[1]), "notice_received");
    assert_eq!(state(&conn, &fps[2]), "declined");

    // The waiting item is approved; the next session pulls it. The
    // declined one stays on offer, still unwanted.
    store::user_approve(&mut conn, "ann", &fps[1], WaitReason::Queued, "ann", 200).unwrap();
    let c = session(&mut link, &items[1..]).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored), None]);
    assert_eq!(c.item_bytes_sent, items[1].data.len() as u64);
    wait_state(&conn, &fps[1], "downloaded");
    assert_eq!(state(&conn, &fps[2]), "declined");
    // Each arrival is one progress entry at the full size, then one
    // completion, at the time the session ended; nothing claims more.
    for fp in &fps[..2] {
        let trail = store::evidence(&conn, "ann", fp).unwrap();
        let names: Vec<_> = trail.iter().map(|e| e.to_state.as_str()).collect();
        assert_eq!(
            names,
            [
                "notice_received",
                "approved",
                "download_in_progress",
                "downloaded"
            ]
        );
        assert!(trail[3].at_unix >= trail[1].at_unix && trail[3].actor.is_none());
    }
}

/// Apollo's case on #494: every byte of an approved item arrived, but the
/// session broke before CUSTODY. The next offer finds it held, so the
/// station gives CUSTODY 0 without asking the selection; the record must
/// still end at downloaded, not stay in progress.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_held_before_the_session_is_recorded_when_custody_is_given() {
    let root = temp_root("held");
    let db = root.join("station.db");
    let items = [mail(2)];
    let fp = fingerprint(&items[0].data);
    let mut conn = register(&db, &items);
    store::user_approve(&mut conn, "ann", &fp, WaitReason::Queued, "ann", 101).unwrap();
    let inbox = ItemStore::open(root.join("spool").join("in")).unwrap();
    inbox.write(&fp, 0, &items[0].data).unwrap();
    let len = items[0].data.len() as u64;
    store::record_transit(&mut conn, &fp, len, None, 150).unwrap();
    assert_eq!(state(&conn, &fp), "download_in_progress");

    let tnc = fake_tnc();
    let _station = spawn(&root, tnc.port, Some(&db));
    let mut link = connect(tnc);
    let c = session(&mut link, &items).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored)]);
    assert_eq!(c.item_bytes_sent, 0, "nothing sent again");
    wait_state(&conn, &fp, "downloaded");
    let trail = store::evidence(&conn, "ann", &fp).unwrap();
    let names: Vec<_> = trail.iter().map(|e| e.to_state.as_str()).collect();
    assert_eq!(
        names,
        [
            "notice_received",
            "approved",
            "download_in_progress",
            "downloaded"
        ]
    );
}

/// Primary's review of #494: the approval store cannot be written just
/// after CUSTODY 0 (another writer holds it past the busy timeout). The
/// custody stands and the record stays approved; once the store is free,
/// the next session's pass replays the completion from the custody log.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_the_store_missed_is_replayed_on_the_next_pass() {
    let root = temp_root("replay-pass");
    let db = root.join("station.db");
    let items = [mail(1), mail(2)];
    let fps: Vec<_> = items.iter().map(|i| fingerprint(&i.data)).collect();
    let mut conn = register(&db, &items);
    store::user_approve(&mut conn, "ann", &fps[0], WaitReason::Queued, "ann", 101).unwrap();

    let tnc = fake_tnc();
    let _station = spawn(&root, tnc.port, Some(&db));
    let mut link = connect(tnc);
    let lock = hold_write_lock(&db);
    let c = session(&mut link, &items[..1]).await;
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored)]);
    wait_log(&root, "transit not recorded");
    assert_eq!(state(&conn, &fps[0]), "approved");
    drop(lock);

    // The next session moves nothing for this item (its peer cleared it
    // after CUSTODY 0); the pass replays the completion.
    let c = session(&mut link, &items[1..]).await;
    assert_eq!(c.custody, vec![None]);
    wait_state(&conn, &fps[0], "downloaded");
    assert_eq!(state(&conn, &fps[1]), "notice_received");
}

/// As above, but the Station stops before the store is free: start-up
/// replays the completion from the custody log.
#[tokio::test(flavor = "multi_thread")]
async fn a_completion_the_store_missed_is_replayed_at_start_up() {
    let root = temp_root("replay-start");
    let db = root.join("station.db");
    let items = [mail(1)];
    let fp = fingerprint(&items[0].data);
    let mut conn = register(&db, &items);
    store::user_approve(&mut conn, "ann", &fp, WaitReason::Queued, "ann", 101).unwrap();

    let tnc = fake_tnc();
    let mut first = spawn(&root, tnc.port, Some(&db));
    let mut link = connect(tnc);
    let lock = hold_write_lock(&db);
    let c = session(&mut link, &items).await;
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored)]);
    wait_log(&root, "transit not recorded");
    // Stopped, keeping its spool for the restart.
    first.child.kill().unwrap();
    first.child.wait().unwrap();
    std::mem::forget(first);
    drop(lock);
    assert_eq!(state(&conn, &fp), "approved");

    let tnc = fake_tnc();
    let _station = spawn(&root, tnc.port, Some(&db));
    wait_state(&conn, &fp, "downloaded");
}

/// Another writer holding the approval store: an open write transaction
/// (readers, such as the selection, still read it). Dropped, it rolls back.
fn hold_write_lock(db: &Path) -> Connection {
    let c = Connection::open(db).unwrap();
    c.execute_batch("BEGIN IMMEDIATE; UPDATE delivery_approval_items SET account_id = account_id")
        .unwrap();
    c
}

fn wait_log(root: &Path, text: &str) {
    let end = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let log = std::fs::read_to_string(root.join("station.log")).unwrap_or_default();
        if log.contains(text) {
            return;
        }
        assert!(std::time::Instant::now() < end, "no {text:?} in:\n{log}");
        thread::sleep(Duration::from_millis(50));
    }
}

fn state(conn: &Connection, fp: &oceanmail_station::ocp::wire::Fingerprint) -> &'static str {
    store::item(conn, "ann", fp).unwrap().state().name()
}

/// The station records transit just after the session, so allow it a
/// moment.
fn wait_state(conn: &Connection, fp: &oceanmail_station::ocp::wire::Fingerprint, want: &str) {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while state(conn, fp) != want {
        assert!(
            std::time::Instant::now() < end,
            "state {} (want {want})",
            state(conn, fp)
        );
        thread::sleep(Duration::from_millis(25));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn without_approval_db_every_offered_item_is_wanted() {
    let root = temp_root("off");
    let items = [mail(1), mail(2), mail(3)];
    let tnc = fake_tnc();
    let _station = spawn(&root, tnc.port, None);
    let mut link = connect(tnc);
    let c = session(&mut link, &items).await;
    assert_eq!(c.end, SessionEnd::Complete);
    assert_eq!(c.custody, vec![Some(CustodyStatus::Stored); 3]);
    assert!(held(&root) >= 3, "items stored in the inbound spool");
}

#[test]
fn an_approval_db_that_cannot_be_opened_stops_start_up() {
    let root = temp_root("bad");
    // A directory is not a database.
    let bad = root.join("not-a-db");
    std::fs::create_dir_all(&bad).unwrap();
    let out = Command::new(BIN)
        .args(["station", "--spool"])
        .arg(root.join("spool"))
        .args(["--mycall", "testa", "--tnc-port", "1", "--peer-auth", "off"])
        .arg("--approval-db")
        .arg(&bad)
        .env("OCEANMAIL_LAB_MODE", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(!out.status.success(), "station must not start");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--approval-db"), "{err}");
}
