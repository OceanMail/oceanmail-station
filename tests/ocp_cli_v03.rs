// SPDX-License-Identifier: AGPL-3.0-only
//! Station #381: the `oceanmail-ocp` CLI offers OCP 0.3 when lab link keys
//! are present. Two Rust CLIs (`send --stdio` and `recv`) over pipes, no
//! Mercury: with a shared key pair and `prefer` the session authenticates
//! both ways (the 0.2 return direction too); a side without keys falls back
//! to 0.2 under `prefer` and is refused under `require`, each with a log
//! line; `off` runs 0.2 as before. OCP Q53 (#603): a link cut part-way
//! through an authenticated session leaves no custody and a partial of
//! verified ITEM frames only, and the next session resumes from it.
//! Evidence level: INTEGRATION.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

use oceanmail_ocp::wire::{self, ITEM_CHUNK};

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
    /// Bytes of the caller's stream the responder got.
    up_bytes: usize,
    send_log: String,
    recv_log: String,
}

/// `send --stdio` (N0, one queued item, an inbox) against `recv` (N1, one
/// outbox item), each one's stdout piped to the other's stdin.
fn run(root: &Path, send_args: &[&str], recv_args: &[&str]) -> Run {
    run_cut(root, &[b'u'; 3000], send_args, recv_args, None)
}

/// A frame of the caller's stream: type and the offset just past it.
type Frame = (u8, usize);

/// Decides where to cut the caller's stream: called with the caller's whole
/// frames so far each time one more is complete, it returns the byte
/// offset to cut at once that is known (at most the end of the last frame).
type Cut = fn(&[Frame]) -> Option<usize>;

/// The caller's frames at 0.3 that carry no tag: HELLO and OFFER.
const CALLER_UNTAGGED: usize = 2;

/// The whole frames at the start of `b` (type, varint length, body, and a
/// 16-byte tag on every frame after the caller's first two but an ERROR).
fn caller_frames(b: &[u8]) -> Vec<Frame> {
    let mut out = Vec::new();
    let mut at = 0;
    'frames: while at < b.len() {
        let (mut len, mut shift, mut i) = (0usize, 0, at + 1);
        loop {
            let Some(&byte) = b.get(i) else {
                break 'frames;
            };
            len |= usize::from(byte & 0x7f) << shift;
            shift += 7;
            i += 1;
            if byte & 0x80 == 0 {
                break;
            }
        }
        let tag = if out.len() >= CALLER_UNTAGGED && b[at] != wire::ERROR {
            wire::TAG_LEN
        } else {
            0
        };
        let end = i + len + tag;
        if end > b.len() {
            break;
        }
        out.push((b[at], end));
        at = end;
    }
    out
}

/// Forward the caller's stream to the responder until `cut` names an
/// offset, then forward exactly that many bytes and close both ends. Bytes
/// of a frame not yet whole are held back until it is, so the cut never
/// depends on how the pipe split the writes. Returns the bytes forwarded.
fn cut_pump(
    mut from: Box<dyn Read + Send>,
    mut to: Box<dyn Write + Send>,
    cut: Cut,
) -> thread::JoinHandle<usize> {
    thread::spawn(move || {
        let (mut seen, mut sent, mut whole) = (Vec::new(), 0, 0);
        let mut buf = [0u8; 4096];
        loop {
            let n = match from.read(&mut buf) {
                Ok(0) | Err(_) => return sent,
                Ok(n) => n,
            };
            seen.extend_from_slice(&buf[..n]);
            let frames = caller_frames(&seen);
            for k in whole..frames.len() {
                let at = cut(&frames[..=k]);
                let upto = at.unwrap_or(frames[k].1);
                assert!(sent <= upto && upto <= frames[k].1, "cut at {upto}");
                if to
                    .write_all(&seen[sent..upto])
                    .and_then(|_| to.flush())
                    .is_err()
                {
                    return sent;
                }
                sent = upto;
                if at.is_some() {
                    // The link is down: dropping both ends gives the
                    // responder EOF and the caller a broken pipe.
                    return sent;
                }
            }
            whole = frames.len();
        }
    })
}

