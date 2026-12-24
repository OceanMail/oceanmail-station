//! `oceanmail-ocp station` applies relay retention while it reconnects to a
//! TNC that accepts the control connection and closes it at once (station
//! #708). Real process against a fake Mercury TNC on loopback (control port
//! P, data port P+1). No modem, no radio.
mod support;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use oceanmail_ocp::{mail_item::mail_item, wire::fingerprint};
use support::{FakeTnc, Spawn, Station};

/// Fake TNC that takes `MYCALL` and `LISTEN ON`, lets the data port
/// connect, then closes both at once, every time. Its `closed` counts the
/// control connections it has closed.
fn closing_tnc() -> FakeTnc {
    FakeTnc::setup().close_at_listen().start()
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

/// Start `station` with an hour between idle passes, so only the
/// reconnect path can run retention within the test. Relay copies expire
/// after 2 s, and retention is due every 500 ms (lab mode).
fn spawn(root: &Path, port: u16) -> Station {
    Spawn::new(root, port)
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
        .env("OCEANMAIL_OCP_LAB_RETENTION_EVERY_MS", "500")
        .spawn()
}

/// Station #708: a TNC that accepts and closes at once never lets the
/// Station reach its idle pass, and the open succeeds, so the open-error
/// backoff does not run either. Retention still sweeps an expired relay
/// copy, from the reconnect path.
#[test]
fn retention_sweeps_while_the_tnc_closes_the_connection_at_once() {
    let root = spool("closing");
    let tnc = closing_tnc();
    let closed = &tnc.closed;
    let name = relay_copy(&root);
    let copy = root.join("sent/testb").join(&name);
    let station = spawn(&root, tnc.port);

    // Wait for both: the sweep can land on the first reconnect, before the
    // TNC has closed a second time (station #732).
    let deadline = Instant::now() + Duration::from_secs(20);
    while (copy.exists() || closed.load(Ordering::SeqCst) < 2) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(100));
    }
    let log = station.log();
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
