//! Process lifecycle: bounded `postqueue -j`, SIGTERM shutdown, and strict
//! interval settings (issue #45). Real process on loopback.
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::{Duration, Instant},
};

struct Station {
    child: Child,
    port: u16,
    root: PathBuf,
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn spawn(postqueue_body: &str, extra: &[(&str, &str)]) -> Station {
    let root = std::env::temp_dir().join(format!("oceanmail-lifecycle-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let postqueue = root.join("postqueue");
    std::fs::write(&postqueue, format!("#!/bin/sh\n{postqueue_body}\n")).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&postqueue, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{port}"))
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", &postqueue)
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_LAN_TLS_BIND")
        .env_remove("OCEANMAIL_QUEUE_POLL_SECONDS")
        .env_remove("OCEANMAIL_POSTQUEUE_TIMEOUT_SECONDS")
        .envs(extra.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    Station { child, port, root }
}

fn get(port: u16, path: &str) -> Option<(u16, serde_json::Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let status = raw.split_whitespace().nth(1)?.parse().ok()?;
    let body = raw.split_once("\r\n\r\n")?.1;
    Some((
        status,
        serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
    ))
}

fn wait_healthy(s: &Station) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if get(s.port, "/api/v1/health").map(|r| r.0) == Some(200) {
            return;
        }
        sleep(Duration::from_millis(25));
    }
    panic!("Station did not start");
}

#[test]
fn hung_postqueue_is_killed_and_reported_as_a_failed_observation() {
    let s = spawn(
        "exec sleep 600",
        &[
            ("OCEANMAIL_QUEUE_POLL_SECONDS", "1"),
            ("OCEANMAIL_POSTQUEUE_TIMEOUT_SECONDS", "1"),
        ],
    );
    wait_healthy(&s);
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let (_, v) = get(s.port, "/api/v1/queues/outbound/observer").unwrap();
        if v["consecutive_failures"].as_u64().unwrap_or(0) >= 2 {
            assert!(
                v["last_error"].as_str().unwrap().contains("timed out"),
                "{v}"
            );
            assert!(
                v["last_success_at_unix"].is_null(),
                "no snapshot reconciled: {v}"
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "observer stuck behind a hung child: {v}"
        );
        sleep(Duration::from_millis(200));
    }
}

#[test]
fn sigterm_shuts_down_cleanly() {
    let mut s = spawn("exit 0", &[]);
    wait_healthy(&s);
    let pid = s.child.id().to_string();
    assert!(Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap()
        .success());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            assert!(status.success(), "exit after SIGTERM: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "Station ignored SIGTERM");
        sleep(Duration::from_millis(50));
    }
}

#[test]
fn malformed_or_zero_intervals_fail_startup() {
    for (name, value) in [
        ("OCEANMAIL_QUEUE_POLL_SECONDS", "five"),
        ("OCEANMAIL_QUEUE_POLL_SECONDS", "0"),
        ("OCEANMAIL_POSTQUEUE_TIMEOUT_SECONDS", "-1"),
    ] {
        let mut s = spawn("exit 0", &[(name, value)]);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = s.child.try_wait().unwrap() {
                assert!(!status.success(), "{name}={value} must fail startup");
                break;
            }
            assert!(Instant::now() < deadline, "{name}={value} was accepted");
            sleep(Duration::from_millis(50));
        }
    }
}