/// [`run`] with `up` as the queued item and, with `cut`, the caller's
/// stream cut where it says.
fn run_cut(
    root: &Path,
    up: &[u8],
    send_args: &[&str],
    recv_args: &[&str],
    cut: Option<Cut>,
) -> Run {
    let (queue, outbox) = (root.join("queue"), root.join("outbox"));
    fs::create_dir_all(&queue).unwrap();
    fs::create_dir_all(&outbox).unwrap();
    fs::write(queue.join("up"), up).unwrap();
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
            let (mut buf, mut sent) = ([0u8; 4096], 0);
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break sent,
                    Ok(n) => {
                        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
                            break sent;
                        }
                        sent += n;
                    }
                }
            }
        })
    };
    let (from, to): (Box<dyn Read + Send>, Box<dyn Write + Send>) = (
        Box::new(send.stdout.take().unwrap()),
        Box::new(recv.stdin.take().unwrap()),
    );
    let a = match cut {
        Some(cut) => cut_pump(from, to, cut),
        None => pump(from, to),
    };
    let b = pump(
        Box::new(recv.stdout.take().unwrap()),
        Box::new(send.stdin.take().unwrap()),
    );
    let send_rc = send.wait().unwrap().code().unwrap_or(-1);
    let recv_rc = recv.wait().unwrap().code().unwrap_or(-1);
    let up_bytes = a.join().unwrap();
    b.join().unwrap();
    Run {
        send_rc,
        recv_rc,
        up_bytes,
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

/// A key id from `station`'s `.pub` in `dir`.
fn key_id(dir: &Path, station: &str) -> String {
    fs::read_to_string(dir.join(format!("{station}.pub")))
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("key_id "))
        .unwrap()
        .to_string()
}

