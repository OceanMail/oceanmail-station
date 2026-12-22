//! `oceanmail-ocp station --state-db` asks the durable route backoff before
//! each call it places (station #625, slice 1 of #21). Real process against
//! a fake Mercury TNC on loopback (control port P, data port P+1) that never
//! connects a call: every `CONNECT` gets `DISCONNECTED`. No modem, no radio.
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
                while r
                    .read_until(b'\r', &mut buf)
                    .map(|n| n > 0)
                    .unwrap_or(false)
                {
                    let line = String::from_utf8_lossy(&buf).trim().to_string();
                    buf.clear();
                    if line.starts_with("CONNECT ") || line == "DISCONNECT" {
                        let _ = w.write_all(b"DISCONNECTED\r");
                    }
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
    let mut cmd = Command::new(BIN);
    cmd.args(["station", "--spool"])
        .arg(root)
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"]);
    if let Some(db) = db {
        cmd.arg("--state-db").arg(db);
    }
    let mut child = cmd
        .env("OCEANMAIL_LAB_MODE", "1")
        .env_remove("OCEANMAIL_TNC_HOST")
        .env_remove("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS")
        .env_remove("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS")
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
/// OFFER go in, the station's HELLO comes back.
fn answers_a_call(tnc: &FakeTnc) {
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
    answers_a_call(&tnc);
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
            "scheduler state readable: 0 peer(s) on record, 0 backing off".into()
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
