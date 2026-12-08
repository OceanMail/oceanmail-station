// SPDX-License-Identifier: AGPL-3.0-only
//! Interop: Rust OCP 0.1 (`oceanmail-ocp`) against the Python S0 prototype
//! (`lab/s0-sim/ocp.py`), both directions, over pipes. No Mercury.
//!
//! Needs `python3`, so the tests are ignored by default; CI runs them with
//! `cargo test --test ocp_python_interop -- --ignored`
//! (`.github/workflows/ocp-interop.yml`). Evidence level: INTEGRATION (two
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
            // dropping `to` closes the far side's stdin
        })
    };
    let a = pump(
        Box::new(rs.stdout.take().unwrap()),
        Box::new(py.stdin.take().unwrap()),
    );
    let b = pump(
        Box::new(py.stdout.take().unwrap()),
        Box::new(rs.stdin.take().unwrap()),
    );
    let rs_rc = rs.wait().unwrap().code().unwrap_or(-1);
    let py_rc = py.wait().unwrap().code().unwrap_or(-1);
    a.join().unwrap();
    b.join().unwrap();
    (rs_rc, py_rc)
}

/// Run `python3 ocp.py send` with a stand-in `mercury_tnc.py` that execs the
/// Rust responder on the same stdin/stdout, so the prototype's caller code
/// runs unmodified.
fn python_caller_rust_responder(root: &Path, recv_args: &[&str], send_args: &[&str]) -> i32 {
    let lab = root.join("lab");
    fs::create_dir_all(&lab).unwrap();
    fs::copy(prototype(), lab.join("ocp.py")).unwrap();
    fs::write(
        lab.join("mercury_tnc.py"),
        r#"import os, sys
argv = sys.argv[1:]
if "--progress-file" in argv:
    open(argv[argv.index("--progress-file") + 1], "a").close()
binary = os.environ["OCP_RS_BIN"]
os.execv(binary, [binary, "recv"] + os.environ["OCP_RS_RECV_ARGS"].split("\x1f"))
"#,
    )
    .unwrap();
    let out = Command::new("python3")
        .arg(lab.join("ocp.py"))
        .arg("send")
        .args(["--tnc-port", "1", "--peer", "N1", "--mycall", "N0"])
        .args(send_args)
        .env("OCP_RS_BIN", RUST_BIN)
        .env("OCP_RS_RECV_ARGS", recv_args.join("\x1f"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(root.join("py-send.log")).unwrap())
        .status()
        .unwrap();
    out.code().unwrap_or(-1)
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

fn logs(root: &Path) -> String {
    let mut out = String::new();
    for f in ["py-recv.log", "rs-send.log", "py-send.log"] {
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
    for d in &items {
        assert_eq!(fs::read(store.join(fp_hex(d))).unwrap(), *d);
    }
    let custody = fs::read_to_string(root.join("state/custody-received.jsonl")).unwrap();
    assert_eq!(custody.lines().count(), 3);

    fill_queue(&queue);
    let rc = python_caller_rust_responder(&root, &recv, &send);
    assert_eq!(rc, 0, "{}", logs(&root));
    let given = fs::read_to_string(root.join("custody-given.jsonl")).unwrap();
    assert_eq!(given.matches("\"repeat\":true").count(), 3, "{given}");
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
    for d in &items {
        assert_eq!(fs::read(n2.join(fp_hex(d))).unwrap(), *d);
        // the relay keeps its copy (ADR-005: no delete-on-handoff)
        assert!(relay.join(fp_hex(d)).is_file());
    }
    fs::remove_dir_all(root).unwrap();
}
