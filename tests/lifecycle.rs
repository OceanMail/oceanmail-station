// SPDX-License-Identifier: AGPL-3.0-only
//! Station process lifecycle (station #45): SIGTERM shutdown, fail-closed
//! poll settings, stale queue-observer health.

#![cfg(unix)]

use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn root() -> PathBuf {
    let root = std::env::temp_dir().join(format!("oceanmail-lifecycle-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn script(root: &std::path::Path, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = root.join("postqueue");
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o700)).unwrap();
    p
}

fn spawn(
    root: &std::path::Path,
    postqueue: &std::path::Path,
    extra: &[(&str, &str)],
) -> (Child, u16) {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{port}"))
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", postqueue)
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_QUEUE_POLL_SECONDS")
        .envs(extra.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    (child, port)
}

fn get(port: u16, path: &str) -> Option<String> {
    use std::io::{Read, Write};
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    write!(s, "GET {path} HTTP/1.0\r\nHost: localhost\r\n\r\n").ok()?;
    let mut out = String::new();
    s.read_to_string(&mut out).ok()?;
    Some(out)
}

fn wait_up(port: u16) {
    let t0 = Instant::now();
    while t0.elapsed() < Duration::from_secs(20) {
        if get(port, "/api/v1/health").is_some_and(|r| r.contains("200")) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("station did not come up");
}

fn wait_exit(child: &mut Child, limit: Duration) -> Option<std::process::ExitStatus> {
    let t0 = Instant::now();
    while t0.elapsed() < limit {
        if let Some(st) = child.try_wait().unwrap() {
            return Some(st);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    None
}

#[test]
fn sigterm_shuts_down_cleanly() {
    let root = root();
    let pq = script(&root, "exit 0");
    let (mut child, port) = spawn(&root, &pq, &[]);
    wait_up(port);
    unsafe {
        libc::kill(child.id() as i32, libc::SIGTERM);
    }
    let st = wait_exit(&mut child, Duration::from_secs(10));
    if st.is_none() {
        let _ = child.kill();
    }
    let st = st.expect("station ignored SIGTERM");
    assert!(st.success(), "exit status {st:?}");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn bad_poll_setting_fails_at_startup() {
    let root = root();
    let pq = script(&root, "exit 0");
    for bad in ["0", "five", ""] {
        let (mut child, _) = spawn(&root, &pq, &[("OCEANMAIL_QUEUE_POLL_SECONDS", bad)]);
        let st = wait_exit(&mut child, Duration::from_secs(10));
        if st.is_none() {
            let _ = child.kill();
        }
        assert!(st.is_some_and(|s| !s.success()), "{bad:?} accepted");
    }
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn failing_observer_reports_stale() {
    let root = root();
    let pq = script(&root, "exit 1");
    let (mut child, port) = spawn(&root, &pq, &[("OCEANMAIL_QUEUE_POLL_SECONDS", "1")]);
    wait_up(port);
    std::thread::sleep(Duration::from_millis(5000));
    let body = get(port, "/api/v1/queues/outbound/observer").unwrap_or_default();
    let _ = child.kill();
    let _ = child.wait();
    assert!(body.contains("\"stale\":true"), "{body}");
    assert!(body.contains("\"consecutive_failures\":"), "{body}");
    let _ = std::fs::remove_dir_all(root);
}
