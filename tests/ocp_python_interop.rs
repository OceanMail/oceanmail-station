// SPDX-License-Identifier: AGPL-3.0-only
//! Interop: Rust OCP (`oceanmail-ocp`, speaks 0.1 and 0.2) against the
//! Python S0 prototype (`lab/s0-sim/ocp.py`, 0.1 only), both directions,
//! over pipes. No Mercury. Every session must fall back to 0.1: each test
//! checks the negotiated version and that no PROGRESS (0x08) frame reached
//! the Python peer.
//!
//! Needs `python3`, so the tests are ignored by default; CI runs them with
//! `cargo test --test ocp_python_interop -- --ignored`
//! (`.github/workflows/ocp-rust.yml`). Evidence level: INTEGRATION (two
//! implementations over a byte pipe), not SIMULATOR and not on air.

use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
};

const RUST_BIN: &str = env!("CARGO_BIN_EXE_oceanmail-ocp");

fn prototype() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("lab/s0-sim/ocp.py")
}

fn tmp(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ocp-interop-{tag}-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&d).unwrap();
    d
}

fn fp_hex(data: &[u8]) -> String {
    Sha256::digest(data)[..16]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn payload(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| (i as u8).wrapping_mul(17).wrapping_add(seed))
        .collect()
}

/// Queue with three items: empty-ish small, multi-chunk, mid-size.
fn fill_queue(dir: &Path) -> Vec<Vec<u8>> {
    let items = vec![payload(5, 1), payload(30_000, 2), payload(8193, 3)];
    fs::create_dir_all(dir).unwrap();
    for (i, d) in items.iter().enumerate() {
        fs::write(dir.join(format!("mail-{i:03}")), d).unwrap();
    }
    items
}

/// Run the Rust caller (`--stdio`) against `python3 ocp.py recv`, wiring
/// each one's stdout to the other's stdin.
fn rust_caller_python_responder(root: &Path, recv_args: &[&str], send_args: &[&str]) -> (i32, i32) {
    let mut py = Command::new("python3")
        .arg(prototype())
        .arg("recv")
        .args(recv_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(root.join("py-recv.log")).unwrap())
        .spawn()
        .expect("python3 must be installed for the interop test");
    let mut rs = Command::new(RUST_BIN)
        .arg("send")
        .arg("--stdio")
        .args(send_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(root.join("rs-send.log")).unwrap())
        .spawn()
        .unwrap();
    // `capture`, when set, gets a copy of every byte pumped (append).
    let pump = |mut from: Box<dyn Read + Send>,
                mut to: Box<dyn Write + Send>,
                capture: Option<PathBuf>| {
        thread::spawn(move || {
            let mut cap = capture.map(|p| {
                fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(p)
                    .unwrap()
            });
            let mut buf = [0u8; 4096];
            loop {
                match from.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(c) = cap.as_mut() {
                            c.write_all(&buf[..n]).unwrap();
                        }
                        if to.write_all(&buf[..n]).and_then(|_| to.flush()).is_err() {
                            break;
                        }
                    }
                }
            }
            // dropping `to` closes the far side's stdin
        })
    };
    let _ = fs::remove_file(root.join(TO_PYTHON));
    let a = pump(
        Box::new(rs.stdout.take().unwrap()),
        Box::new(py.stdin.take().unwrap()),
        Some(root.join(TO_PYTHON)),
    );
    let b = pump(
        Box::new(py.stdout.take().unwrap()),
        Box::new(rs.stdin.take().unwrap()),
        None,
    );
    let rs_rc = rs.wait().unwrap().code().unwrap_or(-1);
    let py_rc = py.wait().unwrap().code().unwrap_or(-1);
    a.join().unwrap();
    b.join().unwrap();
    (rs_rc, py_rc)
}

/// Run `python3 ocp.py send` with a stand-in `mercury_tnc.py` that runs the
/// Rust responder and relays bytes both ways, so the prototype's caller code
/// runs unmodified. The stand-in copies the Rust responder's output to
/// `root/TO_PYTHON`, the caller's bytes it passed on to `root/TO_RUST`, and
/// the responder's stderr to `root/rs-recv.log`. With `cut_after`,
/// it passes only that many caller bytes to the responder and then closes
/// the responder's input, like a link that drops mid-session.
fn python_caller_rust_responder(root: &Path, recv_args: &[&str], send_args: &[&str]) -> i32 {
    python_caller_rust_responder_cut(root, recv_args, send_args, None)
}

