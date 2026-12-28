//! `oceanmail-ocp station --state-db` charges the airtime ledger with our
//! own TX time, measured from Mercury's `PTT ON` / `PTT OFF` control lines
//! (station #714, slice 2 of the airtime brief on #7), and with the wall
//! time only when the TNC sends none. Real process against a fake Mercury
//! TNC on loopback (control port P, data port P+1); the test writes the
//! PTT lines itself. No modem, no radio: INTEGRATION evidence, not RF.
mod support;

use std::{
    io::Write,
    net::TcpStream,
    path::{Path, PathBuf},
    thread,
    time::Duration,
};

use support::{FakeTnc, OnConnect, Spawn, Station};

/// A spool with a queue for `peerb`, holding one item when `mail`, so a
/// call to it is due; empty, the station only answers.
fn spool(tag: &str, mail: bool) -> PathBuf {
    let root = std::env::temp_dir().join(format!("oceanmail-ocp-ptt-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let out = root.join("out").join("peerb");
    std::fs::create_dir_all(&out).unwrap();
    if mail {
        std::fs::write(
            out.join("m1"),
            b"OCEANMAIL-MAIL 1\nfrom a@a.test\nrcpt b@b.test\n\nhi\n",
        )
        .unwrap();
    }
    root
}

/// `station` with `--state-db`, polling every second, one dial attempt
/// per call, no pulls, and `env` on top of the default policy.
fn spawn(root: &Path, port: u16, env: &[(&str, &str)]) -> Station {
    let mut cmd = Spawn::new(root, port)
        .args(["--poll-s", "1", "--pull-s", "0", "--connect-attempts", "1"])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .arg("--state-db")
        .arg(root.join("station.db"))
        .env_remove("OCEANMAIL_LEASE_SECS")
        .env_remove("OCEANMAIL_LEASE_CONTROL_CAP_SECS")
        .env_remove("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS")
        .owns_root(root);
    for (k, v) in env {
        cmd = cmd.env(k, v);
    }
    cmd.spawn()
}

/// `(placed_ms, answered_ms)` today in the airtime ledger.
fn airtime(db: &Path) -> (i64, i64) {
    rusqlite::Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT COALESCE(SUM(placed_ms), 0), COALESCE(SUM(answered_ms), 0) FROM ocp_airtime",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
}

/// The station's control connection, once it has sent `LISTEN ON` (which
/// starts a PTT count, so lines before it would not count).
fn control(tnc: &FakeTnc, s: &Station) -> TcpStream {
    let ctl = tnc
        .control
        .recv_timeout(Duration::from_secs(10))
        .expect("station opened its control connection");
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(10)),
        "{}",
        s.log()
    );
    ctl
}

/// The station's airtime line for `who` (`placed call peerb`, `answered
/// peerx`), once it is logged. The ledger is saved before the line is
/// written, so [`airtime`] can be read after this.
fn airtime_line(s: &Station, who: &str) -> String {
    let prefix = format!("airtime: {who} ");
    assert!(s.wait_log(&prefix, Duration::from_secs(15)), "{}", s.log());
    let log = s.log();
    log.lines()
        .find(|l| l.contains(&prefix))
        .unwrap_or_else(|| panic!("no {prefix:?} line in {log}"))
        .to_owned()
}

/// Whole seconds at the start of `text` (`1s ...`), and the rest after the
/// `s`. The seconds come from wall time, so tests check their shape, not
/// their value (#799): a slow runner can add a second.
fn seconds(text: &str) -> Option<(u64, &str)> {
    let digits = text.find(|c: char| !c.is_ascii_digit())?;
    let n = text[..digits].parse().ok()?;
    Some((n, text[digits..].strip_prefix('s')?))
}

/// Checks that `line` says `who` was charged measured TX over `keydowns`
/// keydowns: `airtime: {who} <N>s measured TX (<k> keydown(s), <M>s on
/// the link); ...`. The amount is checked from the ledger.
fn assert_measured(line: &str, who: &str, keydowns: u32) {
    let shape = || -> Option<()> {
        let rest = line.split(&format!("airtime: {who} ")).nth(1)?;
        let (_, rest) = seconds(rest)?;
        let rest = rest.strip_prefix(&format!(" measured TX ({keydowns} keydown(s), "))?;
        let (_, rest) = seconds(rest)?;
        rest.starts_with(" on the link);").then_some(())
    };
    assert!(
        shape().is_some(),
        "want `airtime: {who} <N>s measured TX ({keydowns} keydown(s), <M>s on the link)`, got: {line}"
    );
}

/// One keydown of `ms` on the control connection.
fn key(ctl: &mut TcpStream, ms: u64) {
    ctl.write_all(b"PTT ON\r").unwrap();
    thread::sleep(Duration::from_millis(ms));
    ctl.write_all(b"PTT OFF\r").unwrap();
}

#[test]
fn a_placed_session_is_charged_its_measured_tx() {
    let root = spool("placed", true);
    let db = root.join("station.db");
    let tnc = FakeTnc::setup().on_connect(OnConnect::Nothing).start();
    let s = spawn(&root, tnc.port, &[]);
    let mut ctl = control(&tnc, &s);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    // The CALL, the link, one frame of ours, then the peer hangs up: 1.2 s
    // keyed in 2.4 s or more on the link.
    key(&mut ctl, 600);
    ctl.write_all(b"CONNECTED testa peerb 2300\r").unwrap();
    thread::sleep(Duration::from_millis(600));
    key(&mut ctl, 600);
    thread::sleep(Duration::from_millis(600));
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    let line = airtime_line(&s, "placed call peerb");
    assert_measured(&line, "placed call peerb", 2);
    let (placed, answered) = airtime(&db);
    assert!((1150..3000).contains(&placed), "{placed} ms placed");
    assert_eq!(answered, 0);
}

