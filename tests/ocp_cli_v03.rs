// SPDX-License-Identifier: AGPL-3.0-only
//! Station #381: the `oceanmail-ocp` CLI offers OCP 0.3 when lab link keys
//! are present. Two Rust CLIs (`send --stdio` and `recv`) over pipes, no
//! Mercury: with a shared key pair and `prefer` the session authenticates
//! both ways (the 0.2 return direction too); a side without keys falls back
//! to 0.2 under `prefer` and is refused under `require`, each with a log
//! line; `off` runs 0.2 as before. Evidence level: INTEGRATION.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

const RUST_BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ocp-cli-v03-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&d).unwrap();
    d
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

/// Make `station`'s lab key in `dir` the way the operator page says: a
/// `send --stdio` with an empty queue makes the pair and exits 0.
fn make_key(root: &Path, dir: &Path, station: &str) {
    let empty = root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let st = Command::new(RUST_BIN)
        .args(["send", "--stdio", "--mycall", station, "--lab-keys", s(dir)])
        .args(["--queue", s(&empty), "--sent", s(&root.join("unused-sent"))])
        .args(["--state", s(&root.join("unused-state"))])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    assert!(dir.join(format!("{station}.pub")).exists());
}

/// N0 and N1 keys, each directory holding the other's `.pub`.
fn key_pair(root: &Path) -> (PathBuf, PathBuf) {
    let (k0, k1) = (root.join("keys-n0"), root.join("keys-n1"));
    make_key(root, &k0, "N0");
    make_key(root, &k1, "N1");
    fs::copy(k0.join("N0.pub"), k1.join("N0.pub")).unwrap();
    fs::copy(k1.join("N1.pub"), k0.join("N1.pub")).unwrap();
    (k0, k1)
}

struct Run {
    send_rc: i32,
    recv_rc: i32,
    send_log: String,
    recv_log: String,
}

/// `send --stdio` (N0, one queued item, an inbox) against `recv` (N1, one
/// outbox item), each one's stdout piped to the other's stdin.
fn run(root: &Path, send_args: &[&str], recv_args: &[&str]) -> Run {
    let (queue, outbox) = (root.join("queue"), root.join("outbox"));
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(&outbox).unwrap();
    fs::write(queue.join("up"), vec![b'u'; 3000]).unwrap();
    fs::write(outbox.join("down"), vec![b'd'; 500]).unwrap();
    let mut recv = Command::new(RUST_BIN)
        .args([
            "recv",
            "--station",
            "N1",
            "--store",
            s(&root.join("r/store")),
        ])
        .args([
            "--outbox",
            s(&outbox),
            "--outbox-sent",
            s(&root.join("r/outbox-sent")),
        ])
        .args(recv_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(root.join("recv.log")).unwrap())
        .spawn()
        .unwrap();
    let mut send = Command::new(RUST_BIN)
        .args(["send", "--stdio", "--mycall", "N0", "--queue", s(&queue)])
        .args([
            "--sent",
            s(&root.join("sent")),
            "--state",
            s(&root.join("state")),
        ])
        .args(["--inbox", s(&root.join("inbox"))])
        .args(send_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(root.join("send.log")).unwrap())
        .spawn()
        .unwrap();
    let pump = |mut from: Box<dyn Read + Send>, mut to: Box<dyn Write + Send>| {
        thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
                            break;
                        }
                    }
                }
            }
        })
    };
    let a = pump(
        Box::new(send.stdout.take().unwrap()),
        Box::new(recv.stdin.take().unwrap()),
    );
    let b = pump(
        Box::new(recv.stdout.take().unwrap()),
        Box::new(send.stdin.take().unwrap()),
    );
    let send_rc = send.wait().unwrap().code().unwrap_or(-1);
    let recv_rc = recv.wait().unwrap().code().unwrap_or(-1);
    a.join().unwrap();
    b.join().unwrap();
    Run {
        send_rc,
        recv_rc,
        send_log: fs::read_to_string(root.join("send.log")).unwrap(),
        recv_log: fs::read_to_string(root.join("recv.log")).unwrap(),
    }
}

