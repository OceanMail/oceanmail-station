//! Real-process loopback acceptance for ADR-013 device pairing and tokens.
//! INTEGRATION evidence only: loopback HTTP, no TLS listener yet, no LAN.
use ed25519_dalek::{Signer, SigningKey};
use oceanmail_station::devices::token_message;
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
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

fn db(root: &Path) -> PathBuf {
    root.join("station.db")
}

fn start() -> Station {
    start_env(&[])
}

fn start_env(extra: &[(&str, String)]) -> Station {
    // The port is picked by binding :0 and dropping the listener, so under a
    // full parallel run another test's Station can take it first. Our child
    // then fails to bind while the health check gets 200 from the other
    // Station, and the test talks to the wrong database (station #434). Only
    // a Station whose station_id matches our own database counts; otherwise
    // try again on a new port.
    for _ in 0..5 {
        if let Some(station) = try_start(extra) {
            return station;
        }
    }
    panic!("Station did not start");
}

fn try_start(extra: &[(&str, String)]) -> Option<Station> {
    let root = std::env::temp_dir().join(format!("oceanmail-pairing-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let postqueue = root.join("postqueue");
    std::fs::write(&postqueue, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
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
        .env("OCEANMAIL_STATE_DB", db(&root))
        .env("OCEANMAIL_POSTQUEUE", &postqueue)
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_LAB_MODE")
        .env_remove("OCEANMAIL_RIGCTLD_ADDR")
        .env_remove("OCEANMAIL_IMAP_VERIFY_ADDR")
        .envs(extra.iter().map(|(k, v)| (*k, v.as_str())))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut station = Station { child, port, root };
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if !matches!(station.child.try_wait(), Ok(None)) {
            return None; // exited, most likely the port was taken
        }
        if let Some((200, health)) = request(&station, "GET", "/api/v1/health", None, None) {
            let ours = own_station_id(&station.root);
            if ours.is_some() && health["station_id"].as_str() == ours.as_deref() {
                return Some(station);
            }
            if ours.is_some() {
                return None; // another Station answers on this port
            }
        }
        sleep(Duration::from_millis(25));
    }
    panic!("Station did not start");
}

/// The station_id our child wrote to its own database, once it has.
fn own_station_id(root: &Path) -> Option<String> {
    let path = db(root);
    if !path.exists() {
        return None;
    }
    let conn =
        rusqlite::Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .ok()?;
    conn.query_row(
        "SELECT value FROM station_metadata WHERE key = 'station_id'",
        [],
        |row| row.get(0),
    )
    .ok()
}

fn request(
    station: &Station,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Option<(u16, Value)> {
    request_pin(station, method, path, token, None, body)
}

/// `request` with an administrator PIN (station #876).
fn request_pin(
    station: &Station,
    method: &str,
    path: &str,
    token: Option<&str>,
    pin: Option<&str>,
    body: Option<Value>,
) -> Option<(u16, Value)> {
    let mut stream = TcpStream::connect(("127.0.0.1", station.port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let pin = pin
        .map(|p| format!("X-OceanMail-Admin-PIN: {p}\r\n"))
        .unwrap_or_default();
    let content = if body.is_empty() {
        String::new()
    } else {
        "Content-Type: application/json\r\n".into()
    };
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}{pin}{content}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let status = raw.split(' ').nth(1)?.parse().ok()?;
    let json = raw
        .split("\r\n\r\n")
        .nth(1)
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    Some((status, json))
}

fn console(station: &Station, args: &[&str]) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args(args)
        .arg("--state-db")
        .arg(db(&station.root))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

/// Approve a waiting device from the console with exactly these permissions
/// (station #769: a code carries none).
fn approve(station: &Station, device_id: &str, permissions: &[&str]) {
    let mut args = vec!["approve", "--device-id", device_id];
    for permission in permissions {
        args.extend(["--permission", permission]);
    }
    assert_eq!(console(station, &args)["approved"], true);
}

fn pair(station: &Station, code: &str, key: &SigningKey, label: &str) -> (u16, Value) {
    let public = key
        .verifying_key()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    request(
        station,
        "POST",
        "/api/v1/devices/pair/browser",
        None,
        Some(json!({"code": code, "public_key": public, "label": label})),
    )
    .unwrap()
}

fn login(station: &Station, device_id: &str, key: &SigningKey, station_id: &str) -> Option<String> {
    let (status, ch) = request(
        station,
        "POST",
        &format!("/api/v1/devices/{device_id}/challenge"),
        None,
        None,
    )?;
    if status != 200 {
        return None;
    }
    let hexch = ch["challenge"].as_str()?;
    let mut challenge = [0u8; 32];
    for (i, b) in challenge.iter_mut().enumerate() {
        *b = u8::from_str_radix(&hexch[i * 2..i * 2 + 2], 16).ok()?;
    }
    let sig = key.sign(&token_message(station_id, device_id, &challenge));
    let sig_hex = sig
        .to_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    let (status, tok) = request(
        station,
        "POST",
        &format!("/api/v1/devices/{device_id}/token"),
        None,
        Some(json!({"challenge": hexch, "signature": sig_hex})),
    )?;
    (status == 200).then(|| tok["access_token"].as_str().unwrap().to_string())
}

/// Station #769: "Pair device" on the Station's own display (the loopback
/// listener, no sign-in) makes a code, shows the device's name beside it once
/// it pairs, and can cancel a code. The waiting device can withdraw itself.
#[test]
fn the_station_display_makes_codes_without_sign_in() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let make = || {
        let (status, code) = request(
            &s,
            "POST",
            "/api/v1/devices/pairings",
            None,
            Some(json!({})),
        )
        .unwrap();
        assert_eq!(status, 201, "{code}");
        code
    };
    let (first, second) = (make(), make());
    let status_of = |code: &Value| {
        let path = format!(
            "/api/v1/devices/pairings/{}",
            code["pairing_id"].as_str().unwrap()
        );
        request(&s, "GET", &path, None, None).unwrap()
    };
    assert_eq!(status_of(&first).1["state"], "waiting_for_device");
    // A code names no permissions, and a request that names some is refused.
    let (status, _) = request(
        &s,
        "POST",
        "/api/v1/devices/pairings",
        None,
        Some(json!({"permissions": ["station_admin"]})),
    )
    .unwrap();
    assert_eq!(status, 422);

    let key = SigningKey::from_bytes(&[40; 32]);
    let (status, dev) = pair(&s, first["code"].as_str().unwrap(), &key, "Bosun phone");
    assert_eq!(status, 201, "{dev}");
    let (status, shown) = status_of(&first);
    assert_eq!(status, 200);
    assert_eq!(shown["state"], "paired");
    assert_eq!(shown["device_label"], "Bosun phone");
    let listed = console(&s, &["list"]);
    assert_eq!(listed[0]["pairing"]["code_created_by"], "station-display");

    // Cancel the second code: it pairs nothing.
    let path = format!(
        "/api/v1/devices/pairings/{}",
        second["pairing_id"].as_str().unwrap()
    );
    assert_eq!(request(&s, "DELETE", &path, None, None).unwrap().0, 200);
    assert_eq!(request(&s, "DELETE", &path, None, None).unwrap().0, 404);
    assert_eq!(status_of(&second).1["state"], "cancelled");
    let (status, _) = pair(
        &s,
        second["code"].as_str().unwrap(),
        &SigningKey::from_bytes(&[41; 32]),
        "x",
    );
    assert_eq!(status, 403);

    // The waiting device withdraws: its pairing is gone.
    let id = dev["device_id"].as_str().unwrap().to_string();
    let token = login(&s, &id, &key, &station_id).unwrap();
    let (status, _) = request(&s, "DELETE", "/api/v1/pairing/request", Some(&token), None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(
        request(&s, "GET", "/api/v1/pairing/request", Some(&token), None)
            .unwrap()
            .0,
        401
    );
    assert!(console(&s, &["list"]).as_array().unwrap().is_empty());
    assert!(login(&s, &id, &key, &station_id).is_none());
}

#[test]
fn console_bootstrap_admin_pairs_crew_device_and_revocation_is_immediate() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Console bootstraps the first admin device.
    let code = console(&s, &["start"]);
    let admin_key = SigningKey::from_bytes(&[1; 32]);
    let (status, admin) = pair(
        &s,
        code["code"].as_str().unwrap(),
        &admin_key,
        "Skipper laptop",
    );
    assert_eq!(status, 201);
    let admin_id = admin["device_id"].as_str().unwrap().to_string();
    approve(&s, &admin_id, &["station_admin"]);
    // Code is single use.
    assert_eq!(
        pair(
            &s,
            code["code"].as_str().unwrap(),
            &SigningKey::from_bytes(&[7; 32]),
            "x"
        )
        .0,
        403
    );
    let admin_token = login(&s, &admin_id, &admin_key, &station_id).unwrap();

    // Station #141: a real HTTP pairing records where it came from, and the
    // console list shows the same key fingerprint.
    let detail: String = rusqlite::Connection::open(db(&s.root))
        .unwrap()
        .query_row(
            "SELECT detail FROM device_events \
             WHERE event_type = 'device_paired' AND device_id = ?1",
            [&admin_id],
            |row| row.get(0),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["source"], "loopback");
    assert_eq!(detail["peer"], "127.0.0.1");
    assert_eq!(detail["code_created_by"], "station-console");
    let listed = console(&s, &["list"]);
    assert_eq!(listed[0]["device_id"], admin_id.as_str());
    assert_eq!(listed[0]["key_fingerprint"], detail["key_fingerprint"]);
    assert_eq!(
        listed[0]["key_fingerprint"].as_str().unwrap().len(),
        64 + 15
    );

    // Admin creates a code for a crew phone; a code carries no permissions.
    let (status, crew_code) = request(
        &s,
        "POST",
        "/api/v1/devices/pairings",
        Some(&admin_token),
        Some(json!({})),
    )
    .unwrap();
    assert_eq!(status, 201);
    let crew_key = SigningKey::from_bytes(&[2; 32]);
    let (status, crew) = pair(
        &s,
        crew_code["code"].as_str().unwrap(),
        &crew_key,
        "Crew phone",
    );
    assert_eq!(status, 201);
    assert_eq!(crew["permissions"], json!([]));
    assert_eq!(crew["state"], "waiting_for_approval");
    let crew_id = crew["device_id"].as_str().unwrap().to_string();
    let crew_token = login(&s, &crew_id, &crew_key, &station_id).unwrap();

    // Wrong key cannot log in as the crew device.
    assert!(login(&s, &crew_id, &SigningKey::from_bytes(&[3; 32]), &station_id).is_none());

    // Station #769: while it waits, every route but its own request refuses
    // it, the admin routes and the code route included.
    for (method, path) in [
        ("GET", "/api/v1/link"),
        ("GET", "/api/v1/devices"),
        ("POST", "/api/v1/devices/pairings"),
        ("GET", "/api/v1/devices/waiting"),
    ] {
        let body = (method == "POST").then(|| json!({}));
        assert_eq!(
            request(&s, method, path, Some(&crew_token), body)
                .unwrap()
                .0,
            401,
            "{method} {path}"
        );
    }
    // It asks for status read, and can change its request.
    let (status, own) = request(
        &s,
        "GET",
        "/api/v1/pairing/request",
        Some(&crew_token),
        None,
    )
    .unwrap();
    assert_eq!(status, 200, "{own}");
    assert_eq!(own["state"], "waiting_for_approval");
    assert_eq!(own["requested_permissions"], json!([]));
    for asked in [json!(["station_admin"]), json!(["station_status_read"])] {
        let (status, own) = request(
            &s,
            "PUT",
            "/api/v1/pairing/request",
            Some(&crew_token),
            Some(json!({ "permissions": asked })),
        )
        .unwrap();
        assert_eq!(status, 200, "{own}");
        assert_eq!(own["requested_permissions"], asked);
    }
    // Its own request grants nothing: the PUT above did not let it in.
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&crew_token), None)
            .unwrap()
            .0,
        401
    );

    // The admin sees it waiting, with its name and request, and approves it
    // with status read only: effective on the next request.
    let (status, waiting) = request(
        &s,
        "GET",
        "/api/v1/devices/waiting",
        Some(&admin_token),
        None,
    )
    .unwrap();
    assert_eq!(status, 200);
    let waiting = waiting["devices"].as_array().unwrap();
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0]["device_id"], crew_id.as_str());
    assert_eq!(waiting[0]["label"], "Crew phone");
    assert_eq!(
        waiting[0]["requested_permissions"],
        json!(["station_status_read"])
    );
    let (status, _) = request(
        &s,
        "POST",
        &format!("/api/v1/devices/{crew_id}/approve"),
        Some(&admin_token),
        Some(json!({"permissions": ["station_status_read"]})),
    )
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&crew_token), None)
            .unwrap()
            .0,
        200
    );
    // Approved: its waiting routes and the admin routes refuse it now.
    assert_eq!(
        request(
            &s,
            "GET",
            "/api/v1/pairing/request",
            Some(&crew_token),
            None
        )
        .unwrap()
        .0,
        401
    );
    assert_eq!(
        request(&s, "GET", "/api/v1/devices", Some(&crew_token), None)
            .unwrap()
            .0,
        403
    );

    // Listing shows public material only.
    let (status, list) = request(&s, "GET", "/api/v1/devices", Some(&admin_token), None).unwrap();
    assert_eq!(status, 200);
    assert_eq!(list["devices"].as_array().unwrap().len(), 2);
    assert!(!list.to_string().contains(&crew_token));

    // Console revocation (database only) takes effect without restart.
    console(&s, &["revoke", "--device-id", &crew_id]);
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&crew_token), None)
            .unwrap()
            .0,
        401
    );
    assert!(login(&s, &crew_id, &crew_key, &station_id).is_none());

    // Garbage tokens and unauthenticated admin calls fail closed.
    assert_eq!(
        request(&s, "GET", "/api/v1/devices", None, None).unwrap().0,
        401
    );
    assert_eq!(
        request(&s, "GET", "/api/v1/devices", Some(&"0".repeat(64)), None)
            .unwrap()
            .0,
        401
    );

    // No access token or signature lands in Station SQLite.
    let sqlite = std::fs::read(db(&s.root)).unwrap();
    let wal = std::fs::read(s.root.join("station.db-wal")).unwrap_or_default();
    for blob in [sqlite, wal] {
        let text = String::from_utf8_lossy(&blob);
        assert!(!text.contains(&admin_token) && !text.contains(&crew_token));
    }
}

