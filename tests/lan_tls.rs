//! Real-process acceptance for the ADR-013 TLS listener. The test binds the
//! "LAN" listener on 127.0.0.1 so it runs anywhere; the code path is the same
//! one a vessel-network address uses. INTEGRATION evidence only.
use ed25519_dalek::{Signer, SigningKey};
use oceanmail_station::devices::token_message;
use rustls::pki_types::{CertificateDer, ServerName};
use serde_json::{json, Value};
use std::{
    net::TcpListener as StdListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

struct Station {
    child: Child,
    root: PathBuf,
    http_port: u16,
    tls_port: u16,
}

impl Drop for Station {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start(sans: &str) -> Station {
    start_with(sans, None)
}

/// `lab_token`: also configure a Phase 4J runtime bearer credential.
fn start_with(sans: &str, lab_token: Option<&str>) -> Station {
    let root = std::env::temp_dir().join(format!("oceanmail-tls-it-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    let auth_file = root.join("auth.json");
    if let Some(token) = lab_token {
        let config = json!({
            "laboratory_only": true,
            "credentials": [{
                "token": token,
                "user_id": "lab-admin",
                "role": "admin",
                "permissions": ["auth_context_read", "station_status_read"],
                "device_id": "lab-device",
                "device_trusted": true,
                "account_grants": [],
                "expires_at_unix": 4_000_000_000i64
            }]
        });
        std::fs::write(&auth_file, config.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&auth_file, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let postqueue = root.join("postqueue");
    std::fs::write(&postqueue, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&postqueue, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // free_port() releases the port before the Station binds it, so a
    // parallel test can take it first. A Station that loses that race exits
    // at bind; the readiness probe may then have reached the other test's
    // listener. Retry with new ports until this child is the one listening.
    for _attempt in 0..5 {
        let (http_port, tls_port) = (free_port(), free_port());
        if let Some(s) = spawn_station(
            &root, &postqueue, &auth_file, sans, lab_token, http_port, tls_port,
        ) {
            return s;
        }
        let _ = std::fs::remove_dir_all(root.join("tls"));
    }
    panic!("Station TLS listener did not start");
}

#[allow(clippy::too_many_arguments)]
fn spawn_station(
    root: &std::path::Path,
    postqueue: &std::path::Path,
    auth_file: &std::path::Path,
    sans: &str,
    lab_token: Option<&str>,
    http_port: u16,
    tls_port: u16,
) -> Option<Station> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
        .env("OCEANMAIL_BIND", format!("127.0.0.1:{http_port}"))
        .env("OCEANMAIL_LAN_TLS_BIND", format!("127.0.0.1:{tls_port}"))
        .env("OCEANMAIL_TLS_SANS", sans)
        .env("OCEANMAIL_STATE_DB", root.join("station.db"))
        .env("OCEANMAIL_POSTQUEUE", postqueue)
        .env_remove("OCEANMAIL_TLS_DIR")
        .env_remove("OCEANMAIL_LAB_AUTH_FILE")
        .env_remove("OCEANMAIL_LAB_MODE")
        .envs(lab_token.map(|_| ("OCEANMAIL_LAB_AUTH_FILE", auth_file.to_path_buf())))
        .envs(lab_token.map(|_| ("OCEANMAIL_LAB_MODE", "1")))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if child.try_wait().unwrap().is_some() {
            return None; // exited, e.g. a port was taken
        }
        if std::net::TcpStream::connect(("127.0.0.1", tls_port)).is_ok()
            && std::net::TcpStream::connect(("127.0.0.1", http_port)).is_ok()
            && root.join("tls/ca.pem").exists()
        {
            // Both ports answer; make sure it is this child answering.
            std::thread::sleep(Duration::from_millis(200));
            if child.try_wait().unwrap().is_some() {
                return None;
            }
            return Some(Station {
                child,
                root: root.to_path_buf(),
                http_port,
                tls_port,
            });
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn client(ca_pem: &str) -> tokio_rustls::TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    let der = pem::parse(ca_pem).unwrap().into_contents();
    roots.add(CertificateDer::from(der)).unwrap();
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(roots)
    .with_no_client_auth();
    tokio_rustls::TlsConnector::from(Arc::new(config))
}

async fn https(
    s: &Station,
    ca_pem: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Result<(u16, Value), String> {
    let (status, raw) = https_raw(s, ca_pem, method, path, token, body).await?;
    let json = raw
        .split("\r\n\r\n")
        .nth(1)
        .and_then(|b| serde_json::from_str(b).ok())
        .unwrap_or(Value::Null);
    Ok((status, json))
}

/// `https` with the administrator PIN (station #876).
async fn https_pin(
    s: &Station,
    ca_pem: &str,
    method: &str,
    path: &str,
    token: &str,
    pin: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let pin = format!("X-OceanMail-Admin-PIN: {pin}\r\n");
    let (status, raw) = https_extra(s, ca_pem, method, path, Some(token), &pin, body)
        .await
        .unwrap();
    let body = raw.split("\r\n\r\n").nth(1).unwrap();
    (status, serde_json::from_str(body).unwrap())
}

/// Status and the whole raw response (headers and body).
async fn https_raw(
    s: &Station,
    ca_pem: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> Result<(u16, String), String> {
    https_extra(s, ca_pem, method, path, token, "", body).await
}

/// `https_raw` with further header lines, each ending in CRLF.
async fn https_extra(
    s: &Station,
    ca_pem: &str,
    method: &str,
    path: &str,
    token: Option<&str>,
    extra: &str,
    body: Option<Value>,
) -> Result<(u16, String), String> {
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.tls_port))
        .await
        .map_err(|e| e.to_string())?;
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let mut tls = client(ca_pem)
        .connect(name, tcp)
        .await
        .map_err(|e| e.to_string())?;
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let auth = token
        .map(|t| format!("Authorization: Bearer {t}\r\n"))
        .unwrap_or_default();
    let ctype = if body.is_empty() {
        ""
    } else {
        "Content-Type: application/json\r\n"
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n{auth}{extra}{ctype}Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(req.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    let _ = tls.read_to_end(&mut raw).await;
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let status = raw
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or("no status")?;
    Ok((status, raw))
}

fn hexs(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn crew_device_pairs_and_reads_status_over_pinned_tls() {
    let s = start("127.0.0.1,station.local");
    let ca = std::fs::read_to_string(s.root.join("tls/ca.pem")).unwrap();

    // Health works over TLS; legacy unauthenticated lab routes are absent.
    let (status, health) = https(&s, &ca, "GET", "/api/v1/health", None, None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    let station_id = health["station_id"].as_str().unwrap().to_string();
    for legacy in [
        "/api/v1/station",
        "/api/v1/queues/outbound",
        "/api/v1/queues/outbound/history",
        "/api/v1/queues/outbound/observer",
        "/api/v1/security/storage",
        "/api/v1/status/summary",
        // Station web UI preview (M0 operator UI): loopback listener only.
        "/ui/app.js",
        "/ui/style.css",
    ] {
        assert_eq!(
            https(&s, &ca, "GET", legacy, None, None).await.unwrap().0,
            404,
            "{legacy} on LAN"
        );
    }

    // SW-01: the crew pairing screen is served here, over TLS, with the
    // strict CSP; `/` sends a phone to it and never to the operator UI.
    let (status, raw) = https_raw(&s, &ca, "GET", "/", None, None).await.unwrap();
    assert_eq!(status, 303);
    assert!(
        raw.to_ascii_lowercase().contains("\r\nlocation: /pair\r\n"),
        "{raw}"
    );
    for (path, ty) in [
        ("/pair", "text/html"),
        ("/pair/app.js", "text/javascript"),
        ("/pair/style.css", "text/css"),
        // Station #784: the administrator's approval page.
        ("/pair/admin", "text/html"),
        ("/pair/admin/codes.js", "text/javascript"),
        ("/pair/admin/admin.js", "text/javascript"),
        ("/pair/admin/style.css", "text/css"),
    ] {
        let (status, raw) = https_raw(&s, &ca, "GET", path, None, None).await.unwrap();
        assert_eq!(status, 200, "{path}");
        let lower = raw.to_ascii_lowercase();
        assert!(lower.contains(&format!("content-type: {ty}")), "{path}");
        assert!(
            raw.contains(oceanmail_station::web_ui::CONTENT_SECURITY_POLICY),
            "{path} CSP"
        );
        assert!(
            lower.contains("strict-transport-security: max-age="),
            "{path}"
        );
        assert!(lower.contains("cache-control: no-store"), "{path}");
    }
    let (_, page) = https_raw(&s, &ca, "GET", "/pair", None, None)
        .await
        .unwrap();
    assert!(page.contains("Pair this device"));
    assert!(
        !page.contains("/ui/app.js"),
        "operator UI script on LAN page"
    );

    // The Station's own display is never served on LAN (station #784).
    for path in ["/pair-device", "/pair-device/display.js"] {
        let (status, _) = https_raw(&s, &ca, "GET", path, None, None).await.unwrap();
        assert_eq!(status, 404, "{path} on LAN");
    }

    // Console code carries the CA fingerprint the device must pin.
    let out = Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args(["start", "--state-db"])
        .arg(s.root.join("station.db"))
        .output()
        .unwrap();
    let code: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ca_der = pem::parse(&ca).unwrap().into_contents();
    use sha2::Digest;
    assert_eq!(code["ca_sha256"], hexs(&sha2::Sha256::digest(&ca_der)));

    let key = SigningKey::from_bytes(&[4; 32]);
    // Station #782: the old route that took the code is gone for devices.
    let (status, _) = https(&s, &ca, "POST", "/api/v1/devices/pair", None,
        Some(json!({"code": code["code"], "public_key": hexs(key.verifying_key().as_bytes()), "label": "Crew phone"}))).await.unwrap();
    assert!(status == 404 || status == 405, "{status}");
    let (status, dev) =
        pake_pair(&s, &ca, code["code"].as_str().unwrap(), &key, "Crew phone").await;
    assert_eq!(status, 201);
    let id = dev["device_id"].as_str().unwrap().to_string();
    console_approve(&s, &id, "station_status_read");
    let (_, ch) = https(
        &s,
        &ca,
        "POST",
        &format!("/api/v1/devices/{id}/challenge"),
        None,
        None,
    )
    .await
    .unwrap();
    let ch_hex = ch["challenge"].as_str().unwrap();
    let mut challenge = [0u8; 32];
    for (i, b) in challenge.iter_mut().enumerate() {
        *b = u8::from_str_radix(&ch_hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    let sig = key.sign(&token_message(&station_id, &id, &challenge));
    let (status, tok) = https(
        &s,
        &ca,
        "POST",
        &format!("/api/v1/devices/{id}/token"),
        None,
        Some(json!({"challenge": ch_hex, "signature": hexs(&sig.to_bytes())})),
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    let token = tok["access_token"].as_str().unwrap().to_string();
    assert_eq!(
        https(&s, &ca, "GET", "/api/v1/link", Some(&token), None)
            .await
            .unwrap()
            .0,
        200
    );
    // Station #133 AC 6: the outbound queue summary is on the LAN listener
    // for a paired device with station_status_read, and needs its token.
    let summary = "/api/v1/link/outbound-queue/summary";
    let (status, body) = https(&s, &ca, "GET", summary, Some(&token), None)
        .await
        .unwrap();
    assert_eq!((status, &body["evidence_level"]), (200, &json!("queued")));
    assert_eq!(
        https(&s, &ca, "GET", summary, None, None).await.unwrap().0,
        401
    );
    assert_eq!(
        https(&s, &ca, "GET", "/api/v1/link", None, None)
            .await
            .unwrap()
            .0,
        401
    );
}

/// Pair `key` by the SPAKE2 exchange (station #782), as a native device
/// does: the code is never sent, and the CA bound is the one this client
/// was given, never the hash the Station answers with. Checks the Station's
/// confirmation; returns the finishing status and body.
async fn pake_pair(
    s: &Station,
    ca_pem: &str,
    code: &str,
    key: &SigningKey,
    label: &str,
) -> (u16, Value) {
    use oceanmail_station::pairing_pake as pake;
    use sha2::Digest;
    let ca: [u8; 32] = sha2::Sha256::digest(pem::parse(ca_pem).unwrap().contents()).into();
    let normalized = oceanmail_station::devices::normalize_code(code).unwrap();
    let w = pake::code_scalar(&normalized);
    let secret = pake::random_scalar();
    let p_a = pake::share(pake::Role::Device, &secret, &w);
    let device_key = key.verifying_key().to_bytes();
    let (status, started) = https(s, ca_pem, "POST", "/api/v1/devices/pair/start", None,
        Some(json!({"slot": &normalized[..2], "public_key": hexs(&device_key), "label": label, "pA": hexs(&p_a)})))
        .await
        .unwrap();
    assert_eq!(status, 200, "{started}");
    assert_eq!(started["ca_sha256"], hexs(&ca));
    assert!(started.get("code").is_none());
    let unhex32 = |v: &Value| -> [u8; 32] {
        let v = v.as_str().unwrap();
        let mut out = [0u8; 32];
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&v[i * 2..i * 2 + 2], 16).unwrap();
        }
        out
    };
    let p_b = unhex32(&started["pB"]);
    let keys = pake::Exchange {
        role: pake::Role::Device,
        secret: &secret,
        w: &w,
        device_key: &device_key,
        ca_sha256: &ca,
        p_a: &p_a,
        p_b: &p_b,
        aad: &pake::aad(started["pairing_id"].as_str().unwrap(), label),
    }
    .keys()
    .unwrap();
    let (status, paired) = https(
        s,
        ca_pem,
        "POST",
        "/api/v1/devices/pair/finish",
        None,
        Some(json!({"exchange_id": started["exchange_id"], "cA": hexs(&keys.c_a)})),
    )
    .await
    .unwrap();
    if status == 201 {
        assert_eq!(
            unhex32(&paired["cB"]),
            keys.c_b,
            "the Station proves the code"
        );
    }
    (status, paired)
}

/// Pair `key` over TLS with a console code and log it in; returns
/// (device_id, access token).
async fn tls_pair_and_login(
    s: &Station,
    ca: &str,
    station_id: &str,
    permission: &str,
    key: &SigningKey,
) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args(["start", "--state-db"])
        .arg(s.root.join("station.db"))
        .output()
        .unwrap();
    let code: Value = serde_json::from_slice(&out.stdout).unwrap();
    let (status, dev) = pake_pair(s, ca, code["code"].as_str().unwrap(), key, "d").await;
    assert_eq!(status, 201);
    let id = dev["device_id"].as_str().unwrap().to_string();
    console_approve(s, &id, permission);
    let path = format!("/api/v1/devices/{id}/challenge");
    let (_, ch) = https(s, ca, "POST", &path, None, None).await.unwrap();
    let ch_hex = ch["challenge"].as_str().unwrap().to_string();
    let mut challenge = [0u8; 32];
    for (i, b) in challenge.iter_mut().enumerate() {
        *b = u8::from_str_radix(&ch_hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    let sig = key.sign(&token_message(station_id, &id, &challenge));
    let body = json!({"challenge": ch_hex, "signature": hexs(&sig.to_bytes())});
    let path = format!("/api/v1/devices/{id}/token");
    let (status, tok) = https(s, ca, "POST", &path, None, Some(body)).await.unwrap();
    assert_eq!(status, 200);
    (id, tok["access_token"].as_str().unwrap().to_string())
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_pairing_is_recorded_as_lan_tls_even_from_a_loopback_peer() {
    // Station #192: the TLS listener tags its requests. The test client
    // connects from 127.0.0.1, which the old peer-address rule recorded as
    // `loopback`.
    let s = start("127.0.0.1");
    let ca = std::fs::read_to_string(s.root.join("tls/ca.pem")).unwrap();
    let (_, health) = https(&s, &ca, "GET", "/api/v1/health", None, None)
        .await
        .unwrap();
    let station_id = health["station_id"].as_str().unwrap().to_string();
    let admin_key = SigningKey::from_bytes(&[21; 32]);
    let (admin_id, admin_token) =
        tls_pair_and_login(&s, &ca, &station_id, "station_admin", &admin_key).await;

    let (status, list) = https(&s, &ca, "GET", "/api/v1/devices", Some(&admin_token), None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    let row = &list["devices"][0];
    assert_eq!(row["device_id"], admin_id.as_str());
    assert_eq!(
        row["pairing"],
        json!({"source": "lan_tls", "peer": "127.0.0.1", "code_created_by": "station-console"})
    );
    use sha2::Digest;
    let digest = hexs(&sha2::Sha256::digest(admin_key.verifying_key().as_bytes()));
    let grouped: Vec<&str> = (0..16).map(|i| &digest[i * 4..i * 4 + 4]).collect();
    assert_eq!(row["key_fingerprint"], grouped.join(" "));
}

#[tokio::test(flavor = "multi_thread")]
async fn crew_device_on_lan_reaches_no_management_route() {
    // SW-03: a crew device that has been granted status read still gets no
    // Station management over the LAN listener. Each route is answered 403
    // (it exists here, as the admin control shows), and nothing changes.
    let s = start("127.0.0.1");
    let ca = std::fs::read_to_string(s.root.join("tls/ca.pem")).unwrap();
    let (_, health) = https(&s, &ca, "GET", "/api/v1/health", None, None)
        .await
        .unwrap();
    let station_id = health["station_id"].as_str().unwrap().to_string();
    let admin_key = SigningKey::from_bytes(&[31; 32]);
    let (admin_id, admin) =
        tls_pair_and_login(&s, &ca, &station_id, "station_admin", &admin_key).await;
    let crew_key = SigningKey::from_bytes(&[32; 32]);
    let (crew_id, crew) =
        tls_pair_and_login(&s, &ca, &station_id, "station_status_read", &crew_key).await;
    let devices = || async {
        let (status, list) = https(&s, &ca, "GET", "/api/v1/devices", Some(&admin), None)
            .await
            .unwrap();
        assert_eq!(status, 200, "admin control: the device list is on LAN");
        list
    };
    let before = devices().await;

    // The grant it has works.
    assert_eq!(
        https(&s, &ca, "GET", "/api/v1/link", Some(&crew), None)
            .await
            .unwrap()
            .0,
        200
    );
    let escalate = json!({"permissions": ["station_admin"]});
    // Station #862: alice has a departure the admin set. The crew device's
    // own write below would be accepted if it were checked only after
    // writing: a time in range, unlike a far one that is refused as invalid
    // whoever sends it. After the refusals the admin reads the same record.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let alice_departure = || async {
        let (status, body) = https(
            &s,
            &ca,
            "GET",
            "/api/v1/accounts/alice/departure",
            Some(&admin),
            None,
        )
        .await
        .unwrap();
        assert_eq!(status, 200, "admin reads alice's departure on LAN");
        body
    };
    // Station #876: a risky action, so the admin device sends the PIN too.
    const PIN: &str = "482915";
    oceanmail_station::admin_pin::set_pin(&s.root.join("station.db"), PIN, "test", now).unwrap();
    let alice = json!({"departure_at_unix": now + 30 * 86_400});
    let path = "/api/v1/accounts/alice/departure";
    let (status, refused) = https(&s, &ca, "PUT", path, Some(&admin), Some(alice.clone()))
        .await
        .unwrap();
    assert_eq!(
        (status, refused),
        (403, json!({"error": "pin_required"})),
        "no PIN, no change on LAN"
    );
    let (status, _) = https_pin(&s, &ca, "PUT", path, &admin, PIN, Some(alice)).await;
    assert_eq!(status, 200, "admin sets alice's departure on LAN");
    let alice_before = alice_departure().await;
    assert_eq!(
        alice_before["departure"]["departure_at_unix"],
        now + 30 * 86_400
    );
    // A restore is refused while the departure has not passed, whoever
    // asks, so it needs an account whose departure has passed and whose
    // grace has not ended: bob, departed a day ago with 30 days of grace.
    // The Station takes no past time over HTTP, so the test writes it as
    // of a minute before that day.
    oceanmail_station::account_grants::set_departure(
        &s.root.join("station.db"),
        "bob",
        now - 86_400,
        Some(30),
        "test",
        now - 86_400 - 60,
    )
    .unwrap();
    let bob_departure = || async {
        let (status, body) = https(
            &s,
            &ca,
            "GET",
            "/api/v1/accounts/bob/departure",
            Some(&admin),
            None,
        )
        .await
        .unwrap();
        assert_eq!(status, 200, "admin reads bob's departure on LAN");
        body
    };
    let bob_before = bob_departure().await;
    assert_eq!(bob_before["departure"]["departed"], true);
    let departure = json!({"departure_at_unix": now + 60 * 86_400, "grace_days": 30});
    for (method, path, body) in [
        ("GET", "/api/v1/devices".to_string(), None),
        (
            "POST",
            "/api/v1/devices/pairings".to_string(),
            Some(json!({})),
        ),
        (
            "PUT",
            format!("/api/v1/devices/{crew_id}/permissions"),
            Some(escalate.clone()),
        ),
        (
            "PUT",
            format!("/api/v1/devices/{admin_id}/permissions"),
            Some(json!({"permissions": []})),
        ),
        ("POST", format!("/api/v1/devices/{admin_id}/revoke"), None),
        // Station #769: the approval routes are admin-only on LAN too.
        ("GET", "/api/v1/devices/waiting".to_string(), None),
        (
            "POST",
            format!("/api/v1/devices/{crew_id}/approve"),
            Some(escalate.clone()),
        ),
        ("POST", format!("/api/v1/devices/{crew_id}/refuse"), None),
        ("GET", "/api/v1/accounts/departure-policy".to_string(), None),
        ("GET", "/api/v1/accounts/purge-warnings".to_string(), None),
        (
            "PUT",
            "/api/v1/accounts/departure-policy".to_string(),
            Some(json!({"default_grace_days": 60})),
        ),
        ("GET", "/api/v1/accounts/alice/departure".to_string(), None),
        (
            "PUT",
            "/api/v1/accounts/alice/departure".to_string(),
            Some(departure.clone()),
        ),
        (
            "DELETE",
            "/api/v1/accounts/alice/departure".to_string(),
            None,
        ),
        (
            "POST",
            "/api/v1/accounts/bob/departure/restore".to_string(),
            None,
        ),
    ] {
        let (status, _) = https(&s, &ca, method, &path, Some(&crew), body)
            .await
            .unwrap();
        assert_eq!(status, 403, "{method} {path} for a crew device on LAN");
    }
    // Station #769: only the loopback listener is the Station's display. On
    // LAN a request without sign-in makes, reads and cancels no code.
    for (method, path, body) in [
        ("POST", "/api/v1/devices/pairings", Some(json!({}))),
        ("GET", "/api/v1/devices/pairings/any-id", None),
        ("DELETE", "/api/v1/devices/pairings/any-id", None),
    ] {
        let (status, _) = https(&s, &ca, method, path, None, body).await.unwrap();
        assert_eq!(status, 401, "{method} {path} without sign-in on LAN");
    }
    // Station #137: the holder's own departure routes are routed and need
    // the account's own grant; neither device has one for alice, and
    // station_admin is no substitute (nor is a password).
    let own_departure = json!({"password": "pw", "departure_at_unix": 4_102_444_800_i64});
    let password = json!({"password": "pw"});
    for headers in [&crew, &admin] {
        for (method, path, body) in [
            ("GET", "/api/v1/devices/self/accounts/alice/departure", None),
            (
                "PUT",
                "/api/v1/devices/self/accounts/alice/departure",
                Some(own_departure.clone()),
            ),
            (
                "POST",
                "/api/v1/devices/self/accounts/alice/departure/cancel",
                Some(password.clone()),
            ),
            (
                "POST",
                "/api/v1/devices/self/accounts/alice/departure/confirm-short-grace",
                Some(password.clone()),
            ),
        ] {
            let (status, _) = https(&s, &ca, method, path, Some(headers), body)
                .await
                .unwrap();
            assert_eq!(status, 403, "{method} {path} without alice's grant");
        }
    }

    // Station #173: the holder's restore route is routed. It needs the
    // account's mail credential, not a grant; with no mail store configured
    // here it answers 503 for both devices and changes nothing.
    for headers in [&crew, &admin] {
        let (status, _) = https(
            &s,
            &ca,
            "POST",
            "/api/v1/devices/self/accounts/alice/departure/restore",
            Some(headers),
            Some(password.clone()),
        )
        .await
        .unwrap();
        assert_eq!(status, 503, "holder restore without a mail store");
    }

    // Nothing moved: same devices, same permissions, nobody revoked, and the
    // crew device still cannot list devices after its escalation attempt.
    assert_eq!(devices().await, before);
    // Station #862: the refused PUT and DELETE left alice's departure as
    // the admin set it, and the refused restore left bob departed (the
    // policy is checked below).
    assert_eq!(alice_departure().await, alice_before);
    assert_eq!(bob_departure().await, bob_before);
    let row = |id: &str| {
        before["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["device_id"] == id)
            .cloned()
            .unwrap()
    };
    // The console approves with the pairing defaults ticked (station #770).
    assert_eq!(
        row(&crew_id)["permissions"],
        json!(["personal_mail", "own_dashboard", "station_status_read"])
    );
    assert_eq!(
        row(&admin_id)["permissions"],
        json!(["personal_mail", "own_dashboard", "station_admin"])
    );
    assert_eq!(
        https(&s, &ca, "GET", "/api/v1/devices", Some(&crew), None)
            .await
            .unwrap()
            .0,
        403
    );
    let (status, policy) = https(
        &s,
        &ca,
        "GET",
        "/api/v1/accounts/departure-policy",
        Some(&admin),
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, 200, "admin control: departure routes are on LAN");
    // The refused policy write (60 days) changed nothing (station #862).
    assert_eq!(policy["default_grace_days"], 7, "ADR-015 Q75 default");
    // Admin control for the restore case: bob can be restored, so a
    // restore that wrote before its check would have shown above.
    let path = "/api/v1/accounts/bob/departure/restore";
    let (status, restored) = https_pin(&s, &ca, "POST", path, &admin, PIN, None).await;
    assert_eq!(status, 200, "admin restores bob on LAN");
    assert_eq!(restored["restored"], true);
    // Station #139: a device reads its own pre-purge warnings on LAN.
    let (status, warnings) = https(
        &s,
        &ca,
        "GET",
        "/api/v1/devices/self/purge-warnings",
        Some(&crew),
        None,
    )
    .await
    .unwrap();
    assert_eq!(status, 200);
    assert_eq!(warnings["accounts"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn lab_runtime_tokens_work_on_loopback_only() {
    let token = "ab".repeat(32);
    let s = start_with("127.0.0.1", Some(&token));
    let ca = std::fs::read_to_string(s.root.join("tls/ca.pem")).unwrap();

    // Loopback: the Phase 4J credential still authenticates.
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.http_port))
        .await
        .unwrap();
    tcp.write_all(
        format!(
            "GET /api/v1/auth/context HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut raw = Vec::new();
    tcp.read_to_end(&mut raw).await.unwrap();
    assert!(
        String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200"),
        "lab token on loopback: {}",
        String::from_utf8_lossy(&raw)
    );

    // Vessel-network TLS listener: the same token is refused (ADR-013 Option C).
    for path in ["/api/v1/auth/context", "/api/v1/link"] {
        assert_eq!(
            https(&s, &ca, "GET", path, Some(&token), None)
                .await
                .unwrap()
                .0,
            401,
            "{path} with a lab token over TLS"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_ca_and_plain_http_are_refused() {
    let s = start("127.0.0.1");
    // A different Station's CA does not validate this Station.
    let other = start("127.0.0.1");
    let other_ca = std::fs::read_to_string(other.root.join("tls/ca.pem")).unwrap();
    assert!(https(&s, &other_ca, "GET", "/api/v1/health", None, None)
        .await
        .is_err());

    // Plain HTTP to the TLS port gets no HTTP response.
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.tls_port))
        .await
        .unwrap();
    tcp.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(12), tcp.read_to_end(&mut raw)).await;
    assert!(!String::from_utf8_lossy(&raw).contains("HTTP/1.1 200"));

    // Loopback plain-HTTP listener is unchanged (health is its public route).
    let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.http_port))
        .await
        .unwrap();
    tcp.write_all(b"GET /api/v1/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw = Vec::new();
    tcp.read_to_end(&mut raw).await.unwrap();
    assert!(String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 200"));

    // A forged Host (DNS rebinding) or a foreign Origin is refused on
    // loopback (station #11).
    for req in [
        &b"GET /api/v1/station HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"[..],
        &b"GET /api/v1/station HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://evil.example\r\nConnection: close\r\n\r\n"[..],
    ] {
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", s.http_port))
            .await
            .unwrap();
        tcp.write_all(req).await.unwrap();
        let mut raw = Vec::new();
        tcp.read_to_end(&mut raw).await.unwrap();
        assert!(
            String::from_utf8_lossy(&raw).starts_with("HTTP/1.1 403"),
            "{}",
            String::from_utf8_lossy(&raw)
        );
    }
}

#[test]
fn bad_tls_configuration_fails_startup() {
    let root = std::env::temp_dir().join(format!("oceanmail-tls-bad-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&root).unwrap();
    // station #53: a name outside the new CA's name constraints too.
    for sans in ["", "0.0.0.0", "not a name", "127.0.0.1,station.boat"] {
        let status = Command::new(env!("CARGO_BIN_EXE_oceanmail-station"))
            .env("OCEANMAIL_BIND", format!("127.0.0.1:{}", free_port()))
            .env(
                "OCEANMAIL_LAN_TLS_BIND",
                format!("127.0.0.1:{}", free_port()),
            )
            .env("OCEANMAIL_TLS_SANS", sans)
            .env("OCEANMAIL_STATE_DB", root.join("station.db"))
            .env("OCEANMAIL_POSTQUEUE", "/bin/true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!status.success(), "SANs {sans:?} must fail startup");
    }
    let _ = std::fs::remove_dir_all(root);
}

/// Approve a waiting device from the console (station #769: a code carries
/// no permissions).
fn console_approve(s: &Station, device_id: &str, permission: &str) {
    let out = Command::new(env!("CARGO_BIN_EXE_oceanmail-device-pairing"))
        .args([
            "approve",
            "--device-id",
            device_id,
            "--permission",
            permission,
        ])
        .arg("--state-db")
        .arg(s.root.join("station.db"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}
