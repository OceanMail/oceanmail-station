//! `oceanmail-ocp station` applies relay retention while it reconnects to a
//! TNC that accepts the control connection and closes it at once (station
//! #708). Real process against a fake Mercury TNC on loopback (control port
//! P, data port P+1). No modem, no radio.
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use oceanmail_ocp::{mail_item::mail_item, wire::fingerprint};

const BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

/// Fake TNC that takes `MYCALL` and `LISTEN ON`, lets the data port
/// connect, then closes both at once, every time. Returns the control port
/// and the number of control connections it has closed.
fn closing_tnc() -> (u16, Arc<AtomicUsize>) {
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
    let closed = Arc::new(AtomicUsize::new(0));
    let count = closed.clone();
    thread::spawn(move || {
        for s in ctl.incoming().flatten() {
            let mut r = BufReader::new(s);
            let mut buf = Vec::new();
            // The Station sends MYCALL, then LISTEN ON, then opens the
            // data port: take all three, so `open` succeeds.
            while r
                .read_until(b'\r', &mut buf)
                .map(|n| n > 0)
                .unwrap_or(false)
            {
                let line = String::from_utf8_lossy(&buf).trim().to_string();
                buf.clear();
                if line == "LISTEN ON" {
                    break;
                }
            }
            let data = data.accept();
            drop(data);
            drop(r);
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    (port, closed)
}

fn unix_now() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap()
}

fn spool(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-ocp-retention-proc-{}-{}-{tag}",
        std::process::id(),
        unix_now().as_nanos()
    ));
    for d in ["state", "sent/testb"] {
        fs::create_dir_all(root.join(d)).unwrap();
    }
    root
}

/// A relay copy in `sent/testb`, queued onward now, and the hand-off to
/// Postfix it came from, recorded a few seconds earlier. Returns its name.
fn relay_copy(root: &Path) -> String {
    let msg = b"Message-ID: <r1@away.test>\r\nSubject: relay\r\n\r\nbody\r\n";
    let item = mail_item("a@away.test", &["x@far.test".to_string()], msg);
    let hex: String = fingerprint(&item)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let now = unix_now();
    let name = format!("{:013}-{}", now.as_millis(), &hex[..16]);
    fs::write(root.join("sent/testb").join(&name), &item).unwrap();
    let record = serde_json::json!({
        "fp": hex, "sender": "a@away.test", "rcpts": ["x@far.test"],
        "evidence": "handed_to_postfix", "message_id": "<r1@away.test>",
        "ts": now.as_secs_f64() - 5.0,
    });
    fs::write(
        root.join("state/handed-to-postfix.jsonl"),
        format!("{record}\n"),
    )
    .unwrap();
    name
}

struct Station {
    child: Child,
    stderr: Arc<Mutex<String>>,
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Start `station` with an hour between idle passes, so only the
/// reconnect path can run retention within the test. Relay copies expire
/// after 2 s, and retention is due every 500 ms (lab mode).
fn spawn(root: &Path, port: u16) -> Station {
    let mut child = Command::new(BIN)
        .args(["station", "--spool"])
        .arg(root)
        .args(["--mycall", "testa", "--tnc-port"])
        .arg(port.to_string())
        .args([
            "--poll-s",
            "3600",
            "--pull-s",
            "0",
            "--connect-attempts",
            "1",
        ])
        .args(["--stop-grace-s", "1", "--sendmail", "/bin/false"])
        .args(["--local-domains", "here.test"])
        .args(["--relay-retry-s", "1", "--relay-unconfirmed-s", "2"])
        .env("OCEANMAIL_LAB_MODE", "1")
        .env("OCEANMAIL_OCP_LAB_RETENTION_EVERY_MS", "500")
        .env_remove("OCEANMAIL_TNC_HOST")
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

/// Station #708: a TNC that accepts and closes at once never lets the
/// Station reach its idle pass, and the open succeeds, so the open-error
/// backoff does not run either. Retention still sweeps an expired relay
/// copy, from the reconnect path.
#[test]
fn retention_sweeps_while_the_tnc_closes_the_connection_at_once() {
    let root = spool("closing");
    let (port, closed) = closing_tnc();
    let name = relay_copy(&root);
    let copy = root.join("sent/testb").join(&name);
    let station = spawn(&root, port);

    // Wait for both: the sweep can land on the first reconnect, before the
    // TNC has closed a second time (station #732).
    let deadline = Instant::now() + Duration::from_secs(20);
    while (copy.exists() || closed.load(Ordering::SeqCst) < 2) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    let log = station.stderr.lock().unwrap().clone();
    assert!(
        !copy.exists(),
        "the expired relay copy is swept while reconnecting\n{log}"
    );
    assert!(
        log.contains("TNC connection closed; reconnecting"),
        "the reconnect path ran\n{log}"
    );
    assert!(
        !log.contains("retry in"),
        "the TNC opened each time: not the open-error path\n{log}"
    );
    assert!(closed.load(Ordering::SeqCst) >= 2, "{log}");
    let records = fs::read_to_string(root.join("state/relay-retention.jsonl")).unwrap();
    let record: serde_json::Value = serde_json::from_str(records.lines().next().unwrap()).unwrap();
    assert_eq!(record["event"], "deleted_unconfirmed", "{records}");
    assert_eq!(record["name"], name.as_str());
    assert_eq!(record["place"], "sent");
    drop(station);
    let _ = fs::remove_dir_all(&root);
}