fn fp_hex(data: &[u8]) -> String {
    wire::fingerprint(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// An item of four ITEM chunks: three of 8,192 bytes and one of 5,424.
fn big_item() -> Vec<u8> {
    (0..30_000u32).map(|i| (i * 7 % 251) as u8).collect()
}

/// Both sides with lab keys and `peer_auth = require`.
fn require_args<'a>(k0: &'a Path, k1: &'a Path) -> ([&'a str; 6], [&'a str; 4]) {
    (
        [
            "--lab-keys",
            s(k0),
            "--peer",
            "N1",
            "--peer-auth",
            "require",
        ],
        ["--lab-keys", s(k1), "--peer-auth", "require"],
    )
}

/// No custody either way, and both items where they started.
fn assert_nothing_moved(root: &Path, r: &Run) {
    let logs = format!("{}\n{}", r.send_log, r.recv_log);
    for log in [
        "state/custody-received.jsonl",
        "state/custody-given.jsonl",
        "r/custody-given.jsonl",
        "r/custody-received.jsonl",
    ] {
        assert!(records(&root.join(log)).is_empty(), "{log}\n{logs}");
    }
    assert!(root.join("queue/up").exists(), "the item stays queued");
    assert!(!root.join("sent/up").exists(), "{logs}");
    assert!(root.join("outbox/down").exists(), "{logs}");
    assert!(!root.join("r/outbox-sent/down").exists(), "{logs}");
}

/// Q53 AC 1-3 (gate AUTH-3): the link is cut one byte short of the end of
/// the third ITEM frame of a four-chunk item, so that frame's tag never
/// arrives. The caller keeps the item and the responder keeps the two
/// verified chunks only. The next session on the same directories runs
/// 0.3, resumes at 16,384, and both custody records name the peer's key.
#[test]
fn a_cut_authenticated_session_resumes_from_whole_item_frames() {
    let root = tmp("cut-resume");
    let (k0, k1) = key_pair(&root);
    let (send, recv) = require_args(&k0, &k1);
    let item = big_item();
    let (store, fp) = (root.join("r/store"), fp_hex(&item));
    let third_item_short: Cut = |f| {
        let items = f.iter().filter(|x| x.0 == wire::ITEM).count();
        (f.last().unwrap().0 == wire::ITEM && items == 3).then(|| f.last().unwrap().1 - 1)
    };

    let r = run_cut(&root, &item, &send, &recv, Some(third_item_short));
    let logs = format!("{}\n{}", r.send_log, r.recv_log);
    assert_eq!(r.send_rc, 2, "the caller's link broke\n{logs}");
    assert_ne!(r.recv_rc, 0, "{logs}");
    assert_nothing_moved(&root, &r);
    let part = fs::read(store.join(format!("{fp}.part")))
        .unwrap_or_else(|e| panic!("no partial kept: {e}\n{logs}"));
    assert_eq!(part.len(), 2 * ITEM_CHUNK, "{logs}");
    assert_eq!(part, item[..2 * ITEM_CHUNK]);
    assert!(!store.join(&fp).exists());

    let r = run_cut(&root, &item, &send, &recv, None);
    let logs = format!("{}\n{}", r.send_log, r.recv_log);
    assert_eq!((r.send_rc, r.recv_rc), (0, 0), "{logs}");
    assert!(r.send_log.contains("version Some((0, 3))"), "{logs}");
    assert!(
        r.send_log
            .contains(&format!("item_bytes={}", item.len() - 2 * ITEM_CHUNK)),
        "only the rest is sent\n{logs}"
    );
    assert_eq!(fs::read(store.join(&fp)).unwrap(), item);
    assert!(!store.join(format!("{fp}.part")).exists());
    assert!(root.join("sent/up").exists() && !root.join("queue/up").exists());
    let received = records(&root.join("state/custody-received.jsonl"));
    let given = records(&root.join("r/custody-given.jsonl"));
    assert_eq!((received.len(), given.len()), (1, 1), "{logs}");
    for (rec, key) in [
        (&received[0], key_id(&k1, "N1")),
        (&given[0], key_id(&k0, "N0")),
    ] {
        assert_eq!(rec["fp"], fp.as_str(), "{rec}");
        assert_eq!(rec["status"], 0, "{rec}");
        assert_eq!(peer_auth(rec), format!("authenticated({key})"), "{rec}");
    }
    let _ = fs::remove_dir_all(&root);
}

/// Q53 AC 4: a cut before the caller's first tagged message, at the end of
/// its untagged OFFER and one byte short of the end of its first tagged
/// frame, leaves no custody record on either side and no partial bytes.
#[test]
fn a_cut_before_the_callers_first_tag_leaves_no_custody() {
    let cuts: [(&str, Cut); 2] = [
        ("after the OFFER", |f| {
            (f.len() == CALLER_UNTAGGED).then(|| f[CALLER_UNTAGGED - 1].1)
        }),
        ("one byte short of the first tag", |f| {
            (f.len() == CALLER_UNTAGGED + 1).then(|| f[CALLER_UNTAGGED].1 - 1)
        }),
    ];
    for (what, cut) in cuts {
        let root = tmp("cut-early");
        let (k0, k1) = key_pair(&root);
        let (send, recv) = require_args(&k0, &k1);
        let item = big_item();
        let r = run_cut(&root, &item, &send, &recv, Some(cut));
        let logs = format!(
            "{what}: {} bytes up\n{}\n{}",
            r.up_bytes, r.send_log, r.recv_log
        );
        assert_eq!(r.send_rc, 2, "{logs}");
        assert_ne!(r.recv_rc, 0, "{logs}");
        assert_nothing_moved(&root, &r);
        let part = root.join(format!("r/store/{}.part", fp_hex(&item)));
        assert_eq!(fs::metadata(&part).map_or(0, |m| m.len()), 0, "{logs}");
        let _ = fs::remove_dir_all(&root);
    }
}
