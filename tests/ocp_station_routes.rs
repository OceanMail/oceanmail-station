//! `oceanmail-ocp station --state-db` asks the durable route backoff before
//! each call it places (station #625, slice 1 of #21). Real process against
//! a fake Mercury TNC on loopback (control port P, data port P+1) that never
//! connects a call: every `CONNECT` gets `DISCONNECTED`. No modem, no radio.
//!
//! The same database holds the lease per call and the airtime ledger
//! (station #643, slice 2): placed calls and answered sessions are metered
//! there, and a dial that uses up the lease starts no session.
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use oceanmail_ocp::wire::{self, Hello, V0_1, V0_2};

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// Fake TNC: answers every `CONNECT` with `DISCONNECTED`, passes each
/// control line to the test, and hands it each control and data connection.
struct FakeTnc {
    port: u16,
    control: mpsc::Receiver<TcpStream>,
    data: mpsc::Receiver<TcpStream>,
    lines: mpsc::Receiver<String>,
}

fn fake_tnc() -> FakeTnc {
    fake_tnc_with(false)
}

/// With `late_connect`, the first `CONNECT` gets no answer at all and the
/// second gets `CONNECTED testa peerb`: a dial that connects only on its
/// second attempt.
fn fake_tnc_with(late_connect: bool) -> FakeTnc {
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
        let mut held = Vec::new();
        for s in data.incoming().flatten() {
            let _ = data_tx.send(s.try_clone().unwrap());
            held.push(s);
        }
    });
    let (ctl_tx, control) = mpsc::channel();
    let (line_tx, lines) = mpsc::channel();
    thread::spawn(move || {
        for s in ctl.incoming().flatten() {
            let mut w = s.try_clone().unwrap();
            let _ = ctl_tx.send(s.try_clone().unwrap());
            let line_tx = line_tx.clone();
            thread::spawn(move || {
                let mut r = BufReader::new(s);
                let mut buf = Vec::new();
                let mut connects = 0;
                while r
                    .read_until(b'\r', &mut buf)
                    .map(|n| n > 0)
                    .unwrap_or(false)
                {
                    let line = String::from_utf8_lossy(&buf).trim().to_string();
                    buf.clear();
                    if line.starts_with("CONNECT ") {
                        connects += 1;
                    }
                    let reply: &[u8] = match (late_connect, connects) {
                        _ if line == "DISCONNECT" => b"DISCONNECTED\r",
                        _ if !line.starts_with("CONNECT ") => b"",
                        (true, 1) => b"",
                        (true, 2) => b"CONNECTED testa peerb 2300\r",
                        _ => b"DISCONNECTED\r",
                    };
                    let _ = w.write_all(reply);
                    let _ = line_tx.send(line);
                }
            });
        }
    });
    FakeTnc {
        port,
        control,
        data: data_rx,
        lines,
    }
}

impl FakeTnc {
    /// The `CONNECT` lines seen within `limit`.
    fn connects_within(&self, limit: Duration) -> usize {
        let end = Instant::now() + limit;
        let mut n = 0;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(l) if l.starts_with("CONNECT ") => n += 1,
                Ok(_) => continue,
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        n
    }

    /// Wait for the first `CONNECT`; false if none comes within `limit`.
    fn first_connect(&self, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(l) if l.starts_with("CONNECT ") => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
        false
    }
}