#[test]
fn tokens_do_not_survive_restart() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let code = console(&s, &["start"]);
    let key = SigningKey::from_bytes(&[5; 32]);
    let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, "Nav tablet");
    assert_eq!(status, 201, "{dev}");
    let id = dev["device_id"].as_str().unwrap().to_string();
    approve(&s, &id, &["station_status_read"]);
    let token = login(&s, &id, &key, &station_id).unwrap();
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&token), None)
            .unwrap()
            .0,
        200
    );

    // Restart on the same state database: device remains paired, token gone.
    let mut s = s;
    let _ = s.child.kill();
    let _ = s.child.wait();
    let child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{}", s.port))
        .env("OCEANMAIL_STATE_DB", db(&s.root))
        .env("OCEANMAIL_POSTQUEUE", s.root.join("postqueue"))
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_LAB_MODE")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    s.child = child;
    let deadline = Instant::now() + Duration::from_secs(10);
    while request(&s, "GET", "/api/v1/health", None, None).is_none() && Instant::now() < deadline {
        sleep(Duration::from_millis(25));
    }
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&token), None)
            .unwrap()
            .0,
        401
    );
    let fresh = login(&s, &id, &key, &station_id).unwrap();
    assert_eq!(
        request(&s, "GET", "/api/v1/link", Some(&fresh), None)
            .unwrap()
            .0,
        200
    );
}