fn records(path: &Path) -> Vec<serde_json::Value> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn peer_auth(rec: &serde_json::Value) -> String {
    rec["peer_auth"].as_str().unwrap().to_string()
}

/// AC 1, with Gaeta's #390 N2: both directions authenticate, the pulled
/// (0.2 return) path included, and every custody record says so.
#[test]
fn two_clis_with_lab_keys_run_an_authenticated_0_3_session() {
    let root = tmp("ok");
    let (k0, k1) = key_pair(&root);
    let r = run(
        &root,
        &["--lab-keys", s(&k0), "--peer", "N1"],
        &["--lab-keys", s(&k1)],
    );
    assert_eq!(
        (r.send_rc, r.recv_rc),
        (0, 0),
        "{}\n{}",
        r.send_log,
        r.recv_log
    );
    assert!(
        r.send_log.contains("version Some((0, 3))"),
        "{}",
        r.send_log
    );
    let received = records(&root.join("state/custody-received.jsonl"));
    let pulled = records(&root.join("state/custody-given.jsonl"));
    let given = records(&root.join("r/custody-given.jsonl"));
    assert_eq!((received.len(), pulled.len(), given.len()), (1, 1, 1));
    for rec in received.iter().chain(&pulled).chain(&given) {
        assert!(peer_auth(rec).starts_with("authenticated(lab-"), "{rec}");
        assert_eq!(rec["status"], 0, "{rec}");
    }
    assert!(!r.send_log.contains("peer_auth prefer: no OCP 0.3"));
    let _ = fs::remove_dir_all(&root);
}

/// AC 2: a responder without keys; the caller falls back to 0.2 under
/// `prefer` and says so. The caller holds no key for N1 here: with one
/// held, Q40 refuses instead (next test).
#[test]
fn a_side_without_keys_falls_back_to_0_2_under_prefer() {
    let root = tmp("fallback");
    let (k0, _) = key_pair(&root);
    fs::remove_file(k0.join("N1.pub")).unwrap();
    let r = run(&root, &["--lab-keys", s(&k0), "--peer", "N1"], &[]);
    assert_eq!(
        (r.send_rc, r.recv_rc),
        (0, 0),
        "{}\n{}",
        r.send_log,
        r.recv_log
    );
    assert!(
        r.send_log.contains("version Some((0, 2))"),
        "{}",
        r.send_log
    );
    assert!(
        r.send_log
            .contains("peer_auth prefer: no OCP 0.3 with this peer")
            && r.send_log.contains("ran 0.2 unauthenticated"),
        "{}",
        r.send_log
    );
    for rec in records(&root.join("state/custody-received.jsonl")) {
        assert_eq!(peer_auth(&rec), "unauthenticated");
    }
    let _ = fs::remove_dir_all(&root);
}

/// Q40 (ADR-026 §4): a caller that holds a valid key for N1 does not fall
/// back when N1 answers without keys. It refuses with ERROR 1 under
/// `prefer`, names the key file only in its own log, and nothing moves.
#[test]
fn a_caller_holding_the_peers_key_refuses_a_keyless_peer_under_prefer() {
    let root = tmp("pinned");
    let (k0, _) = key_pair(&root);
    let r = run(&root, &["--lab-keys", s(&k0), "--peer", "N1"], &[]);
    assert_eq!(
        (r.send_rc, r.recv_rc),
        (5, 5),
        "{}\n{}",
        r.send_log,
        r.recv_log
    );
    assert!(
        r.send_log
            .contains("peer_auth prefer: no OCP 0.3 session with this peer, refused with ERROR 1")
            && r.send_log.contains("N1.pub"),
        "{}",
        r.send_log
    );
    assert!(
        r.recv_log
            .contains("peer_auth prefer: peer must authenticate (0.3)")
            && !r.recv_log.contains(".pub"),
        "{}",
        r.recv_log
    );
    assert!(records(&root.join("state/custody-received.jsonl")).is_empty());
    assert!(records(&root.join("r/custody-given.jsonl")).is_empty());
    assert!(root.join("queue/up").exists(), "the item stays queued");
    let _ = fs::remove_dir_all(&root);
}

