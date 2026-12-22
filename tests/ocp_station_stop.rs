//! `oceanmail-ocp station` stops cleanly on SIGTERM (station #130): idle,
//! and with an inbound session open. Real process against a fake Mercury
//! TNC on loopback (control port P, data port P+1). No modem, no radio.
//! Also what a real start does to the spool: the start-up log line (station
//! #132) and the stale `enqueue` temp file sweep (station #558).
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use oceanmail_ocp::wire::{self, Hello, V0_1, V0_2};

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// Fake TNC: answers `DISCONNECT` with `DISCONNECTED` (unless told to
/// hold it, as Mercury can for minutes), passes every control line it
/// receives to the test, and hands the test each data connection.
struct FakeTnc {
    port: u16,
    control: mpsc::Receiver<TcpStream>,
    data: mpsc::Receiver<TcpStream>,
    lines: mpsc::Receiver<String>,
}

fn fake_tnc(answer_disconnect: bool) -> FakeTnc {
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
    // Data connections stay open until the test ends; the test gets a
    // handle to each, to play the caller's side of a session.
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
                    if answer_disconnect && line == "DISCONNECT" {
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
    fn wait_line(&self, want: &str, limit: Duration) -> bool {
        let end = Instant::now() + limit;
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            match self.lines.recv_timeout(left) {
                Ok(l) if l == want => return true,
                Ok(_) => continue,
                Err(_) => return false,
            }
        }
        false
    }
}

/// Station #385: `peerb` calls and the responder session is shown to be
/// running before the test goes on: the caller's HELLO goes over the data
/// connection and the station's HELLO comes back. A fixed sleep after
/// `CONNECTED` was not enough on a loaded runner, so SIGTERM sometimes
/// landed before the session began and the test saw the idle stop. The
/// responder answers only after the caller's first flight, so the caller
/// sends HELLO and an empty OFFER; the station answers with its HELLO,
/// WANT and its own manifest (`m1`), then waits. The caller sends nothing
/// more, so the session would wait for its idle guard (900 s) without a
/// stop.
fn start_session(tnc: &FakeTnc, ctl: &mut TcpStream) -> TcpStream {
    let mut data = tnc
        .data
        .recv_timeout(Duration::from_secs(5))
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
    data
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

fn spawn(tag: &str, port: u16) -> Station {
    spawn_with(tag, port, &["--sendmail", "/bin/false"], |_| {})
}

/// `spawn` with other `extra` arguments (`--sendmail` among them), and
/// `prep` run on the spool root before the station starts.
fn spawn_with(tag: &str, port: u16, extra: &[&str], prep: impl FnOnce(&Path)) -> Station {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-stop-{}-{tag}-{}",
        std::process::id(),
        port
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    prep(&root);
    // A known peer with one queued item; the spool layout station creates.
    let out = root.join("out").join("peerb");
    std::fs::create_dir_all(&out).unwrap();
    std::fs::write(
        out.join("m1"),
        b"OCEANMAIL-MAIL 1\nfrom a@a.test\nto b@b.test\n\nhi\n",
    )
    .unwrap();
    let child = Command::new(BIN)
        .args(["station", "--spool"])
        .arg(&root)
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        // No call of our own during the test.
        .args(["--poll-s", "3600", "--pull-s", "0", "--stop-grace-s", "2"])
        .args(extra)
        // The fake peer runs an unauthenticated 0.2 session: lab mode, so
        // the default `prefer` starts (station #278 / #340).
        .env("OCEANMAIL_LAB_MODE", "1")
        .env_remove("OCEANMAIL_TNC_HOST")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Station { child, root }
}

fn sigterm(s: &Station) {
    let ok = Command::new("kill")
        .args(["-TERM", &s.child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill -TERM");
}

/// Wait for exit; return the status, how long it took and stderr.
fn wait_exit(s: &mut Station, limit: Duration) -> (std::process::ExitStatus, Duration, String) {
    let t0 = Instant::now();
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            let mut err = String::new();
            s.child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            return (status, t0.elapsed(), err);
        }
        assert!(
            t0.elapsed() < limit,
            "station ignored SIGTERM for {limit:?}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// AC2: no `.tmp` left under `out/`, and every JSONL line under `state/`
/// parses.
fn spool_is_whole(root: &Path) {
    fn walk(dir: &Path, f: &mut dyn FnMut(&Path)) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, f);
            } else {
                f(&p);
            }
        }
    }
    walk(&root.join("out"), &mut |p| {
        assert!(
            !p.to_string_lossy().ends_with(".tmp"),
            "temporary file left in out/: {}",
            p.display()
        );
    });
    walk(&root.join("state"), &mut |p| {
        if p.extension().is_some_and(|x| x == "jsonl") {
            for line in std::fs::read_to_string(p).unwrap().lines() {
                serde_json::from_str::<serde_json::Value>(line)
                    .unwrap_or_else(|e| panic!("{}: {e}: {line:?}", p.display()));
            }
        }
    });
    assert!(root.join("out/peerb/m1").exists(), "queued item kept");
}