/// Grouped SHA-256 of a key, computed here rather than by the Station, so
/// the test checks the format and not just agreement with itself.
fn expected_fingerprint(key: &SigningKey) -> String {
    use sha2::Digest;
    let digest: String = sha2::Sha256::digest(key.verifying_key().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    digest
        .as_bytes()
        .chunks(4)
        .map(|g| std::str::from_utf8(g).unwrap())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn admin_device_list_shows_key_fingerprint_and_pairing_source() {
    // Station #192: an admin on a paired device can confirm the right device
    // paired, through `GET /api/v1/devices`.
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let code = console(&s, &["start"]);
    let admin_key = SigningKey::from_bytes(&[11; 32]);
    let (status, admin) = pair(&s, code["code"].as_str().unwrap(), &admin_key, "Admin");
    assert_eq!(status, 201);
    let admin_id = admin["device_id"].as_str().unwrap().to_string();
    approve(&s, &admin_id, &["station_admin"]);
    let admin_token = login(&s, &admin_id, &admin_key, &station_id).unwrap();

    // The crew code comes from the admin API, so the record names the admin.
    let (status, crew_code) = request(
        &s,
        "POST",
        "/api/v1/devices/pairings",
        Some(&admin_token),
        Some(json!({})),
    )
    .unwrap();
    assert_eq!(status, 201);
    let crew_key = SigningKey::from_bytes(&[12; 32]);
    let (status, crew) = pair(&s, crew_code["code"].as_str().unwrap(), &crew_key, "Crew");
    assert_eq!(status, 201);
    let crew_id = crew["device_id"].as_str().unwrap().to_string();

    let (status, list) = request(&s, "GET", "/api/v1/devices", Some(&admin_token), None).unwrap();
    assert_eq!(status, 200);
    let devices = list["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 2);
    let find = |id: &str| devices.iter().find(|d| d["device_id"] == id).unwrap();
    let (admin_row, crew_row) = (find(&admin_id), find(&crew_id));
    assert_eq!(
        admin_row["key_fingerprint"],
        expected_fingerprint(&admin_key)
    );
    assert_eq!(crew_row["key_fingerprint"], expected_fingerprint(&crew_key));
    assert_eq!(
        admin_row["pairing"],
        json!({"source": "loopback", "peer": "127.0.0.1", "code_created_by": "station-console"})
    );
    assert_eq!(
        crew_row["pairing"],
        json!({
            "source": "loopback",
            "peer": "127.0.0.1",
            "code_created_by": format!("device_key_token:device:{admin_id}@{admin_id}"),
        })
    );

    // The console list carries the same fields.
    let console_list = console(&s, &["list"]);
    for row in console_list.as_array().unwrap() {
        let api_row = find(row["device_id"].as_str().unwrap());
        assert_eq!(row["key_fingerprint"], api_row["key_fingerprint"]);
        assert_eq!(row["pairing"], api_row["pairing"]);
    }
}

#[test]
fn admin_device_list_keeps_devices_paired_before_141_and_with_bad_permissions() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let code = console(&s, &["start"]);
    let admin_key = SigningKey::from_bytes(&[13; 32]);
    let (status, admin) = pair(&s, code["code"].as_str().unwrap(), &admin_key, "Admin");
    assert_eq!(status, 201, "{admin}");
    let admin_id = admin["device_id"].as_str().unwrap().to_string();
    approve(&s, &admin_id, &["station_admin"]);
    let admin_token = login(&s, &admin_id, &admin_key, &station_id).unwrap();

    // A device row from before #141 (no recorded source) whose permissions
    // no longer parse.
    let old_key = SigningKey::from_bytes(&[14; 32]);
    let old_hex: String = old_key
        .verifying_key()
        .as_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    rusqlite::Connection::open(db(&s.root))
        .unwrap()
        .execute(
            "INSERT INTO paired_devices(device_id, public_key_hex, label, permissions_json, \
             pairing_id, paired_at_unix) VALUES ('old-device', ?1, 'Old', '{', 'p', 1)",
            [&old_hex],
        )
        .unwrap();

    let (status, list) = request(&s, "GET", "/api/v1/devices", Some(&admin_token), None).unwrap();
    assert_eq!(status, 200);
    let old = list["devices"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["device_id"] == "old-device")
        .expect("device with unparseable permissions is listed");
    assert_eq!(old["permissions"], Value::Null);
    assert_eq!(old["pairing"], Value::Null);
    assert_eq!(old["key_fingerprint"], expected_fingerprint(&old_key));
    // Listed, but it still cannot get a token (fails closed).
    assert!(login(&s, "old-device", &old_key, &station_id).is_none());
}

/// Minimal IMAP server for one account: LOGIN with synchronizing literals.
fn fake_imap(user: &'static str, pass: &'static str) -> u16 {
    use std::io::{BufRead, BufReader};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut write) = stream else { return };
            let mut reader = BufReader::new(write.try_clone().unwrap());
            let literal = |line: &str| -> usize {
                line.trim_end()
                    .trim_end_matches('}')
                    .rsplit('{')
                    .next()
                    .unwrap()
                    .parse()
                    .unwrap()
            };
            let _ = write.write_all(b"* OK ready\r\n");
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                continue;
            }
            let _ = write.write_all(b"+ go\r\n");
            let mut got_user = vec![0u8; literal(&line)];
            reader.read_exact(&mut got_user).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let _ = write.write_all(b"+ go\r\n");
            let mut got_pass = vec![0u8; literal(&line)];
            reader.read_exact(&mut got_pass).unwrap();
            line.clear();
            reader.read_line(&mut line).unwrap();
            let ok = got_user == user.as_bytes() && got_pass == pass.as_bytes();
            let _ = write.write_all(if ok {
                b"a1 OK Logged in\r\n".as_slice()
            } else {
                b"a1 NO [AUTHENTICATIONFAILED] no\r\n".as_slice()
            });
        }
    });
    port
}

