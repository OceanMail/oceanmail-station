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

/// Laboratory bearer with `station_status_read` (station #116: the loopback
/// diagnostic routes need it). Synthetic, test only.
const STATUS_TOKEN: &str = "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a";
/// A valid laboratory bearer without `station_status_read`.
const OTHER_TOKEN: &str = "6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b6b";

fn write_lab_auth(root: &std::path::Path) -> PathBuf {
    use std::os::unix::fs::OpenOptionsExt;
    let credential = |token: &str, name: &str, permissions: &[&str]| {
        serde_json::json!({
            "token": token,
            "user_id": format!("user-{name}"),
            "role": "operator",
            "permissions": permissions,
            "device_id": format!("device-{name}"),
            "device_trusted": true,
            "account_grants": [],
            "expires_at_unix": 4_000_000_000i64
        })
    };
    let config = serde_json::json!({
        "laboratory_only": true,
        "credentials": [
            credential(STATUS_TOKEN, "status", &["station_status_read"]),
            credential(OTHER_TOKEN, "other", &["auth_context_read"]),
        ]
    });
    let path = root.join("auth.json");
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(config.to_string().as_bytes()).unwrap();
    path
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
        .env("OCEANMAIL_LAB_MODE", "1")
        .env("OCEANMAIL_LAB_AUTH_FILE", write_lab_auth(&root))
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

/// GET with the `station_status_read` laboratory bearer.
fn get(port: u16, path: &str) -> Option<(u16, serde_json::Value)> {
    get_as(port, path, Some(STATUS_TOKEN))
}

fn get_as(port: u16, path: &str, token: Option<&str>) -> Option<(u16, serde_json::Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let authorization = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{authorization}Connection: close\r\n\r\n"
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
        if get_as(s.port, "/api/v1/health", None).map(|r| r.0) == Some(200) {
            return;
        }
        sleep(Duration::from_millis(25));
    }
    panic!("Station did not start");
}

/// Station #116: every loopback diagnostic route needs a
/// `StationStatusRead` credential. Only health is public.
#[test]
fn loopback_diagnostic_routes_require_station_status_read() {
    let s = spawn("exit 0", &[]);
    wait_healthy(&s);
    let unknown = "7c".repeat(32);
    for path in [
        "/api/v1/station",
        "/api/v1/queues/outbound",
        "/api/v1/queues/outbound/history",
        "/api/v1/queues/outbound/observer",
        "/api/v1/security/storage",
        "/api/v1/status/summary",
    ] {
        let status = |token| get_as(s.port, path, token).map(|r| r.0);
        assert_eq!(status(None), Some(401), "{path} without a credential");
        assert_eq!(status(Some(&unknown)), Some(401), "{path} unknown token");
        assert_eq!(
            status(Some(OTHER_TOKEN)),
            Some(403),
            "{path} without station_status_read"
        );
        let (code, body) = get_as(s.port, path, Some(STATUS_TOKEN)).unwrap();
        assert_eq!(code, 200, "{path} with station_status_read");
        assert!(body.is_object(), "{path}: {body}");
    }
    // A refusal carries no route data.
    let (_, refused) = get_as(s.port, "/api/v1/station", None).unwrap();
    assert_eq!(refused, serde_json::json!({"error": "unauthorized"}));
    // Health stays public, with or without a credential.
    for token in [None, Some(STATUS_TOKEN), Some(unknown.as_str())] {
        let (code, health) = get_as(s.port, "/api/v1/health", token).unwrap();
        assert_eq!(code, 200);
        assert_eq!(health["status"], "ok");
    }
}