#[test]
fn an_answered_session_is_charged_its_measured_tx() {
    let root = spool("answered", false);
    let db = root.join("station.db");
    let tnc = FakeTnc::setup().start();
    let s = spawn(&root, tnc.port, &[]);
    let mut ctl = control(&tnc, &s);
    // Our ACCEPT, the link, one frame of ours, then the caller hangs up.
    key(&mut ctl, 500);
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    thread::sleep(Duration::from_millis(600));
    key(&mut ctl, 700);
    thread::sleep(Duration::from_millis(600));
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    let line = airtime_line(&s, "answered peerb");
    assert_measured(&line, "answered peerb", 2);
    let (placed, answered) = airtime(&db);
    assert!((1150..3000).contains(&answered), "{answered} ms answered");
    assert_eq!(placed, 0);
}

#[test]
fn without_ptt_lines_the_wall_time_is_charged_and_said_so() {
    let root = spool("wall", false);
    let db = root.join("station.db");
    let tnc = FakeTnc::setup().start();
    let s = spawn(&root, tnc.port, &[]);
    let mut ctl = control(&tnc, &s);
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    thread::sleep(Duration::from_millis(1200));
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    let line = airtime_line(&s, "answered peerb");
    let rest = line
        .split("airtime: answered peerb ")
        .nth(1)
        .and_then(seconds);
    assert!(
        rest.is_some_and(|(_, r)| r.starts_with(" estimated from wall time (no PTT lines)")),
        "want `airtime: answered peerb <N>s estimated from wall time (no PTT lines)`, got: {line}"
    );
    let (_, answered) = airtime(&db);
    // From when the station read CONNECTED: a little under the 1.2 s.
    assert!(answered >= 1000, "{answered} ms answered");
}

#[test]
fn a_failed_dial_is_charged_its_keydowns() {
    let root = spool("failed", true);
    let db = root.join("station.db");
    // Nobody answers; a 2 s lease ends the dial, which is then cancelled.
    let tnc = FakeTnc::setup().on_connect(OnConnect::Nothing).start();
    let s = spawn(
        &root,
        tnc.port,
        &[
            ("OCEANMAIL_LEASE_SECS", "2"),
            ("OCEANMAIL_LEASE_CONTROL_CAP_SECS", "2"),
            // Shorter than the lease, as the policy requires (#645).
            ("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS", "1"),
        ],
    );
    let mut ctl = control(&tnc, &s);
    assert!(tnc.first_connect(Duration::from_secs(10)), "{}", s.log());
    key(&mut ctl, 400);
    key(&mut ctl, 400);
    let line = airtime_line(&s, "placed call peerb");
    assert_measured(&line, "placed call peerb", 2);
    assert!(s.log().contains("call peerb: no session"), "{}", s.log());
    let (placed, _) = airtime(&db);
    assert!((750..2500).contains(&placed), "{placed} ms placed");
}

/// A call from a peer the station does not know: it is disconnected at
/// once, so the station's own teardown (`DISCONNECT`, then the TNC's
/// `DISCONNECTED`) is all there is.
fn unknown_caller_connects(ctl: &mut TcpStream, tnc: &FakeTnc, s: &Station) {
    ctl.write_all(b"CONNECTED peerx testa 2300\r").unwrap();
    assert!(
        tnc.wait_line("DISCONNECT", Duration::from_secs(10)),
        "{}",
        s.log()
    );
}

/// The charge is the link's count at its `DISCONNECTED`, read after the
/// teardown: a keydown between our `DISCONNECT` and the TNC's
/// `DISCONNECTED` is in it (#752 review B1).
#[test]
fn a_keydown_during_the_teardown_is_charged() {
    let root = spool("teardown", false);
    let db = root.join("station.db");
    let tnc = FakeTnc::setup().hold_disconnect().start();
    let s = spawn(&root, tnc.port, &[]);
    let mut ctl = control(&tnc, &s);
    unknown_caller_connects(&mut ctl, &tnc, &s);
    key(&mut ctl, 800);
    ctl.write_all(b"DISCONNECTED\r").unwrap();
    let line = airtime_line(&s, "answered peerx");
    assert_measured(&line, "answered peerx", 1);
    let (_, answered) = airtime(&db);
    assert!((750..2300).contains(&answered), "{answered} ms answered");
}

/// Without a `DISCONNECTED` (the TNC's control port closes during the
/// teardown) the count starts again, and the reading from before the
/// teardown stands (#752 review B1).
#[test]
fn without_a_disconnected_the_reading_before_the_teardown_stands() {
    let root = spool("no-disc", false);
    let db = root.join("station.db");
    let tnc = FakeTnc::setup().hold_disconnect().start();
    let s = spawn(&root, tnc.port, &[]);
    let mut ctl = control(&tnc, &s);
    // Our ACCEPT, then the link, then the TNC goes away mid-teardown.
    key(&mut ctl, 600);
    unknown_caller_connects(&mut ctl, &tnc, &s);
    ctl.shutdown(std::net::Shutdown::Both).unwrap();
    let line = airtime_line(&s, "answered peerx");
    assert_measured(&line, "answered peerx", 1);
    let (_, answered) = airtime(&db);
    assert!((550..2100).contains(&answered), "{answered} ms answered");
}