#[test]
fn account_grant_needs_the_account_holders_own_mail_credential() {
    let imap = fake_imap("alice", "s3cret pass");
    let s = start_env(&[("OCEANMAIL_IMAP_VERIFY_ADDR", format!("127.0.0.1:{imap}"))]);
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    // A crew device with no Station permissions at all.
    let code = console(&s, &["start"]);
    let key = SigningKey::from_bytes(&[3; 32]);
    let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, "Alice phone");
    assert_eq!(status, 201);
    let device_id = dev["device_id"].as_str().unwrap().to_string();
    approve(&s, &device_id, &[]);
    let token = login(&s, &device_id, &key, &station_id).unwrap();
    let account_ctx = |token: &str| {
        request(
            &s,
            "GET",
            "/api/v1/accounts/alice/auth/context",
            Some(token),
            None,
        )
        .unwrap()
        .0
    };
    assert_eq!(account_ctx(&token), 403, "no grant before the credential");

    let add = |token: Option<&str>, password: &str| {
        request(
            &s,
            "POST",
            "/api/v1/devices/self/accounts",
            token,
            Some(json!({"account": "alice", "password": password})),
        )
        .unwrap()
    };
    assert_eq!(add(None, "s3cret pass").0, 401);
    assert_eq!(add(Some(&token), "wrong").0, 403);
    let (status, grant) = add(Some(&token), "s3cret pass");
    assert_eq!(status, 201, "{grant}");
    assert_eq!(
        grant["permissions"],
        json!([
            "context_read",
            "retrieval_plan_read",
            "retrieval_plan_write",
            "sent_evidence_read"
        ])
    );
    // Effective on the next request, with the same token.
    assert_eq!(account_ctx(&token), 200);
    let (status, own) = request(
        &s,
        "GET",
        "/api/v1/devices/self/accounts",
        Some(&token),
        None,
    )
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(own["account_grants"][0]["account_id"], "alice");

    // The device can drop its own grant.
    let (status, _) = request(
        &s,
        "DELETE",
        "/api/v1/devices/self/accounts/alice",
        Some(&token),
        None,
    )
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(account_ctx(&token), 403);

    // Repeated wrong passwords lock this device out for the window.
    for _ in 0..oceanmail_station::account_grants::ACCOUNT_FAILURE_LIMIT - 1 {
        assert_eq!(add(Some(&token), "wrong").0, 403);
    }
    assert_eq!(add(Some(&token), "s3cret pass").0, 429);

    // Credential is never stored.
    let raw = std::fs::read(db(&s.root)).unwrap();
    assert!(!raw.windows(11).any(|w| w == b"s3cret pass"));
}