/// Station #322: the status-bar summary reports only what the Station
/// observes. With no radio observer, no OCP spool and no Internet observer,
/// nothing is reported as observed except the queue count once the
/// background observer has polled; and nothing is ever "connected".
#[test]
fn status_summary_reports_sources_truthfully() {
    // A spool with one custody record (at 1700000000) and one local
    // hand-off, which is not peer contact and must not count.
    let spool = std::env::temp_dir().join(format!("oceanmail-summary-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&spool).unwrap();
    let fp = "ab".repeat(32);
    std::fs::write(
        spool.join("custody-given.jsonl"),
        format!("{{\"ts\":1700000000,\"fp\":\"{fp}\",\"status\":0}}\n"),
    )
    .unwrap();
    std::fs::write(
        spool.join("handed-to-postfix.jsonl"),
        format!("{{\"ts\":1800000000,\"fp\":\"{fp}\",\"evidence\":\"handed_to_postfix\"}}\n"),
    )
    .unwrap();
    let s = spawn(
        "exit 0",
        &[("OCEANMAIL_OCP_STATE_DIR", spool.to_str().unwrap())],
    );
    wait_healthy(&s);
    let deadline = Instant::now() + Duration::from_secs(20);
    let body = loop {
        let (code, body) = get(s.port, "/api/v1/status/summary").unwrap();
        assert_eq!(code, 200, "{body}");
        if body["queued"]["state"] == "observed" || Instant::now() > deadline {
            break body;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    assert_eq!(body["internet"]["state"], "not_yet", "{body}");
    assert_eq!(body["internet"]["value"], serde_json::Value::Null);
    assert_eq!(body["radio"]["state"], "not_configured", "{body}");
    assert_eq!(body["radio"]["value"], serde_json::Value::Null);
    assert_eq!(body["grid"]["source"], "ocp_spool_latest_custody_proxy");
    assert_eq!(body["grid"]["state"], "observed", "{body}");
    assert_eq!(body["grid"]["observed_at_unix"], 1_700_000_000);
    assert_eq!(body["queued"]["state"], "observed", "{body}");
    assert_eq!(body["queued"]["count"], 0);
    assert!(!body.to_string().to_ascii_lowercase().contains("connected"));
    std::fs::remove_dir_all(spool).unwrap();
}

/// Station #188: outside lab mode (`OCEANMAIL_LAB_MODE` unset) a set
/// `OCEANMAIL_LAB_AUTH_FILE` is ignored with a logged warning, so its
/// laboratory bearer is refused.
#[test]
fn lab_auth_file_is_ignored_outside_lab_mode() {
    let root = std::env::temp_dir().join(format!("oceanmail-nolab-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let log = root.join("station.log");
    let child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{port}"))
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", "/bin/true")
        .env("OCEANMAIL_LAB_AUTH_FILE", write_lab_auth(&root))
        .env_remove("OCEANMAIL_LAB_MODE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_LAN_TLS_BIND")
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&log).unwrap())
        .spawn()
        .unwrap();
    let s = Station { child, port, root };
    wait_healthy(&s);
    assert_eq!(
        get_as(s.port, "/api/v1/station", Some(STATUS_TOKEN)).map(|r| r.0),
        Some(401)
    );
    let stderr = std::fs::read_to_string(&log).unwrap();
    assert!(
        stderr.contains(
            "OCEANMAIL_LAB_AUTH_FILE is set but OCEANMAIL_LAB_MODE is not 1; ignoring it"
        ),
        "{stderr}"
    );
}

/// A lab-mode value other than `1` is a startup error, not a guess.
#[test]
fn unknown_lab_mode_value_fails_startup() {
    let root = std::env::temp_dir().join(format!("oceanmail-badlab-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", "127.0.0.1:0")
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", "/bin/true")
        .env("OCEANMAIL_LAB_MODE", "true")
        .env("OCEANMAIL_LAB_AUTH_FILE", write_lab_auth(&root))
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_LAN_TLS_BIND")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(!status.success());
}

/// Without any configured credential the routes fail closed.
#[test]
fn loopback_diagnostic_routes_fail_closed_without_configured_credentials() {
    let root = std::env::temp_dir().join(format!("oceanmail-noauth-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{port}"))
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", "/bin/true")
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .env_remove("OCEANMAIL_LAN_TLS_BIND")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let s = Station { child, port, root };
    wait_healthy(&s);
    for path in [
        "/api/v1/station",
        "/api/v1/queues/outbound",
        "/api/v1/queues/outbound/history",
        "/api/v1/queues/outbound/observer",
        "/api/v1/security/storage",
        "/api/v1/status/summary",
    ] {
        for token in [None, Some(STATUS_TOKEN)] {
            assert_eq!(
                get_as(s.port, path, token).map(|r| r.0),
                Some(401),
                "{path}"
            );
        }
    }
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

/// Station #174: a Postfix that never answers makes the observer stale,
/// past three poll intervals with no successful poll.
#[test]
fn failing_observer_reports_stale() {
    let s = spawn(
        "echo 'postqueue: fatal: Queue report unavailable' >&2; exit 1",
        &[("OCEANMAIL_QUEUE_POLL_SECONDS", "1")],
    );
    wait_healthy(&s);
    // A fresh start is not stale: the unit test covers it, since a slow
    // start-up can take past three 1 s intervals here.
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let (_, v) = get(s.port, "/api/v1/queues/outbound/observer").unwrap();
        if v["stale"] == true {
            assert!(v["consecutive_failures"].as_u64().unwrap() > 0, "{v}");
            assert!(v["last_success_age_seconds"].is_null(), "{v}");
            assert!(v["last_success_at_unix"].is_null(), "{v}");
            assert!(v.get("started_at_unix").is_none(), "{v}");
            assert!(
                v["last_error"].as_str().unwrap().contains("unavailable"),
                "{v}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "observer never went stale: {v}");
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

/// Raw GET on the loopback listener with extra request headers.
fn get_raw(port: u16, path: &str, extra_headers: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{extra_headers}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    raw
}

/// Station web UI preview (M0): the page and its assets are served on the
/// loopback listener without a credential, carry no Station data, and sit
/// behind the same Host/Origin guard as the API (station #11).
#[test]
fn web_ui_is_served_on_loopback_without_station_data() {
    let s = spawn("exit 0", &[]);
    wait_healthy(&s);
    let (_, health) = get_as(s.port, "/api/v1/health", None).unwrap();
    let station_id = health["station_id"].as_str().unwrap().to_string();
    for (path, ty) in [
        ("/", "text/html"),
        ("/ui/app.js", "text/javascript"),
        ("/ui/style.css", "text/css"),
        // Station #784: "Pair device" on the Station's own display.
        ("/pair-device", "text/html"),
        ("/pair-device/codes.js", "text/javascript"),
        ("/pair-device/display.js", "text/javascript"),
        ("/pair-device/style.css", "text/css"),
    ] {
        let raw = get_raw(s.port, path, "");
        let lower = raw.to_ascii_lowercase();
        assert!(raw.starts_with("HTTP/1.1 200"), "{path}: {raw}");
        assert!(lower.contains(&format!("content-type: {ty}")), "{path}");
        assert!(
            lower.contains("content-security-policy: default-src 'none'"),
            "{path}"
        );
        assert!(lower.contains("cache-control: no-store"), "{path}");
        assert!(!raw.contains(&station_id), "{path} leaks the station id");
    }
    // SW-01: the crew pairing screen is TLS-only; plain HTTP never serves it.
    // Nor the administrator's approval page (station #784).
    for path in ["/pair", "/pair/app.js", "/pair/style.css", "/pair/admin"] {
        let raw = get_raw(s.port, path, "");
        assert!(raw.starts_with("HTTP/1.1 404"), "{path} on loopback: {raw}");
    }
    // The guard still refuses a browser on another site or a rebound Host.
    let cross = get_raw(s.port, "/", "Origin: http://evil.example\r\n");
    assert!(cross.starts_with("HTTP/1.1 403"), "{cross}");
    let mut stream = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: station.example\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut rebound = String::new();
    stream.read_to_string(&mut rebound).unwrap();
    assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");
    // Data routes are unchanged: still 401 without a credential. That
    // includes /api/v1/link, the Radio view's only source (station #323):
    // the view adds no route and no way around the credential.
    for route in ["/api/v1/station", "/api/v1/link"] {
        assert_eq!(
            get_as(s.port, route, None).map(|r| r.0),
            Some(401),
            "{route}"
        );
    }
    // The Radio view reads /api/v1/link with station_status_read only, and
    // every field it shows is there; unconfigured is said, not guessed.
    assert_eq!(
        get_as(s.port, "/api/v1/link", Some(OTHER_TOKEN)).map(|r| r.0),
        Some(403)
    );
    let (code, link) = get_as(s.port, "/api/v1/link", Some(STATUS_TOKEN)).unwrap();
    assert_eq!(code, 200);
    let radio = &link["radio"];
    assert_eq!(radio["observer"], "not_configured");
    for field in [
        "rigctld_address",
        "poll_interval_seconds",
        "last_attempt_at_unix",
        "last_success_at_unix",
        "consecutive_failures",
        "last_error",
        "last_snapshot",
        "note",
    ] {
        assert!(radio.get(field).is_some(), "radio.{field} missing: {radio}");
    }
    assert!(
        link["not_available"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g.as_str().unwrap().starts_with("mercury_modem_state")),
        "{link}"
    ); // Station #878: the radio service has not run with this database, so
       // the lock is not known: null, never a guessed "open".
    assert_eq!(link["relay_lock"], serde_json::Value::Null, "{link}");
    assert!(link.get("relay_lock_error").is_none(), "{link}");
}
