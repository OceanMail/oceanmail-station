//! `oceanmail-ocp station` stops cleanly on SIGTERM (station #130): idle,
//! and with an inbound session open. Real process against a fake Mercury
//! TNC on loopback (control port P, data port P+1). No modem, no radio.
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// Fake TNC: answers `DISCONNECT` with `DISCONNECTED` and passes every
/// control line it receives to the test.
struct FakeTnc {
    port: u16,
    control: mpsc::Receiver<TcpStream>,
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
    // Data connections stay open, silent, until the test ends.
    thread::spawn(move || {
        let mut held = Vec::new();
        for s in data.incoming().flatten() {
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
                    if line == "DISCONNECT" {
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
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-stop-{}-{tag}-{}",
        std::process::id(),
        port
    ));
    let _ = std::fs::remove_dir_all(&root);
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
        .args(["--sendmail", "/bin/false"])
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
    let tnc = fake_tnc();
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
    let tnc = fake_tnc();
    let mut s = spawn("session", tnc.port);
    assert!(
        tnc.wait_line("LISTEN ON", Duration::from_secs(20)),
        "station listening"
    );
    let mut ctl = tnc.control.recv_timeout(Duration::from_secs(5)).unwrap();
    // peerb calls; the caller then sends nothing, so the responder session
    // would wait for its idle guard (900 s) without a stop.
    ctl.write_all(b"CONNECTED peerb testa 2300\r").unwrap();
    thread::sleep(Duration::from_millis(500));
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