struct Station {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Station {
    fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Wait until the log holds `want`; false after `limit`.
    fn wait_log(&self, want: &str, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while Instant::now() < end {
            if self.log().contains(want) {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A spool with one item queued for `peerb`, so a call to it is always due.
fn spool(tag: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("oceanmail-ocp-routes-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("out").join("peerb");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(
        out.join("m1"),
        b"OCEANMAIL-MAIL 1\nfrom a@a.test\nrcpt b@b.test\n\nhi\n",
    )
    .unwrap();
    root
}

/// Start `station` polling every second, one dial attempt per call and no
/// pulls, with `--state-db db` when given. Route backoff settings are the
/// defaults (60 s base), longer than any test here waits.
fn spawn(root: &Path, port: u16, db: Option<&Path>) -> Station {
    spawn_with(root, port, db, 1, &[])
}

/// [`spawn`] with `attempts` dial attempts per call and extra policy
/// settings in the environment. Lease settings are the defaults unless
/// `env` sets them.
fn spawn_with(
    root: &Path,
    port: u16,
    db: Option<&Path>,
    attempts: u32,
    env: &[(&str, &str)],
) -> Station {
    let mut cmd = Command::new(BIN);
    cmd.args(["station", "--spool"])
        .arg(root)
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts"])
        .arg(attempts.to_string())
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"]);
    if let Some(db) = db {
        cmd.arg("--state-db").arg(db);
    }
    cmd.env("OCEANMAIL_LAB_MODE", "1")
        .env_remove("OCEANMAIL_TNC_HOST")
        .env_remove("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS")
        .env_remove("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS")
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_CONTROL_CAP_SECS");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd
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

#[test]
fn without_state_db_a_failing_peer_is_dialled_at_every_pass() {
    let root = spool("off");
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, None);
    assert!(
        tnc.first_connect(Duration::from_secs(10)),
        "first call\n{}",
        s.log()
    );
    let again = tnc.connects_within(Duration::from_secs(4));
    assert!(again >= 2, "{again} more dials\n{}", s.log());
    assert!(s.log().contains("route admission: off (no --state-db)"));
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_failed_dial_backs_off_and_a_restart_keeps_it() {
    let root = spool("on");
    let db = root.join("station.db");
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, Some(&db));
    assert!(
        tnc.first_connect(Duration::from_secs(10)),
        "first call\n{}",
        s.log()
    );
    // About four idle passes: none dials peerb again.
    assert_eq!(
        tnc.connects_within(Duration::from_secs(4)),
        0,
        "{}",
        s.log()
    );
    let log = s.log();
    assert!(
        log.contains("route admission: on, 0 peer(s) on record"),
        "{log}"
    );
    assert!(log.contains("call peerb: no session"), "{log}");
    assert_eq!(
        log.matches("call peerb: backing off, retry in").count(),
        1,
        "logged once\n{log}"
    );
    drop(s);

    // A new process on the same database: the backoff is still owed.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, Some(&db));
    assert!(
        s.wait_log(
            "route admission: on, 1 peer(s) on record, 1 backing off",
            Duration::from_secs(10)
        ),
        "{}",
        s.log()
    );
    assert_eq!(
        tnc.connects_within(Duration::from_secs(4)),
        0,
        "{}",
        s.log()
    );
    assert!(s.log().contains("call peerb: backing off, retry in"));
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// The responder side of a session runs: the caller's HELLO and an empty
/// OFFER go in, the station's HELLO comes back. Gives the control
/// connection back, so the caller can hang up.
fn answers_a_call(tnc: &FakeTnc) -> TcpStream {
    let mut ctl = tnc
        .control
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened its control connection");
    let mut data = tnc
        .data
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened its data connection");
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    let hello = Hello {
        versions: vec![V0_1, V0_2],
        caps: vec![],
        station: "peerb".into(),
        band: 1,
        sealing: false,
    };
    let mut flight = hello.encode();
    flight.extend(wire::encode_offer(&[]));
    data.write_all(&flight).unwrap();
    data.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    let mut first = [0u8; 1];
    data.read_exact(&mut first)
        .expect("station answered the caller's first flight");
    assert_eq!(first[0], wire::HELLO, "the responder's first frame");
    ctl
}

#[test]
fn an_unreadable_store_places_no_calls_and_still_answers() {
    let root = spool("corrupt");
    let db = root.join("station.db");
    let c = rusqlite::Connection::open(&db).unwrap();
    oceanmail_station::scheduler_store::initialize(&c).unwrap();
    c.execute(
        "INSERT INTO scheduler_route_backoff VALUES ('peerb', 1, 'soon', NULL)",
        [],
    )
    .unwrap();
    drop(c);
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, Some(&db));
    assert!(
        s.wait_log("route admission: state unknown", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    assert!(s.log().contains("no automatic calls"), "{}", s.log());
    assert_eq!(
        tnc.connects_within(Duration::from_secs(4)),
        0,
        "{}",
        s.log()
    );
    let _ = answers_a_call(&tnc);
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_state_db_that_cannot_be_opened_stops_start_up() {
    let root = spool("noopen");
    let db = root.join("no-such-dir").join("station.db");
    let tnc = fake_tnc();
    let mut s = spawn(&root, tnc.port, Some(&db));
    let end = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = s.child.try_wait().unwrap() {
            break st;
        }
        assert!(Instant::now() < end, "still running\n{}", s.log());
        thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success());
    thread::sleep(Duration::from_millis(100));
    assert!(s.log().contains("--state-db"), "{}", s.log());
    let _ = std::fs::remove_dir_all(&root);
}

/// `(placed_ms, answered_ms, days)` over the airtime ledger.
fn airtime(db: &Path) -> (i64, i64, i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT COALESCE(SUM(placed_ms), 0), COALESCE(SUM(answered_ms), 0), COUNT(*) \
             FROM ocp_airtime",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[test]
fn a_placed_call_and_an_answered_session_are_metered_and_a_restart_keeps_them() {
    let root = spool("airtime");
    let db = root.join("station.db");
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, Some(&db));
    assert!(
        s.wait_log("airtime: placed call peerb", Duration::from_secs(10)),
        "the failed dial is metered\n{}",
        s.log()
    );
    assert!(
        s.log()
            .contains("lease per call: on, 600s per placed call, dial attempts up to 120s"),
        "{}",
        s.log()
    );
    // peerb now backs off, so the next call is one it places to us.
    let mut ctl = answers_a_call(&tnc);
    thread::sleep(Duration::from_millis(1200));
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    assert!(
        s.wait_log("airtime: answered peerb 1s", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    drop(s);
    let (_placed, answered, days) = airtime(&db);
    assert_eq!(days, 1, "one row for today");
    assert!(answered >= 1000, "{answered} ms answered");

    // A new process on the same database starts from the day's totals.
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, Some(&db));
    assert!(
        s.wait_log(
            "airtime today placed 0s, answered 1s",
            Duration::from_secs(10)
        ),
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn without_state_db_nothing_is_metered() {
    let root = spool("airtime-off");
    let tnc = fake_tnc();
    let s = spawn(&root, tnc.port, None);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    assert!(
        s.wait_log("call peerb: no session", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    let log = s.log();
    assert!(log.contains("lease per call: off (no --state-db)"), "{log}");
    assert!(!log.contains("airtime:"), "{log}");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_dial_stops_when_it_has_used_up_the_lease() {
    let root = spool("lease");
    let db = root.join("station.db");
    let tnc = fake_tnc_with(true);
    // A 1 s lease and 3 attempts: the first attempt waits the whole 1 s
    // and no second CONNECT is sent, so the peer that would answer the
    // second is never connected and then dropped (#677 review C2).
    let s = spawn_with(
        &root,
        tnc.port,
        Some(&db),
        3,
        &[
            ("OCEANMAIL_LEASE_SECS", "1"),
            ("OCEANMAIL_LEASE_CONTROL_CAP_SECS", "1"),
        ],
    );
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    assert!(
        s.wait_log(
            "call peerb: no session (the dial used up the lease)",
            Duration::from_secs(10)
        ),
        "{}",
        s.log()
    );
    assert_eq!(
        tnc.connects_within(Duration::from_secs(3)),
        0,
        "no second attempt, then backing off\n{}",
        s.log()
    );
    let log = s.log();
    assert!(log.contains("dial attempts up to 1s"), "{log}");
    assert!(log.contains("airtime: placed call peerb 1s"), "{log}");
    assert!(!log.contains("call peerb: rc="), "a session ran\n{log}");
    assert!(log.contains("call peerb: backing off"), "{log}");
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}

/// Station #644: `state-check` says whether the scheduler state reads back,
/// for `oceanmail-station-doctor`, and changes nothing.
#[test]
fn state_check_reports_a_damaged_store_without_changing_it() {
    let root = spool("check");
    let db = root.join("station.db");
    let check = |db: &Path| {
        let out = Command::new(BIN)
            .args(["state-check", "--state-db"])
            .arg(db)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        )
    };
    let (code, line) = check(&db);
    assert_eq!(code, Some(2), "{line}");
    assert!(line.starts_with("cannot open "), "{line}");
    assert!(!db.exists(), "the check created nothing");

    let c = rusqlite::Connection::open(&db).unwrap();
    oceanmail_station::scheduler_store::initialize(&c).unwrap();
    assert_eq!(
        check(&db),
        (
            Some(0),
            "scheduler state readable: 0 peer(s) on record, 0 backing off\nairtime: none yet"
                .into()
        )
    );
    c.execute(
        "INSERT INTO scheduler_route_backoff VALUES ('peerb', 1, 'soon', NULL)",
        [],
    )
    .unwrap();
    let (code, line) = check(&db);
    assert_eq!(code, Some(1), "{line}");
    assert!(line.starts_with("scheduler state refused: "), "{line}");
    let kept: String = c
        .query_row(
            "SELECT backoff_remaining_nanos FROM scheduler_route_backoff",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        kept, "soon",
        "the damaged row is left for the administrator"
    );
    drop(c);
    let _ = std::fs::remove_dir_all(&root);
}

/// Station #733: `state-check` also reports the airtime ledger, read-only:
/// today's totals, none yet, or refused (exit 1) for a table the link would
/// not start on. The database file's bytes don't change.
#[test]
fn state_check_reports_the_airtime_ledger_without_changing_it() {
    let root = spool("ledger");
    let db = root.join("station.db");
    let check = |db: &Path| {
        let before = std::fs::read(db).unwrap();
        let out = Command::new(BIN)
            .args(["state-check", "--state-db"])
            .arg(db)
            .output()
            .unwrap();
        assert_eq!(std::fs::read(db).unwrap(), before, "the check wrote");
        let lines = String::from_utf8_lossy(&out.stdout).to_string();
        let airtime = lines
            .lines()
            .find(|l| l.starts_with("airtime: "))
            .unwrap_or_default()
            .to_string();
        (out.status.code(), airtime, lines)
    };

    // No table: none yet (scheduler tables there or not).
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE unrelated (x)")
        .unwrap();
    let (code, airtime, all) = check(&db);
    assert_eq!(
        (code, airtime.as_str()),
        (Some(0), "airtime: none yet"),
        "{all}"
    );
    assert!(
        all.starts_with("scheduler state readable: none stored yet\n"),
        "{all}"
    );

    // A readable ledger: today's totals.
    let today = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        / 86_400;
    oceanmail_station::ocp_airtime::AirtimeLedger::open(&db)
        .unwrap()
        .add(
            today,
            oceanmail_station::ocp_airtime::Airtime::Placed,
            Duration::from_secs(42),
        )
        .unwrap();
    let (code, airtime, all) = check(&db);
    assert_eq!(
        (code, airtime.as_str()),
        (Some(0), "airtime: today placed 42s, answered 0s"),
        "{all}"
    );

    // Wrong columns: refused, and the link does not start on it.
    let bad = root.join("bad.db");
    rusqlite::Connection::open(&bad)
        .unwrap()
        .execute_batch("CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY, seconds INTEGER)")
        .unwrap();
    let (code, airtime, all) = check(&bad);
    assert_eq!(code, Some(1), "{all}");
    assert_eq!(airtime, "airtime: refused (no placed_ms column)", "{all}");
    assert!(
        all.starts_with("scheduler state readable: none stored yet\n"),
        "{all}"
    );
    let tnc = fake_tnc();
    let mut s = spawn(&root, tnc.port, Some(&bad));
    let end = Instant::now() + Duration::from_secs(20);
    while s.child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "the link started:\n{}", s.log());
        thread::sleep(Duration::from_millis(50));
    }
    assert!(!s.child.try_wait().unwrap().unwrap().success());
    thread::sleep(Duration::from_millis(200));
    assert!(
        s.log().contains("ocp_airtime: no placed_ms column"),
        "{}",
        s.log()
    );
    drop(s);
    let _ = std::fs::remove_dir_all(&root);
}