/// Q40 from the responder's side (#408 review N2): a responder that holds
/// N0's key refuses a keyless caller under `prefer`. Only its own log names
/// the key file; the caller gets the generic reason.
#[test]
fn a_responder_holding_the_callers_key_refuses_a_keyless_caller_under_prefer() {
    let root = tmp("pinned-responder");
    let (_, k1) = key_pair(&root);
    let r = run(&root, &[], &["--lab-keys", s(&k1)]);
    assert_eq!(
        (r.send_rc, r.recv_rc),
        (5, 5),
        "{}\n{}",
        r.send_log,
        r.recv_log
    );
    assert!(
        r.recv_log
            .contains("peer_auth prefer: no OCP 0.3 session with this peer, refused with ERROR 1")
            && r.recv_log.contains("N0.pub"),
        "{}",
        r.recv_log
    );
    assert!(
        r.send_log
            .contains("peer_auth prefer: peer must authenticate (0.3)")
            && !r.send_log.contains(".pub"),
        "{}",
        r.send_log
    );
    assert!(records(&root.join("state/custody-received.jsonl")).is_empty());
    assert!(records(&root.join("r/custody-given.jsonl")).is_empty());
    assert!(root.join("queue/up").exists(), "the item stays queued");
    let _ = fs::remove_dir_all(&root);
}

/// AC 2: the same responder under `require` refuses the caller that has
/// no keys, with ERROR 1, a log line, and nothing moved.
#[test]
fn require_refuses_a_side_without_keys() {
    let root = tmp("require");
    let (_, k1) = key_pair(&root);
    let r = run(
        &root,
        &[],
        &["--lab-keys", s(&k1), "--peer-auth", "require"],
    );
    assert_eq!(r.send_rc, 5, "{}", r.send_log);
    assert_eq!(r.recv_rc, 5, "{}", r.recv_log);
    assert!(
        r.recv_log
            .contains("peer_auth require: no OCP 0.3 session with this peer, refused with ERROR 1"),
        "{}",
        r.recv_log
    );
    assert!(records(&root.join("state/custody-received.jsonl")).is_empty());
    assert!(records(&root.join("r/custody-given.jsonl")).is_empty());
    assert!(root.join("queue/up").exists(), "the item stays queued");
    let _ = fs::remove_dir_all(&root);
}

/// AC 3: `off` on both sides runs 0.2 as before, keys or not, with no note.
#[test]
fn peer_auth_off_runs_0_2_as_before() {
    let root = tmp("off");
    let (k0, k1) = key_pair(&root);
    let r = run(
        &root,
        &["--lab-keys", s(&k0), "--peer", "N1", "--peer-auth", "off"],
        &["--lab-keys", s(&k1), "--peer-auth", "off"],
    );
    assert_eq!(
        (r.send_rc, r.recv_rc),
        (0, 0),
        "{}\n{}",
        r.send_log,
        r.recv_log
    );
    assert!(
        r.send_log.contains("version Some((0, 2))"),
        "{}",
        r.send_log
    );
    assert!(!r.send_log.contains("no OCP 0.3"), "{}", r.send_log);
    assert!(!r.recv_log.contains("no OCP 0.3"), "{}", r.recv_log);
    for rec in records(&root.join("state/custody-received.jsonl")) {
        assert_eq!(peer_auth(&rec), "unauthenticated");
    }
    let _ = fs::remove_dir_all(&root);
}