fn python_caller_rust_responder_cut(
    root: &Path,
    recv_args: &[&str],
    send_args: &[&str],
    cut_after: Option<usize>,
) -> i32 {
    let lab = root.join("lab");
    fs::create_dir_all(&lab).unwrap();
    fs::copy(prototype(), lab.join("ocp.py")).unwrap();
    fs::write(
        lab.join("mercury_tnc.py"),
        r#"import os, subprocess, sys, threading
argv = sys.argv[1:]
if "--progress-file" in argv:
    open(argv[argv.index("--progress-file") + 1], "a").close()
binary = os.environ["OCP_RS_BIN"]
cap = os.environ["OCP_CAPTURE_DIR"]
cut = int(os.environ.get("OCP_CUT_AFTER") or -1)
rs = subprocess.Popen([binary, "recv"] + os.environ["OCP_RS_RECV_ARGS"].split("\x1f"),
                      stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0,
                      stderr=open(os.path.join(cap, "rs-recv.log"), "ab"))
def to_rust():
    passed = 0
    seen = open(os.path.join(cap, "to-rust.bin"), "wb")
    while True:
        b = os.read(0, 65536)
        if not b:
            break
        if cut >= 0:
            if passed >= cut:
                continue  # the link is down: drain and drop
            b = b[:cut - passed]
        passed += len(b)
        seen.write(b)
        seen.flush()
        try:
            rs.stdin.write(b)
        except OSError:
            break
        if passed == cut:
            rs.stdin.close()
    try:
        rs.stdin.close()
    except OSError:
        pass
threading.Thread(target=to_rust, daemon=True).start()
with open(os.path.join(cap, "to-python.bin"), "wb") as f:
    while True:
        b = rs.stdout.read(65536)
        if not b:
            break
        f.write(b)
        try:
            os.write(1, b)
        except OSError:
            pass
rs.wait()
os._exit(0)
"#,
    )
    .unwrap();
    let _ = fs::remove_file(root.join(TO_PYTHON));
    let out = Command::new("python3")
        .arg(lab.join("ocp.py"))
        .arg("send")
        .args(["--tnc-port", "1", "--peer", "N1", "--mycall", "N0"])
        .args(send_args)
        .env("OCP_RS_BIN", RUST_BIN)
        .env("OCP_RS_RECV_ARGS", recv_args.join("\x1f"))
        .env("OCP_CAPTURE_DIR", root)
        .env(
            "OCP_CUT_AFTER",
            cut_after.map(|n| n.to_string()).unwrap_or_default(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(root.join("py-send.log")).unwrap())
        .status()
        .unwrap();
    out.code().unwrap_or(-1)
}

/// Bytes the Rust side sent to the Python peer in the last session.
const TO_PYTHON: &str = "to-python.bin";
/// Bytes the Python caller's link passed to the Rust responder in the last
/// session (`python_caller_rust_responder*` only).
const TO_RUST: &str = "to-rust.bin";

/// Split an OCP byte stream into `(type, body)` frames (`type: u8`,
/// `len: varint`, `body`). A frame cut short at the end is dropped.
fn frames(mut b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut out = Vec::new();
    while let Some((&t, rest)) = b.split_first() {
        let Some((len, used)) = varint(rest) else {
            break;
        };
        let rest = &rest[used..];
        let len = len as usize;
        if rest.len() < len {
            break;
        }
        out.push((t, rest[..len].to_vec()));
        b = &rest[len..];
    }
    out
}

/// Unsigned LEB128: `(value, bytes used)`.
fn varint(b: &[u8]) -> Option<(u64, usize)> {
    let mut v = 0u64;
    for (i, &x) in b.iter().enumerate().take(10) {
        v |= u64::from(x & 0x7f) << (7 * i);
        if x & 0x80 == 0 {
            return Some((v, i + 1));
        }
    }
    None
}

const PROGRESS: u8 = 0x08;
const ITEM: u8 = 0x04;

/// The last session ran at 0.1 (per the Rust side's log) and no PROGRESS
/// frame went to the Python peer. `rust_log` is `rs-send.log` (Rust caller)
/// or `rs-recv.log` (Rust responder). A session refused with an ERROR
/// before it settled a version logs `version None`; that is accepted, never
/// any version other than 0.1.
fn assert_fell_back_to_0_1(root: &Path, rust_log: &str) {
    let log = fs::read_to_string(root.join(rust_log)).unwrap_or_default();
    let last = log
        .lines()
        .rfind(|l| l.contains(" version "))
        .unwrap_or_else(|| panic!("no session line in {rust_log}\n{}", logs(root)));
    let refused = last.contains("version None") && last.contains("ERROR");
    assert!(
        last.contains("version Some((0, 1))") || refused,
        "negotiated version is not 0.1: {last}\n{}",
        logs(root)
    );
    let sent = fs::read(root.join(TO_PYTHON)).unwrap_or_default();
    let fr = frames(&sent);
    assert!(!fr.is_empty(), "nothing reached the Python peer");
    assert!(
        fr.iter().all(|(t, _)| *t != PROGRESS),
        "PROGRESS frame sent to the 0.1 Python peer\n{}",
        logs(root)
    );
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn logs(root: &Path) -> String {
    let mut out = String::new();
    for f in ["py-recv.log", "rs-send.log", "py-send.log", "rs-recv.log"] {
        if let Ok(t) = fs::read_to_string(root.join(f)) {
            out.push_str(&format!("--- {f}\n{t}"));
        }
    }
    out
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn rust_caller_to_python_responder_then_repeat() {
    let root = tmp("rs2py");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    let items = fill_queue(&queue);
    let store = root.join("py-store");
    let send = [
        "--mycall",
        "N0",
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
    ];
    let recv = ["--store", s(&store), "--station", "N1"];
    let (rs, py) = rust_caller_python_responder(&root, &recv, &send);
    assert_eq!((rs, py), (0, 0), "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-send.log");
    for d in &items {
        assert_eq!(fs::read(store.join(fp_hex(d))).unwrap(), *d);
    }
    assert_eq!(
        fs::read_dir(&queue).unwrap().count(),
        0,
        "queue moved to sent"
    );
    assert_eq!(fs::read_dir(root.join("sent")).unwrap().count(), 3);

    // Offer again: the prototype answers CUSTODY 0 for held items, no bytes.
    fill_queue(&queue);
    let (rs, py) = rust_caller_python_responder(&root, &recv, &send);
    assert_eq!((rs, py), (0, 0), "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-send.log");
    assert!(
        fs::read_to_string(root.join("rs-send.log"))
            .unwrap()
            .contains("item_bytes=0"),
        "{}",
        logs(&root)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn rust_caller_resumes_python_partial() {
    let root = tmp("rs2py-resume");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    let items = fill_queue(&queue);
    let store = root.join("py-store");
    fs::create_dir_all(&store).unwrap();
    // the prototype holds 12,000 bytes of the 30,000-byte item
    fs::write(
        store.join(format!("{}.part", fp_hex(&items[1]))),
        &items[1][..12_000],
    )
    .unwrap();
    let send = [
        "--mycall",
        "N0",
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
    ];
    let (rs, py) =
        rust_caller_python_responder(&root, &["--store", s(&store), "--station", "N1"], &send);
    assert_eq!((rs, py), (0, 0), "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-send.log");
    assert_eq!(fs::read(store.join(fp_hex(&items[1]))).unwrap(), items[1]);
    // 5 + (30,000 - 12,000) + 8,193 item bytes
    assert!(
        fs::read_to_string(root.join("rs-send.log"))
            .unwrap()
            .contains("item_bytes=26198"),
        "{}",
        logs(&root)
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn python_caller_to_rust_responder_then_repeat() {
    let root = tmp("py2rs");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    let items = fill_queue(&queue);
    let store = root.join("rs-store");
    let send = [
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
    ];
    let recv = ["--store", s(&store), "--station", "N1"];
    let rc = python_caller_rust_responder(&root, &recv, &send);
    assert_eq!(rc, 0, "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    for d in &items {
        assert_eq!(fs::read(store.join(fp_hex(d))).unwrap(), *d);
    }
    let custody = fs::read_to_string(root.join("state/custody-received.jsonl")).unwrap();
    assert_eq!(custody.lines().count(), 3);

    fill_queue(&queue);
    let rc = python_caller_rust_responder(&root, &recv, &send);
    assert_eq!(rc, 0, "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    let given = fs::read_to_string(root.join("custody-given.jsonl")).unwrap();
    assert_eq!(given.matches("\"repeat\":true").count(), 3, "{given}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn rust_responder_keeps_python_partial_and_resumes() {
    let root = tmp("py2rs-resume");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    let items = fill_queue(&queue);
    let store = root.join("rs-store");
    let send = [
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
    ];
    let recv = ["--store", s(&store), "--station", "N1"];

    // Call 1: the link drops after 15,000 caller bytes, inside the
    // 30,000-byte item (index 1). The responder never sends CUSTODY.
    let rc = python_caller_rust_responder_cut(&root, &recv, &send, Some(15_000));
    assert_ne!(rc, 0, "the cut call must not succeed\n{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    let part = store.join(format!("{}.part", fp_hex(&items[1])));
    let kept = fs::metadata(&part)
        .unwrap_or_else(|_| panic!("no partial kept\n{}", logs(&root)))
        .len();
    assert!(kept > 0 && kept < 30_000, "partial is {kept} bytes");
    assert!(!store.join(fp_hex(&items[1])).exists());
    assert!(
        !state.join("custody-received.jsonl").exists(),
        "no custody from the cut call"
    );
    assert_eq!(fs::read_dir(&queue).unwrap().count(), 3);

    // Call 2: the Python caller offers the same queue; the Rust responder
    // wants item 1 from the stored offset and completes it.
    let rc = python_caller_rust_responder(&root, &recv, &send);
    assert_eq!(rc, 0, "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    let starts: Vec<u64> = frames(&fs::read(root.join(TO_RUST)).unwrap())
        .into_iter()
        .filter(|(t, _)| *t == ITEM)
        .filter_map(|(_, body)| {
            let (index, used) = varint(&body)?;
            let (offset, _) = varint(&body[used..])?;
            (index == 1).then_some(offset)
        })
        .collect();
    assert_eq!(
        starts.first().copied(),
        Some(kept),
        "item 1 resumed from the stored offset"
    );
    for d in &items {
        assert_eq!(fs::read(store.join(fp_hex(d))).unwrap(), *d);
    }
    assert!(!part.exists(), "partial renamed into place");
    let custody = fs::read_to_string(state.join("custody-received.jsonl")).unwrap();
    for d in &items {
        let fp = fp_hex(d);
        let recs: Vec<&str> = custody.lines().filter(|l| l.contains(&fp)).collect();
        assert_eq!(recs.len(), 1, "one custody record per item: {custody}");
        assert!(recs[0].contains("\"status\": 0"), "{custody}");
    }
    assert_eq!(fs::read_dir(&queue).unwrap().count(), 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn rust_responder_refuses_band_with_error_3() {
    let root = tmp("py2rs-band");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    fill_queue(&queue);
    let store = root.join("rs-store");
    let send = [
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
        "--band",
        "2",
    ];
    let recv = ["--store", s(&store), "--station", "N1", "--band", "1"];
    let rc = python_caller_rust_responder(&root, &recv, &send);
    // ocp.py send exits 5 on a peer ERROR
    assert_eq!(rc, 5, "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    // log format of main's ocp.py, or of the hardened one (station PR #48)
    let log = fs::read_to_string(root.join("py-send.log")).unwrap();
    assert!(
        log.contains("peer error b'\\x03") || log.contains("peer error 3"),
        "{}",
        logs(&root)
    );
    assert_eq!(
        fs::read_dir(&queue).unwrap().count(),
        3,
        "nothing left the queue"
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn sealing_mismatch_both_directions() {
    let root = tmp("seal");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    fill_queue(&queue);
    let store = root.join("store");
    let send = [
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
        "--sealing",
        "1",
    ];
    let recv = ["--store", s(&store), "--station", "N1", "--sealing", "0"];
    assert_eq!(
        python_caller_rust_responder(&root, &recv, &send),
        5,
        "{}",
        logs(&root)
    );
    assert_fell_back_to_0_1(&root, "rs-recv.log");

    let send_rs = [
        "--mycall",
        "N0",
        "--queue",
        s(&queue),
        "--sent",
        s(&sent),
        "--state",
        s(&state),
        "--sealing",
        "1",
    ];
    let (rs, py) = rust_caller_python_responder(&root, &recv, &send_rs);
    // prototype responder sends ERROR 2 and exits 5; the Rust caller exits 5
    assert_eq!((rs, py), (5, 5), "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-send.log");
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "needs python3; run by .github/workflows/ocp-rust.yml"]
fn two_hop_chain_python_rust_relay_python() {
    // N0 (Python caller) -> N1 (Rust responder, then Rust relay caller
    // with --from-store) -> N2 (Python responder). Spec §5: the relay that
    // took custody becomes the caller; item and fingerprint unchanged.
    let root = tmp("chain");
    let (sent, state) = (root.join("sent"), root.join("state"));
    let queue = root.join("queue");
    let items = fill_queue(&queue);
    let relay = root.join("n1").join("store");
    let rc = python_caller_rust_responder(
        &root,
        &["--store", s(&relay), "--station", "N1"],
        &[
            "--queue",
            s(&queue),
            "--sent",
            s(&sent),
            "--state",
            s(&state),
        ],
    );
    assert_eq!(rc, 0, "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-recv.log");
    let n2 = root.join("n2").join("store");
    let relay_state = root.join("n1").join("state");
    let (rs, py) = rust_caller_python_responder(
        &root,
        &["--store", s(&n2), "--station", "N2"],
        &[
            "--mycall",
            "N1",
            "--from-store",
            s(&relay),
            "--state",
            s(&relay_state),
        ],
    );
    assert_eq!((rs, py), (0, 0), "{}", logs(&root));
    assert_fell_back_to_0_1(&root, "rs-send.log");
    for d in &items {
        assert_eq!(fs::read(n2.join(fp_hex(d))).unwrap(), *d);
        // the relay keeps its copy (ADR-005: no delete-on-handoff)
        assert!(relay.join(fp_hex(d)).is_file());
    }
    fs::remove_dir_all(root).unwrap();
}