#[test]
fn sigterm_while_idle_exits_zero_at_once() {
    let tnc = fake_tnc(true);
    let mut s = spawn("idle", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    thread::sleep(Duration::from_millis(300));
    sigterm(&s);
    let (status, took, err) = wait_exit(&mut s, Duration::from_secs(10));
    assert!(status.success(), "exit after SIGTERM: {status}\n{err}");
    assert!(took < Duration::from_secs(3), "idle stop took {took:?}");
    assert!(
        err.contains("stopping on SIGTERM"),
        "stop reason logged:\n{err}"
    );
    spool_is_whole(&s.root);
}

#[test]
fn sigterm_during_a_session_ends_it_within_the_grace_and_disconnects() {
    let tnc = fake_tnc(true);
    let mut s = spawn("session", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    let _session = start_session(&tnc, &mut ctl);
    sigterm(&s);
    let (status, took, err) = wait_exit(&mut s, Duration::from_secs(20));
    assert!(status.success(), "exit after SIGTERM: {status}\n{err}");
    // Grace is 2 s; the disconnect is answered at once.
    assert!(
        took >= Duration::from_millis(1500) && took < Duration::from_secs(8),
        "session stop took {took:?}\n{err}"
    );
    assert!(
        tnc.wait_line("DISCONNECT", Duration::from_secs(1)),
        "session taken down with DISCONNECT"
    );
    assert!(
        err.contains("stopping on SIGTERM"),
        "stop reason logged:\n{err}"
    );
    spool_is_whole(&s.root);
}

/// Review of #241: a stop that lands while a session is being torn down
/// (`end_session`) must not wait for Mercury's `DISCONNECTED`, which it may
/// hold for minutes. An unknown peer calls and is refused; the fake TNC
/// never confirms the disconnect; SIGTERM arrives during that teardown.
#[test]
fn sigterm_during_teardown_does_not_wait_for_a_held_disconnect() {
    let tnc = fake_tnc(false);
    let mut s = spawn("teardown", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    ctl.write_all(b"CONNECTED stranger testa 2300\r").unwrap();
    assert!(
        tnc.wait_line("DISCONNECT", Duration::from_secs(10)),
        "unknown peer refused with DISCONNECT"
    );
    thread::sleep(Duration::from_millis(300));
    sigterm(&s);
    let (status, took, err) = wait_exit(&mut s, Duration::from_secs(20));
    assert!(status.success(), "exit after SIGTERM: {status}\n{err}");
    // No session data: drain 0, then at most 5 s waiting for DISCONNECTED.
    assert!(
        took < Duration::from_secs(8),
        "teardown stop took {took:?}\n{err}"
    );
    assert!(
        err.contains("stopping on SIGTERM"),
        "stop reason logged:\n{err}"
    );
    spool_is_whole(&s.root);
}

/// A second signal skips the grace and exits non-zero at once.
#[test]
fn second_signal_exits_at_once() {
    let tnc = fake_tnc(false);
    let mut s = spawn("twice", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    // A known peer's session that would otherwise use the whole grace.
    let _session = start_session(&tnc, &mut ctl);
    sigterm(&s);
    thread::sleep(Duration::from_millis(300));
    sigterm(&s);
    let (status, took, err) = wait_exit(&mut s, Duration::from_secs(10));
    assert_eq!(status.code(), Some(1), "second signal exit code\n{err}");
    assert!(
        took < Duration::from_secs(1),
        "second signal took {took:?}\n{err}"
    );
    assert!(err.contains("second signal (SIGTERM)"), "logged:\n{err}");
}

/// Station #289: SIGTERM while the start-up pass waits on a slow
/// `sendmail` ends the service inside `--stop-grace-s` (2 s here), not
/// after the 120 s sendmail timeout. The hand-off is recorded as in doubt.
#[test]
fn sigterm_during_a_slow_hand_off_exits_within_the_grace() {
    use std::os::unix::fs::PermissionsExt;
    let tnc = fake_tnc(true);
    let dir = std::env::temp_dir().join(format!(
        "oceanmail-ocp-stop-{}-slow-sendmail-{}",
        std::process::id(),
        tnc.port
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let started = dir.join("started");
    let script = dir.join("sendmail");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\ncat >/dev/null\ntouch {}\nexec sleep 60\n",
            started.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let item = b"OCEANMAIL-MAIL 1\nfrom a@a.test\nrcpt b@b.test\n\nhi\n";
    let fp = wire::fingerprint(item);
    let mut s = spawn_with(
        "slow-hand-off",
        tnc.port,
        // b.test is local, so the item is handed over (not held).
        &[
            "--sendmail",
            script.to_str().unwrap(),
            "--local-domains",
            "b.test",
        ],
        |root| {
            let store = oceanmail_station::ocp::store::ItemStore::open(root.join("in")).unwrap();
            store.write(&fp, 0, item).unwrap();
            store.finish(&fp, item.len() as u64).unwrap();
        },
    );
    let t0 = Instant::now();
    while !started.exists() {
        assert!(
            t0.elapsed() < Duration::from_secs(20),
            "start-up hand-off never ran"
        );
        thread::sleep(Duration::from_millis(50));
    }
    sigterm(&s);
    let (status, took, err) = wait_exit(&mut s, Duration::from_secs(15));
    assert!(status.success(), "exit after SIGTERM: {status}\n{err}");
    assert!(took < Duration::from_secs(6), "stop took {took:?}\n{err}");
    assert!(
        err.contains("stopping on SIGTERM"),
        "stop reason logged:\n{err}"
    );
    let hex: String = fp.iter().map(|b| format!("{b:02x}")).collect();
    let log = std::fs::read_to_string(s.root.join("state/handoff-exceptions.jsonl")).unwrap();
    assert!(
        log.lines().any(|l| {
            let r: serde_json::Value = serde_json::from_str(l).unwrap();
            r["fp"] == hex.as_str() && r["evidence"] == "handoff_in_doubt"
        }),
        "in doubt recorded:\n{log}"
    );
    spool_is_whole(&s.root);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Station #132: the start-up line names the settings this run uses, read
/// from a real start over a temp spool, and no key or message content.
#[test]
fn startup_logs_the_effective_configuration() {
    let tnc = fake_tnc(true);
    let mut s = spawn("config", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    sigterm(&s);
    let (status, _, err) = wait_exit(&mut s, Duration::from_secs(10));
    assert!(status.success(), "{status}\n{err}");
    let lines: Vec<&str> = err
        .lines()
        .filter(|l| l.contains("effective config:"))
        .collect();
    assert_eq!(lines.len(), 1, "one start-up line:\n{err}");
    let line = lines[0];
    for want in [
        format!("version={}", env!("CARGO_PKG_VERSION")),
        "mycall=testa".to_string(),
        format!("spool={:?}", s.root.display().to_string()),
        format!("tnc_port={}", tnc.port),
        "peers=peerb".to_string(),
        "band=1".to_string(),
        "poll_s=3600".to_string(),
        "pull_s=0".to_string(),
        "max_item_bytes=off".to_string(),
        "peer_auth=prefer".to_string(),
        "lab_mode=on".to_string(),
        "connect_attempts=3".to_string(),
        "state_db=off".to_string(),
        "approval_db=off".to_string(),
    ] {
        assert!(line.contains(&format!(" {want}")), "{want} missing: {line}");
    }
    // Settings only: the message text queued for peerb is not in it.
    assert!(!line.contains("OCEANMAIL-MAIL"), "{line}");
}

/// Station #558 (gate OCP-12): starting `oceanmail-ocp station` removes an
/// `enqueue` temp file older than `--stale-tmp-s` and keeps a younger one
/// (it may be an `enqueue` still running) and every queued item. The sweep
/// runs before the station opens the TNC, so it is done once the station
/// listens.
#[test]
fn start_removes_only_stale_enqueue_temp_files() {
    const ITEM: &[u8] = b"OCEANMAIL-MAIL 1\nfrom a@a.test\nto b@b.test\n\nhi\n";
    let tnc = fake_tnc(true);
    let mut s = spawn_with(
        "sweep",
        tnc.port,
        &["--sendmail", "/bin/false", "--stale-tmp-s", "3600"],
        |root| {
            let out = root.join("out").join("peerb");
            std::fs::create_dir_all(&out).unwrap();
            // What a crash between `enqueue`'s write and its rename leaves.
            let stale = out.join(".0000000000001-00112233aabbccdd.tmp");
            std::fs::write(&stale, b"half an item").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&stale)
                .unwrap()
                .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
                .unwrap();
            std::fs::write(
                out.join(".0000000000002-44556677eeff0011.tmp"),
                b"an enqueue still writing",
            )
            .unwrap();
        },
    );
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    let out = s.root.join("out").join("peerb");
    let mut names: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [".0000000000002-44556677eeff0011.tmp", "m1"],
        "only the stale temp file is gone"
    );
    assert_eq!(
        std::fs::read(out.join("m1")).unwrap(),
        ITEM,
        "queued item untouched"
    );
    sigterm(&s);
    let (status, _, err) = wait_exit(&mut s, Duration::from_secs(10));
    assert!(status.success(), "{status}\n{err}");
    assert_eq!(
        err.matches("peerb: removed 1 stale enqueue temp file(s)")
            .count(),
        1,
        "{err}"
    );
}