#[test]
fn revoking_a_device_deletes_its_account_grants() {
    let imap = fake_imap("alice", "pw");
    let s = start_env(&[("OCEANMAIL_IMAP_VERIFY_ADDR", format!("127.0.0.1:{imap}"))]);
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let code = console(&s, &["start"]);
    let key = SigningKey::from_bytes(&[4; 32]);
    let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, "Alice tablet");
    assert_eq!(status, 201);
    let device_id = dev["device_id"].as_str().unwrap().to_string();
    approve(&s, &device_id, &[]);
    let token = login(&s, &device_id, &key, &station_id).unwrap();
    let (status, _) = request(
        &s,
        "POST",
        "/api/v1/devices/self/accounts",
        Some(&token),
        Some(json!({"account": "alice", "password": "pw"})),
    )
    .unwrap();
    assert_eq!(status, 201);
    let grants = |root: &Path| {
        rusqlite::Connection::open(db(root))
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM device_account_grants WHERE device_id = ?1",
                [&device_id],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(grants(&s.root), 1);
    console(&s, &["revoke", "--device-id", &device_id]);
    assert_eq!(
        grants(&s.root),
        0,
        "revocation must drop the device's grants"
    );
}

#[test]
fn account_grants_are_unavailable_without_a_mail_store() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let code = console(&s, &["start"]);
    let key = SigningKey::from_bytes(&[4; 32]);
    let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, "phone");
    assert_eq!(status, 201, "{dev}");
    let device_id = dev["device_id"].as_str().unwrap().to_string();
    approve(&s, &device_id, &[]);
    let token = login(&s, &device_id, &key, &station_id).unwrap();
    let (status, body) = request(
        &s,
        "POST",
        "/api/v1/devices/self/accounts",
        Some(&token),
        Some(json!({"account": "alice", "password": "x"})),
    )
    .unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["error"], "account_verification_not_configured");
}

