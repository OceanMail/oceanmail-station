//! Station #340, ADR-026 §4: the daemon's OCP responder starts outside lab
//! mode only with `peer_auth = require`; in lab mode (`OCEANMAIL_OCP_LAB=1`)
//! `off`, `prefer` and `require` all start. Real process on loopback.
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

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The Station daemon with its OCP responder on, pointed at a TNC port
/// nobody listens on, plus `extra` `OCEANMAIL_OCP*` settings.
fn spawn(extra: &[(&str, &str)]) -> Station {
    let root = std::env::temp_dir().join(format!("oceanmail-ocp-auth-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let port = free_port();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"));
    for (k, _) in std::env::vars().filter(|(k, _)| k.starts_with("OCEANMAIL_OCP")) {
        cmd.env_remove(k);
    }
    let child = cmd
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{port}"))
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", "/bin/true")
        .env_remove("OCEANMAIL_LAB_MODE")
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_LAN_TLS_BIND")
        .env("OCEANMAIL_OCP", "responder")
        .env("OCEANMAIL_OCP_MYCALL", "N1")
        .env("OCEANMAIL_OCP_SEALING", "0")
        .env("OCEANMAIL_OCP_TNC_PORT", free_port().to_string())
        .env("OCEANMAIL_OCP_STORE", root.join("ocp-store"))
        .envs(extra.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Station { child, port, root }
}

fn healthy(port: u16) -> bool {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    if write!(
        stream,
        "GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut raw = String::new();
    let _ = stream.read_to_string(&mut raw);
    raw.starts_with("HTTP/1.1 200")
}

/// Starts: the health route answers while the process is still running.
fn assert_starts(extra: &[(&str, &str)]) {
    let mut s = spawn(extra);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            let mut err = String::new();
            let _ = s.child.stderr.take().unwrap().read_to_string(&mut err);
            panic!("{extra:?}: exited ({status}) instead of starting: {err}");
        }
        if healthy(s.port) {
            return;
        }
        assert!(Instant::now() < deadline, "{extra:?}: did not start");
        sleep(Duration::from_millis(25));
    }
}

/// Refuses to start: exits non-zero with stderr naming the policy.
fn assert_refused(extra: &[(&str, &str)], shown: &str) {
    let mut s = spawn(extra);
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(status) = s.child.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "{extra:?}: was accepted");
        sleep(Duration::from_millis(25));
    };
    assert!(!status.success(), "{extra:?}: must fail startup");
    let mut err = String::new();
    s.child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut err)
        .unwrap();
    assert!(
        err.contains(&format!(
            "OCEANMAIL_OCP_PEER_AUTH={shown}: outside lab mode"
        )) && err.contains("require"),
        "{extra:?}: {err}"
    );
}

#[test]
fn outside_lab_mode_only_require_starts_the_ocp_responder() {
    // The default is `prefer`.
    assert_refused(&[], "prefer");
    assert_refused(&[("OCEANMAIL_OCP_PEER_AUTH", "off")], "off");
    assert_refused(&[("OCEANMAIL_OCP_PEER_AUTH", "prefer")], "prefer");
    assert_refused(
        &[
            ("OCEANMAIL_OCP_LAB", "0"),
            ("OCEANMAIL_OCP_PEER_AUTH", "prefer"),
        ],
        "prefer",
    );
    assert_starts(&[("OCEANMAIL_OCP_PEER_AUTH", "require")]);
}

#[test]
fn in_lab_mode_every_peer_auth_policy_starts_the_ocp_responder() {
    for policy in ["off", "prefer", "require"] {
        assert_starts(&[
            ("OCEANMAIL_OCP_LAB", "1"),
            ("OCEANMAIL_OCP_PEER_AUTH", policy),
        ]);
    }
    assert_starts(&[("OCEANMAIL_OCP_LAB", "1")]);
}