#[test]
fn account_holder_lists_and_removes_any_device_granted_to_their_account() {
    let imap = fake_imap("alice", "pw");
    let s = start_env(&[("OCEANMAIL_IMAP_VERIFY_ADDR", format!("127.0.0.1:{imap}"))]);
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut devices = Vec::new();
    for (seed, label) in [(5u8, "Alice phone"), (6u8, "Alice tablet")] {
        let code = console(&s, &["start"]);
        let key = SigningKey::from_bytes(&[seed; 32]);
        let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, label);
        assert_eq!(status, 201);
        let id = dev["device_id"].as_str().unwrap().to_string();
        approve(&s, &id, &[]);
        let token = login(&s, &id, &key, &station_id).unwrap();
        let (status, _) = request(
            &s,
            "POST",
            "/api/v1/devices/self/accounts",
            Some(&token),
            Some(json!({"account": "alice", "password": "pw"})),
        )
        .unwrap();
        assert_eq!(status, 201);
        devices.push((id, token));
    }
    let (phone, phone_token) = &devices[0];
    let (tablet, tablet_token) = &devices[1];
    let ctx = |token: &str| {
        request(
            &s,
            "GET",
            "/api/v1/accounts/alice/auth/context",
            Some(token),
            None,
        )
        .unwrap()
        .0
    };
    assert_eq!(ctx(tablet_token), 200);

    let list = |password: &str| {
        request(
            &s,
            "POST",
            "/api/v1/devices/self/accounts/alice/grants",
            Some(phone_token),
            Some(json!({"password": password})),
        )
        .unwrap()
    };
    assert_eq!(list("wrong").0, 403, "needs the holder's own credential");
    let (status, body) = list("pw");
    assert_eq!(status, 200, "{body}");
    let listed: Vec<(&str, &str)> = body["devices"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| {
            (
                d["device_id"].as_str().unwrap(),
                d["label"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&(phone.as_str(), "Alice phone")));
    assert!(listed.contains(&(tablet.as_str(), "Alice tablet")));

    // From the phone, the holder removes the (lost) tablet's grant.
    let remove = |password: &str| {
        request(
            &s,
            "POST",
            &format!("/api/v1/devices/self/accounts/alice/grants/{tablet}/remove"),
            Some(phone_token),
            Some(json!({"password": password})),
        )
        .unwrap()
    };
    assert_eq!(remove("wrong").0, 403);
    assert_eq!(ctx(tablet_token), 200, "a refused removal changes nothing");
    let (status, body) = remove("pw");
    assert_eq!((status, body["removed"].as_bool()), (200, Some(true)));
    assert_eq!(
        ctx(tablet_token),
        403,
        "effective on the tablet's next request"
    );
    assert_eq!(ctx(phone_token), 200);
    // Without a token the routes are closed.
    let (status, _) = request(
        &s,
        "POST",
        "/api/v1/devices/self/accounts/alice/grants",
        None,
        Some(json!({"password": "pw"})),
    )
    .unwrap();
    assert_eq!(status, 401);
}

// Station #142: the console tool's own refusals and output, without a running
// Station. Each case gets its own directory and a clean environment.

struct ConsoleDir(PathBuf);

impl Drop for ConsoleDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A directory holding an empty SQLite file (a valid, empty database) that
/// this process owns.
fn console_dir() -> ConsoleDir {
    let root = std::env::temp_dir().join(format!(
        "oceanmail-pairing-console-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(db(&root), b"").unwrap();
    ConsoleDir(root)
}

fn run_console(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args(args)
        .env_remove("OCEANMAIL_STATE_DB")
        .env_remove("OCEANMAIL_TLS_DIR")
        .output()
        .unwrap()
}

fn assert_refused(output: &std::process::Output, expected: &str) {
    assert!(!output.status.success(), "unexpectedly succeeded");
    assert!(output.stdout.is_empty(), "printed {:?}", output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains(expected), "stderr: {stderr}");
}

fn pairing_code_rows(db_path: &Path) -> i64 {
    // The tool creates its tables on first open; a refusal before that
    // leaves none, which counts as zero codes.
    rusqlite::Connection::open(db_path)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM device_pairing_codes", [], |row| {
            row.get(0)
        })
        .unwrap_or(0)
}

fn hexs(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[test]
fn console_refuses_a_missing_database_and_does_not_create_one() {
    let dir = console_dir();
    let missing = dir.0.join("absent.db");
    let missing_str = missing.to_str().unwrap();
    for args in [
        vec!["start", "--state-db", missing_str],
        vec!["list", "--state-db", missing_str],
        vec!["revoke", "--device-id", "d", "--state-db", missing_str],
    ] {
        assert_refused(&run_console(&args), "no Station state database at");
        assert!(!missing.exists(), "{args:?} created the database");
    }
}

#[cfg(unix)]
#[test]
fn console_refuses_a_database_owned_by_another_user() {
    use std::os::unix::fs::MetadataExt;
    let dir = console_dir();
    // SAFETY: geteuid has no arguments or preconditions.
    let euid = unsafe { libc::geteuid() };
    // As root, hand the database to `nobody`; otherwise use a root-owned file,
    // which the tool must refuse before opening it.
    let foreign = if euid == 0 {
        let path = db(&dir.0);
        std::os::unix::fs::chown(&path, Some(65534), None).unwrap();
        path
    } else {
        PathBuf::from("/etc/passwd")
    };
    let owner = std::fs::metadata(&foreign).unwrap().uid();
    assert_ne!(owner, euid);
    let before = std::fs::read(&foreign).unwrap();
    let output = run_console(&["start", "--state-db", foreign.to_str().unwrap()]);
    assert_refused(&output, &format!("is owned by uid {owner}"));
    assert_eq!(std::fs::read(&foreign).unwrap(), before, "file was changed");
    assert!(!dir.0.join("station.db-wal").exists());
}

#[test]
fn console_refuses_an_unknown_permission_without_minting_a_code() {
    let dir = console_dir();
    let state_db = db(&dir.0);
    let state_db = state_db.to_str().unwrap();
    for permission in ["captain", "StationAdmin", "station-admin", ""] {
        let output = run_console(&["start", "--permission", permission, "--state-db", state_db]);
        assert_refused(&output, "usage: oceanmail-device-pairing");
    }
    // A known permission next to an unknown one is still refused.
    let output = run_console(&[
        "start",
        "--permission",
        "station_admin",
        "--permission",
        "root",
        "--state-db",
        state_db,
    ]);
    assert_refused(&output, "usage: oceanmail-device-pairing");
    // A flag without a value is refused too.
    assert_refused(
        &run_console(&["start", "--state-db", state_db, "--permission"]),
        "usage: oceanmail-device-pairing",
    );
    assert_eq!(pairing_code_rows(&db(&dir.0)), 0);
}

#[test]
fn console_refuses_revoke_without_a_device_id() {
    let dir = console_dir();
    let state_db = db(&dir.0);
    let state_db = state_db.to_str().unwrap();
    for args in [
        vec!["revoke", "--state-db", state_db],
        vec!["revoke", "--state-db", state_db, "--device-id"],
        vec![
            "revoke",
            "--permission",
            "station_admin",
            "--device-id",
            "d",
            "--state-db",
            state_db,
        ],
    ] {
        assert_refused(&run_console(&args), "usage: oceanmail-device-pairing");
    }
}

#[test]
fn console_start_prints_a_code_and_the_ca_fingerprint() {
    use sha2::Digest;
    let dir = console_dir();
    let state_db = db(&dir.0);
    // Any PEM works: the tool fingerprints the DER bytes it holds.
    let ca_der = b"station #142 test CA".to_vec();
    std::fs::create_dir_all(dir.0.join("tls")).unwrap();
    std::fs::write(
        dir.0.join("tls/ca.pem"),
        pem::encode(&pem::Pem::new("CERTIFICATE", ca_der.clone())),
    )
    .unwrap();

    let output = run_console(&["start", "--state-db", state_db.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let code: Value = serde_json::from_slice(&output.stdout).unwrap();
    let shown = code["code"].as_str().unwrap();
    let normalized = oceanmail_station::devices::normalize_code(shown).expect("valid code");
    assert_eq!(shown.len(), normalized.len() + 1, "shown as XXXXX-XXXXX");
    assert!(
        code.get("permissions").is_none(),
        "a code carries no permissions"
    );
    assert!(code["expires_at_unix"].as_i64().unwrap() > 0);
    assert_eq!(code["ca_sha256"], hexs(&sha2::Sha256::digest(&ca_der)));

    // Only the code's SPAKE2 scalar is stored (station #782), by this console.
    let (stored_w, created_by): (String, String) = rusqlite::Connection::open(&state_db)
        .unwrap()
        .query_row(
            "SELECT code_w, created_by FROM device_pairing_codes WHERE pairing_id = ?1",
            [code["pairing_id"].as_str().unwrap()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    use oceanmail_station::pairing_pake as pake;
    assert_eq!(
        stored_w,
        hexs(&pake::scalar_be(&pake::code_scalar(&normalized)))
    );
    assert_eq!(created_by, "station-console");
    assert!(!std::fs::read(&state_db)
        .unwrap()
        .windows(normalized.len())
        .any(|w| w == normalized.as_bytes()));

    // --tls-dir overrides the default; no CA there means no fingerprint.
    let empty_tls = dir.0.join("no-tls");
    std::fs::create_dir_all(&empty_tls).unwrap();
    let output = run_console(&[
        "start",
        "--state-db",
        state_db.to_str().unwrap(),
        "--tls-dir",
        empty_tls.to_str().unwrap(),
    ]);
    assert!(output.status.success());
    let code: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(code["ca_sha256"], Value::Null);
}

/// #316: a device that links an account the default way can use the
/// approve-before-transit API; one that asked for less is still refused.
#[test]
fn default_account_grant_reaches_the_approval_api() {
    let imap = fake_imap("alice", "pw");
    let s = start_env(&[("OCEANMAIL_IMAP_VERIFY_ADDR", format!("127.0.0.1:{imap}"))]);
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let device = |seed: u8, permissions: Option<Value>| {
        let code = console(&s, &["start"]);
        let key = SigningKey::from_bytes(&[seed; 32]);
        let (status, dev) = pair(&s, code["code"].as_str().unwrap(), &key, "Alice phone");
        assert_eq!(status, 201, "{dev}");
        let device_id = dev["device_id"].as_str().unwrap().to_string();
        approve(&s, &device_id, &[]);
        let token = login(&s, &device_id, &key, &station_id).unwrap();
        let mut body = json!({"account": "alice", "password": "pw"});
        if let Some(permissions) = permissions {
            body["permissions"] = permissions;
        }
        let (status, grant) = request(
            &s,
            "POST",
            "/api/v1/devices/self/accounts",
            Some(&token),
            Some(body),
        )
        .unwrap();
        assert_eq!(status, 201, "{grant}");
        token
    };
    let rules = json!({
        "sender_in_address_book": false,
        "sender_in_auto_approve_group": false,
        "message_under_size_limit": true,
        "attachments_under_size_limit": false
    });
    let calls = |token: &str| {
        [
            ("GET", "/api/v1/accounts/alice/approvals", None),
            ("GET", "/api/v1/accounts/alice/approval-rules", None),
            (
                "PUT",
                "/api/v1/accounts/alice/approval-rules",
                Some(rules.clone()),
            ),
        ]
        .into_iter()
        .map(|(method, path, body)| {
            let (status, answer) = request(&s, method, path, Some(token), body).unwrap();
            (format!("{method} {path}"), status, answer)
        })
        .collect::<Vec<_>>()
    };

    let default = device(21, None);
    for (call, status, answer) in calls(&default) {
        assert_eq!(status, 200, "{call}: {answer}");
    }
    let (_, read) = request(
        &s,
        "GET",
        "/api/v1/accounts/alice/approval-rules",
        Some(&default),
        None,
    )
    .unwrap();
    assert_eq!(read["rules"]["message_under_size_limit"], true, "{read}");

    let narrow = device(22, Some(json!(["context_read", "sent_evidence_read"])));
    for (call, status, answer) in calls(&narrow) {
        assert_eq!(status, 403, "{call}: {answer}");
    }
}

/// `set-pin` with the PIN on standard input.
fn console_set_pin(station: &Station, pin: &str) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args(["set-pin", "--state-db"])
        .arg(db(&station.root))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{pin}\n").as_bytes()).unwrap();
    drop(stdin);
    child.wait_with_output().unwrap()
}

/// Station #876: a paired administrator device also sends the PIN, on the
/// request itself, for each risky action.
#[test]
fn risky_admin_actions_from_a_device_need_the_pin() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let paired = |seed: u8, label: &str| {
        let key = SigningKey::from_bytes(&[seed; 32]);
        let code = console(&s, &["start"]);
        let (status, device) = pair(&s, code["code"].as_str().unwrap(), &key, label);
        assert_eq!(status, 201, "{device}");
        (device["device_id"].as_str().unwrap().to_string(), key)
    };
    let (admin_id, admin_key) = paired(50, "Skipper");
    approve(&s, &admin_id, &["station_admin"]);
    let admin = login(&s, &admin_id, &admin_key, &station_id).unwrap();
    let (crew_id, crew_key) = paired(51, "Crew");
    approve(&s, &crew_id, &["station_status_read"]);
    let crew = login(&s, &crew_id, &crew_key, &station_id).unwrap();
    let (mate_id, _) = paired(52, "Mate");

    let leaves = json!({"departure_at_unix": oceanmail_station::now_unix() + 30 * 86_400});
    let permissions = format!("/api/v1/devices/{crew_id}/permissions");
    let approval = format!("/api/v1/devices/{mate_id}/approve");
    let departure = "/api/v1/accounts/alice/departure";
    // In the order they succeed below: alice leaves, then is taken back.
    let risky: Vec<(&str, &str, Option<Value>, u16)> = vec![
        ("PUT", &permissions, Some(json!({"permissions": []})), 200),
        (
            "POST",
            &approval,
            Some(json!({"permissions": ["station_admin"]})),
            200,
        ),
        (
            "PUT",
            "/api/v1/accounts/departure-policy",
            Some(json!({"default_grace_days": 60})),
            200,
        ),
        ("PUT", departure, Some(leaves), 200),
        // Alice has not left yet, so the action itself says no.
        (
            "POST",
            "/api/v1/accounts/alice/departure/restore",
            None,
            409,
        ),
        ("DELETE", departure, None, 200),
    ];
    let refused_all = |token: &str, pin: Option<&str>, expected: &str| {
        for (method, path, body, _) in &risky {
            let (status, answer) =
                request_pin(&s, method, path, Some(token), pin, body.clone()).unwrap();
            assert_eq!(status, 403, "{method} {path}: {answer}");
            assert_eq!(answer["error"], expected, "{method} {path}");
        }
    };
    let state = || {
        let get = |path: &str| request(&s, "GET", path, Some(&admin), None).unwrap();
        [
            get("/api/v1/devices"),
            get("/api/v1/accounts/departure-policy"),
            get(departure),
        ]
    };
    let before = state();

    // No PIN set: refused with or without one.
    refused_all(&admin, None, "pin_required");
    refused_all(&admin, Some("482915"), "pin_required");

    // Set on the console only, and never an easy one.
    let out = console_set_pin(&s, "123456");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("too easy to guess"));
    assert_eq!(console(&s, &["pin-status"])["pin_set"], false);
    let out = console_set_pin(&s, "482915");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(console(&s, &["pin-status"])["pin_set"], true);

    refused_all(&admin, None, "pin_required");
    // A device without station_admin is refused before its PIN is looked at,
    // right or wrong, and uses up no guess.
    refused_all(&crew, Some("482915"), "forbidden");
    refused_all(&crew, Some("000001"), "forbidden");
    assert_eq!(console(&s, &["pin-status"])["wrong_pins_in_a_row"], 0);
    let wrong = request_pin(
        &s,
        "PUT",
        &permissions,
        Some(&admin),
        Some("482916"),
        Some(json!({"permissions": []})),
    )
    .unwrap();
    assert_eq!(
        wrong,
        (
            403,
            json!({"error": "pin_rejected", "retry_after_seconds": 0})
        )
    );
    assert_eq!(state(), before, "no refusal changed anything");

    // Approving a device without administration is not risky, and neither is
    // taking a lost one's access away.
    let (spare_id, _) = paired(53, "Spare");
    for (path, body) in [
        (
            format!("/api/v1/devices/{spare_id}/approve"),
            Some(json!({})),
        ),
        (format!("/api/v1/devices/{spare_id}/revoke"), None),
    ] {
        let (status, answer) = request(&s, "POST", &path, Some(&admin), body).unwrap();
        assert_eq!(status, 200, "{path}: {answer}");
    }

    // With the PIN each one is done, and the PIN opens nothing for the
    // request after it.
    for (method, path, body, expected) in &risky {
        let (status, answer) =
            request_pin(&s, method, path, Some(&admin), Some("482915"), body.clone()).unwrap();
        assert_eq!(status, *expected, "{method} {path}: {answer}");
        let (status, answer) = request(&s, method, path, Some(&admin), body.clone()).unwrap();
        assert_eq!(
            (status, &answer["error"]),
            (403, &json!("pin_required")),
            "{method} {path}"
        );
    }

    // A removed pairing gets nowhere, even with the right PIN.
    console(&s, &["revoke", "--device-id", &admin_id]);
    for (method, path, body, _) in &risky {
        let (status, _) =
            request_pin(&s, method, path, Some(&admin), Some("482915"), body.clone()).unwrap();
        assert_eq!(status, 401, "{method} {path}");
    }

    // The PIN is nowhere in the database.
    for file in ["station.db", "station.db-wal"] {
        let blob = std::fs::read(s.root.join(file)).unwrap_or_default();
        assert!(!blob.windows(6).any(|w| w == b"482915"), "{file}");
    }
}

/// Station #876: wrong PINs are counted for the Station, whichever device
/// sends them, and only the console clears a wait early.
#[test]
fn wrong_pins_lock_every_device_until_the_console_resets_the_pin() {
    let s = start();
    let station_id = request(&s, "GET", "/api/v1/health", None, None).unwrap().1["station_id"]
        .as_str()
        .unwrap()
        .to_string();
    let admins: Vec<(String, String)> = [60u8, 61]
        .into_iter()
        .map(|seed| {
            let key = SigningKey::from_bytes(&[seed; 32]);
            let code = console(&s, &["start"]);
            let (_, device) = pair(&s, code["code"].as_str().unwrap(), &key, "Admin");
            let id = device["device_id"].as_str().unwrap().to_string();
            approve(&s, &id, &["station_admin"]);
            let token = login(&s, &id, &key, &station_id).unwrap();
            (id, token)
        })
        .collect();
    assert!(console_set_pin(&s, "482915").status.success());
    let attempt = |who: usize, pin: &str| {
        request_pin(
            &s,
            "PUT",
            "/api/v1/accounts/departure-policy",
            Some(&admins[who].1),
            Some(pin),
            Some(json!({"default_grace_days": 30})),
        )
        .unwrap()
    };
    for n in 0..5 {
        let (status, answer) = attempt(n % 2, "111119");
        assert_eq!((status, &answer["error"]), (403, &json!("pin_rejected")));
        let wait = if n == 4 { 60 } else { 0 };
        assert_eq!(answer["retry_after_seconds"], wait, "wrong PIN {}", n + 1);
    }
    for who in [0, 1] {
        let (status, answer) = attempt(who, "482915");
        assert_eq!((status, &answer["error"]), (429, &json!("pin_locked")));
        let left = answer["retry_after_seconds"].as_i64().unwrap();
        assert!((1..=60).contains(&left), "{left}");
    }
    // Each wrong PIN is on record with the device that sent it.
    let conn = rusqlite::Connection::open(db(&s.root)).unwrap();
    for (who, expected) in [(0, 3), (1, 2)] {
        let rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM device_events \
                 WHERE event_type = 'admin_pin_rejected' AND device_id = ?1",
                [&admins[who].0],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(rows, expected, "device {who}");
    }

    // Reset on the console: the new PIN works at once, the old one doesn't.
    assert!(console_set_pin(&s, "739204").status.success());
    assert_eq!(attempt(1, "482915").1["error"], "pin_rejected");
    assert_eq!(attempt(0, "739204").0, 200);
    assert_eq!(console(&s, &["pin-status"])["wrong_pins_in_a_row"], 0);
    // Cleared: back to refusing every risky action.
    assert_eq!(console(&s, &["clear-pin"])["pin_cleared"], true);
    assert_eq!(attempt(0, "739204").1["error"], "pin_required");
}
