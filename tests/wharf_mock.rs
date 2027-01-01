//! Station #206 (gate G-10, row INT-4): a Station-side mock Wharf that serves
//! `docs/STATION_WHARF_CONTRACT.md`, and the contract's vectors
//! (`tests/vectors/wharf/*.json`) run against it over real mutual TLS.
//!
//! Evidence class U: this proves the vectors are consistent with the
//! contract and that the Station's own client (`src/wharf_client`, station
//! #808), which sends every request here, works against a server that
//! follows it. It is not the Wharf; nothing here is on-air or field evidence.
//!
//! The mock keeps its state in memory. Its own clock (for renewal windows,
//! join expiry and future-event checks) starts at the real time and moves
//! only by an `advance_days` operator step; TLS checks use the real time.
//! Each connection carries one HTTP/1.1 request (`Connection: close`).

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use ed25519_dalek::{Signer, SigningKey};
use oceanmail_station::key_directory::{self, DirectoryKey, KeyDirectory, NoKey};
use oceanmail_station::wharf_client::control::{
    Change, GrantEvent, GrantResult, GrantStatus, KeyStanding, TelemetryEvent,
};
use oceanmail_station::wharf_client::{
    self, Identity, Link, Registration as Standing, WharfClient, WharfError, WharfStore, WharfUrl,
};
use rcgen::{
    BasicConstraints, CertificateParams, CertificateSigningRequestParams, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose, PublicKeyData,
    SerialNumber,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---------------------------------------------------------------- helpers

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn sha256(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

fn rfc3339(t: OffsetDateTime) -> String {
    t.format(&time::format_description::well_known::Rfc3339)
        .unwrap()
}

fn parse_rfc3339(s: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
}

const B64URL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url(b: &[u8]) -> String {
    let mut out = String::new();
    for chunk in b.chunks(3) {
        let n = chunk.iter().fold(0u32, |a, &x| (a << 8) | u32::from(x)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(B64URL[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn unb64url(s: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut n = 0;
    let mut out = Vec::new();
    for c in s.bytes() {
        let v = B64URL.iter().position(|&x| x == c)? as u32;
        bits = (bits << 6) | v;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((bits >> n) as u8);
            bits &= (1 << n) - 1;
        }
    }
    (bits == 0 && n < 6).then_some(out)
}

fn pem_der(pem_text: &str) -> Option<Vec<u8>> {
    pem::parse(pem_text).ok().map(|p| p.contents().to_vec())
}

fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).unwrap();
    hex(&b)
}

// ------------------------------------------------------------- the mock

struct Response {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: String,
    json: bool,
}

fn reply(status: u16, body: Value) -> Response {
    Response {
        status,
        headers: vec![],
        body: body.to_string(),
        json: true,
    }
}

fn error(status: u16, msg: &str) -> Response {
    reply(status, json!({ "error": msg }))
}

fn no_store(mut r: Response) -> Response {
    r.headers.push(("cache-control", "no-store"));
    r
}

fn rate_limited(msg: &str, retry_after: &'static str) -> Response {
    let mut r = error(429, msg);
    r.headers.push(("retry-after", retry_after));
    r
}

// The Wharf's limits, from `oceanmail-server` main at `23e0141`
// (crates/oceanmail-server/src/...).
/// `stations/limit.rs` `PER_SOURCE` and `WINDOW`; `Retry-After: 3600`.
const REGISTRATIONS_PER_WINDOW: u32 = 10;
const REGISTRATION_WINDOW: Duration = Duration::hours(1);
/// `stations/store.rs` `MAX_PENDING` (then `503`) and `MAX_CSR_PEM`.
const MAX_PENDING_REGISTRATIONS: usize = 1000;
const MAX_CSR_PEM: usize = 8 * 1024;
/// `stations/renew.rs` `MAX_RENEWALS_PER_DAY`, per certificate in 24 hours,
/// renewals and refused key reuses alike; `Retry-After: 86400`.
const MAX_RENEWALS_PER_DAY: usize = 5;
/// `home/store.rs` `MAX_PENDING_GRANTS_PER_STATION` and
/// `PENDING_GRANT_TTL`; `home/api.rs` `PENDING_RETRY` gives
/// `Retry-After: 3600`.
const MAX_PENDING_JOINS: usize = 50;
const JOIN_EXPIRY: Duration = Duration::days(7);
/// `stations/api.rs` `MAX_BODY_BYTES` and `stations/telemetry.rs`
/// `MAX_BODY_BYTES`: a larger body is `413` with `limit_bytes`.
const MAX_BODY: usize = 16 * 1024;
const MAX_TELEMETRY_BODY: usize = 1024 * 1024;

/// The body limit of the route at `path`. The mock checks it before the
/// client certificate; the Wharf checks the certificate first, so there a
/// body too large without a valid certificate is `401` or `403`. No vector
/// may depend on that order.
fn body_limit(path: &str) -> usize {
    if path == "/v0/station/telemetry" {
        MAX_TELEMETRY_BODY
    } else {
        MAX_BODY
    }
}

struct Registration {
    call_sign: String,
    csr_pem: String,
    token_sha: Vec<u8>,
    status: &'static str,
    certificate_pem: Option<String>,
}

struct Cert {
    call_sign: String,
    serial: String,
    not_after: OffsetDateTime,
    revoked: bool,
    key_sha: Vec<u8>,
    /// A renewal whose predecessor is retired on first use.
    predecessor: Option<String>,
    /// Renewals and refused key reuses from this certificate, by time:
    /// the Wharf counts both against its daily limit.
    renewals: Vec<OffsetDateTime>,
}

struct Station {
    id: String,
    enabled: bool,
    grants: HashMap<String, Grant>,
    events: HashMap<String, (Value, &'static str)>,
    telemetry: BTreeSet<i64>,
    acked: i64,
    pending_key: Option<Vec<u8>>,
    current_key: Option<Vec<u8>>,
    key_serial: u64,
}

struct Grant {
    status: &'static str,
    claimed_at: Option<OffsetDateTime>,
    confirmed_at: Option<OffsetDateTime>,
    departed_at: Option<OffsetDateTime>,
    last_event: OffsetDateTime,
}

struct State {
    /// Signs every issued certificate: the CA's subject and key.
    ca_issuer: Issuer<'static, KeyPair>,
    ca_cert: rcgen::Certificate,
    registrations: HashMap<String, Registration>,
    stations: HashMap<String, Station>,
    /// By SHA-256 of the client certificate's DER, hex.
    certs: HashMap<String, Cert>,
    offset: Duration,
    directory_key: SigningKey,
    /// Answer every request with this instead.
    canned: Option<Canned>,
    /// Requests that reached `handle`.
    requests: u32,
    /// Registration requests in the current window, all from one source
    /// (every client here is 127.0.0.1): when the window began, and how many.
    registration_window: Option<(OffsetDateTime, u32)>,
}

#[derive(Clone)]
struct Canned {
    status: u16,
    headers: Vec<(&'static str, &'static str)>,
    body: Value,
}

impl State {
    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::now_utc() + self.offset
    }

    fn ca_pem(&self) -> String {
        self.ca_cert.pem()
    }

    fn ca_sha(&self) -> String {
        hex(&sha256(self.ca_cert.der()))
    }

    /// Sign `csr` for `call_sign`, valid 365 days from now.
    fn issue(&mut self, csr: CertificateSigningRequestParams, call_sign: &str) -> (String, String) {
        let key_sha = hex(&sha256(csr.public_key.der_bytes()));
        let mut params = CertificateParams::default();
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, call_sign);
        params.distinguished_name = dn;
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let serial = random_hex(16);
        params.serial_number = Some(SerialNumber::from_slice(
            &(0..16)
                .map(|i| u8::from_str_radix(&serial[2 * i..2 * i + 2], 16).unwrap())
                .collect::<Vec<_>>(),
        ));
        let real_now = OffsetDateTime::now_utc();
        params.not_before = real_now - Duration::hours(1);
        let not_after = self.now() + Duration::days(365);
        params.not_after = not_after.max(real_now + Duration::days(1));
        let cert = params.signed_by(&csr.public_key, &self.ca_issuer).unwrap();
        let sha = hex(&sha256(cert.der()));
        self.certs.insert(
            sha,
            Cert {
                call_sign: call_sign.to_string(),
                serial: serial.clone(),
                not_after,
                revoked: false,
                key_sha: key_sha.into_bytes(),
                predecessor: None,
                renewals: Vec::new(),
            },
        );
        (cert.pem(), serial)
    }

    /// The Station behind a client certificate, as the Wharf checks it on
    /// every request.
    fn identify(&mut self, cert_sha: Option<&str>) -> Result<String, Response> {
        let Some(sha) = cert_sha else {
            return Err(error(401, "client certificate required"));
        };
        let now = self.now();
        let refused = || error(403, "certificate not registered or revoked");
        let Some(cert) = self.certs.get(sha) else {
            return Err(refused());
        };
        if cert.revoked || cert.not_after <= now {
            return Err(refused());
        }
        let call_sign = cert.call_sign.clone();
        if !self.stations.get(&call_sign).is_some_and(|s| s.enabled) {
            return Err(refused());
        }
        // First use of a renewed certificate retires its predecessor.
        if let Some(old) = self.certs.get_mut(sha).and_then(|c| c.predecessor.take()) {
            if let Some(c) = self.certs.get_mut(&old) {
                c.revoked = true;
            }
        }
        Ok(call_sign)
    }

    fn handle(&mut self, method: &str, path: &str, req: &Request) -> Response {
        self.requests += 1;
        if let Some(c) = &self.canned {
            let mut r = reply(c.status, c.body.clone());
            r.headers = c.headers.clone();
            return r;
        }
        let cert = req.cert_sha.as_deref();
        match (method, path) {
            ("GET", "/healthz") => Response {
                status: 200,
                headers: vec![],
                body: "ok".into(),
                json: false,
            },
            ("POST", "/v0/stations/registrations") => self.register(req),
            ("GET", p) if p.starts_with("/v0/stations/registrations/") => {
                self.poll(&p["/v0/stations/registrations/".len()..], req)
            }
            _ => {
                let call_sign = match self.identify(cert) {
                    Ok(c) => c,
                    Err(r) => return r,
                };
                match (method, path) {
                    ("GET", "/v0/station/whoami") => self.whoami(cert.unwrap()),
                    ("POST", "/v0/station/certificate/renew") => self.renew(cert.unwrap(), req),
                    ("POST", "/v0/station/grant-events") => self.grant_event(&call_sign, req),
                    ("GET", "/v0/station/grants") => self.grants(&call_sign),
                    ("POST", "/v0/station/telemetry") => self.telemetry(&call_sign, req),
                    ("PUT", "/v0/station/keys/sealing") => self.submit_key(&call_sign, req),
                    ("GET", "/v0/station/key-directory") => self.directory(),
                    _ => error(404, "not found"),
                }
            }
        }
    }

    fn register(&mut self, req: &Request) -> Response {
        let (Some(call_sign), Some(csr_pem)) =
            (req.body["call_sign"].as_str(), req.body["csr_pem"].as_str())
        else {
            return error(422, "call_sign and csr_pem are required");
        };
        let now = self.now();
        let window = match self.registration_window {
            Some((start, n)) if now - start < REGISTRATION_WINDOW => (start, n),
            _ => (now, 0),
        };
        if window.1 >= REGISTRATIONS_PER_WINDOW {
            return rate_limited("try again later", "3600");
        }
        self.registration_window = Some((window.0, window.1 + 1));
        let Some(call_sign) = station_name(call_sign) else {
            return error(422, "not a Station name");
        };
        let call_sign = call_sign.as_str();
        if csr_pem.len() > MAX_CSR_PEM
            || CertificateSigningRequestParams::from_pem(csr_pem).is_err()
        {
            return error(422, "CSR does not parse or verify");
        }
        let pending = self
            .registrations
            .values()
            .filter(|r| r.status == "pending")
            .count();
        if pending >= MAX_PENDING_REGISTRATIONS {
            return error(503, "try again later");
        }
        let id = new_uuid();
        let token = format!("omp_{}", random_hex(32));
        let csr_sha = hex(&sha256(csr_pem.trim().as_bytes()));
        self.registrations.insert(
            id.clone(),
            Registration {
                call_sign: call_sign.to_string(),
                csr_pem: csr_pem.to_string(),
                token_sha: sha256(token.as_bytes()),
                status: "pending",
                certificate_pem: None,
            },
        );
        no_store(reply(
            202,
            json!({
                "registration_id": id, "poll_token": token, "status": "pending",
                "csr_sha256": csr_sha, "server_ca_sha256": self.ca_sha(),
                "server_ca_pem": self.ca_pem(),
            }),
        ))
    }

    fn poll(&mut self, id: &str, req: &Request) -> Response {
        let Some(token) = &req.bearer else {
            return error(401, "poll token required");
        };
        match self.registrations.get(id) {
            Some(r) if r.token_sha == sha256(token.as_bytes()) => {
                let mut body = json!({"id": id, "call_sign": r.call_sign, "status": r.status});
                if let Some(c) = &r.certificate_pem {
                    body["certificate_pem"] = json!(c);
                }
                no_store(reply(200, body))
            }
            _ => error(404, "no such registration"),
        }
    }

    fn whoami(&self, cert: &str) -> Response {
        let c = &self.certs[cert];
        reply(
            200,
            json!({
                "station_id": self.stations[&c.call_sign].id, "call_sign": c.call_sign,
                "certificate_serial": c.serial, "certificate_not_after": rfc3339(c.not_after),
            }),
        )
    }

    fn renew(&mut self, cert: &str, req: &Request) -> Response {
        let now = self.now();
        let (old_not_after, serial, key_sha, call_sign) = {
            let c = &self.certs[cert];
            (
                c.not_after,
                c.serial.clone(),
                c.key_sha.clone(),
                c.call_sign.clone(),
            )
        };
        let renewable_from = old_not_after - Duration::days(90);
        if now < renewable_from {
            return reply(
                409,
                json!({"error": "not yet renewable", "renewable_from": rfc3339(renewable_from)}),
            );
        }
        let c = self.certs.get_mut(cert).unwrap();
        c.renewals.retain(|t| now - *t < Duration::days(1));
        if c.renewals.len() >= MAX_RENEWALS_PER_DAY {
            return rate_limited("try again later", "86400");
        }
        let Some(csr) = req.body["csr_pem"]
            .as_str()
            .filter(|p| p.len() <= MAX_CSR_PEM)
            .and_then(|p| CertificateSigningRequestParams::from_pem(p).ok())
        else {
            return error(422, "CSR does not parse or verify");
        };
        if hex(&sha256(csr.public_key.der_bytes())).into_bytes() == key_sha {
            c.renewals.push(now);
            return error(422, "renewal needs a new key pair");
        }
        c.renewals.push(now);
        let (pem_text, new_serial) = self.issue(csr, &call_sign);
        let new_sha = hex(&sha256(&pem_der(&pem_text).unwrap()));
        let new = self.certs.get_mut(&new_sha).unwrap();
        new.predecessor = Some(cert.to_string());
        let not_after = new.not_after;
        no_store(reply(
            200,
            json!({
                "certificate_pem": pem_text, "certificate_serial": new_serial,
                "certificate_not_before": rfc3339(now), "certificate_not_after": rfc3339(not_after),
                "previous_certificate_serial": serial,
                "previous_certificate_not_after": rfc3339(old_not_after),
            }),
        ))
    }

    fn grant_event(&mut self, call_sign: &str, req: &Request) -> Response {
        let now = self.now();
        let b = &req.body;
        let (Some(event_id), Some(account), Some(kind), Some(at)) = (
            b["event_id"]
                .as_str()
                .filter(|s| uuid::Uuid::parse_str(s).is_ok()),
            b["account"].as_str(),
            b["kind"]
                .as_str()
                .filter(|k| matches!(*k, "joined" | "departed")),
            b["occurred_at"].as_str().and_then(parse_rfc3339),
        ) else {
            return error(422, "event_id, account, kind and occurred_at are required");
        };
        if at > now + Duration::minutes(10) {
            return error(422, "occurred_at is in the future");
        }
        let st = self.stations.get_mut(call_sign).unwrap();
        let notice = json!([account, kind, rfc3339(at)]);
        if let Some((seen, result)) = st.events.get(event_id) {
            if *seen != notice {
                return error(409, "event_id reused for another notice");
            }
            return reply(200, json!({"event_id": event_id, "result": result}));
        }
        // Unconfirmed joins expire.
        st.grants.retain(|_, g| {
            g.status != "pending" || g.claimed_at.is_some_and(|c| c + JOIN_EXPIRY > now)
        });
        let result = match (st.grants.get_mut(account), kind) {
            (Some(g), _) if at <= g.last_event => "stale",
            (Some(g), "joined") if g.status == "active" => {
                g.last_event = at;
                "already_active"
            }
            (Some(g), "joined") if g.status == "pending" => {
                g.last_event = at;
                "pending_confirmation"
            }
            (_, "joined") => {
                if st.grants.values().filter(|g| g.status == "pending").count() >= MAX_PENDING_JOINS
                {
                    return rate_limited("too many unconfirmed joins", "3600");
                }
                st.grants.insert(
                    account.to_string(),
                    Grant {
                        status: "pending",
                        claimed_at: Some(now),
                        confirmed_at: None,
                        departed_at: None,
                        last_event: at,
                    },
                );
                "pending_confirmation"
            }
            (Some(g), _) if g.status == "active" || g.status == "pending" => {
                g.last_event = at;
                g.status = if g.confirmed_at.is_some() {
                    "departed"
                } else {
                    "gone"
                };
                g.departed_at = Some(now);
                "departed"
            }
            _ => "not_on_station",
        };
        st.grants.retain(|_, g| g.status != "gone");
        st.events.insert(event_id.to_string(), (notice, result));
        reply(200, json!({"event_id": event_id, "result": result}))
    }

    fn grants(&self, call_sign: &str) -> Response {
        let st = &self.stations[call_sign];
        let mut names: Vec<_> = st.grants.keys().collect();
        names.sort();
        let t = |o: Option<OffsetDateTime>| o.map(rfc3339);
        let list: Vec<Value> = names
            .into_iter()
            .map(|a| (a, &st.grants[a]))
            .filter(|(_, g)| g.confirmed_at.is_some())
            .map(|(a, g)| {
                json!({"account": a, "call_sign": call_sign, "status": g.status,
                       "claimed_at": t(g.claimed_at), "confirmed_at": t(g.confirmed_at),
                       "departed_at": t(g.departed_at)})
            })
            .collect();
        reply(200, Value::Array(list))
    }

    fn telemetry(&mut self, call_sign: &str, req: &Request) -> Response {
        let st = self.stations.get_mut(call_sign).unwrap();
        let Some(events) = req.body["events"].as_array() else {
            return error(422, "events is required");
        };
        if events.is_empty() || events.len() > 500 {
            return error(422, "send 1 to 500 events");
        }
        let mut seqs = Vec::new();
        for e in events {
            let Some(seq) = e["seq"].as_i64().filter(|s| *s >= 1) else {
                return error(422, "seq out of range");
            };
            let kind_ok = e["kind"].as_str().is_some_and(valid_kind);
            let at_ok = e["occurred_at"].as_str().and_then(parse_rfc3339).is_some();
            let data_ok = e["data"].is_object() && e["data"].to_string().len() <= 4096;
            if !kind_ok || !at_ok || !data_ok {
                return error(422, &format!("bad event {seq}"));
            }
            seqs.push(seq);
        }
        let (mut accepted, mut duplicates) = (0, 0);
        for s in seqs {
            if s <= st.acked || !st.telemetry.insert(s) {
                duplicates += 1;
            } else {
                accepted += 1;
            }
        }
        while st.telemetry.remove(&(st.acked + 1)) {
            st.acked += 1;
        }
        reply(
            200,
            json!({"accepted": accepted, "duplicates": duplicates, "acked_through": st.acked}),
        )
    }

    fn submit_key(&mut self, call_sign: &str, req: &Request) -> Response {
        let key = req.body["public_key"].as_str().and_then(unb64url);
        let Some(key) = key
            .filter(|k| req.body["alg"] == "x25519" && k.len() == 32 && k.iter().any(|b| *b != 0))
        else {
            return error(422, "need an x25519 public key, 32 bytes, base64url");
        };
        let st = self.stations.get_mut(call_sign).unwrap();
        if st.current_key.as_ref() == Some(&key) {
            st.pending_key = None;
            return reply(200, json!({"status": "current"}));
        }
        st.pending_key = Some(key);
        reply(202, json!({"status": "pending"}))
    }

    fn directory(&self) -> Response {
        let key_id = hex(&sha256(self.directory_key.verifying_key().as_bytes())[..16]);
        let mut names: Vec<_> = self.stations.keys().collect();
        names.sort();
        let records: Vec<Value> = names
            .into_iter()
            .filter_map(|n| {
                let st = &self.stations[n];
                let key = st.current_key.as_ref()?;
                let record = json!({
                    "format": "oceanmail-station-key-record", "v": 1, "kind": "key",
                    "call_sign": n, "serial": st.key_serial,
                    "key_id": hex(&sha256(key)[..16]),
                    "sealing_key": {"alg": "x25519", "public_key": b64url(key)},
                    "tls_cert_sha256": "ab".repeat(32), "ocp_link_key": null,
                    "issued_at": "2026-12-28T00:00:00Z", "not_before": "2026-12-28T00:00:00Z",
                    "not_after": "2027-12-28T00:00:00Z", "directory_key_id": key_id,
                })
                .to_string();
                let mut signed = b"OceanMail station key record v1\0".to_vec();
                signed.extend_from_slice(record.as_bytes());
                let sig = self.directory_key.sign(&signed);
                Some(json!({"record": b64url(record.as_bytes()),
                            "signature": b64url(&sig.to_bytes()), "directory_key_id": key_id}))
            })
            .collect();
        let mut r = reply(200, json!({ "records": records }));
        r.headers.push(("cache-control", "no-cache"));
        r
    }

    // Operator commands.

    fn approve(&mut self, id: &str) {
        let r = self.registrations.get_mut(id).expect("registration");
        assert_eq!(r.status, "pending");
        let (call_sign, csr_pem) = (r.call_sign.clone(), r.csr_pem.clone());
        let csr = CertificateSigningRequestParams::from_pem(&csr_pem).unwrap();
        // Replaced hardware keeps the Station and revokes its old certificates.
        for c in self.certs.values_mut().filter(|c| c.call_sign == call_sign) {
            c.revoked = true;
        }
        self.stations
            .entry(call_sign.clone())
            .or_insert_with(|| Station {
                id: new_uuid(),
                enabled: true,
                grants: HashMap::new(),
                events: HashMap::new(),
                telemetry: BTreeSet::new(),
                acked: 0,
                pending_key: None,
                current_key: None,
                key_serial: 0,
            });
        let (pem_text, _) = self.issue(csr, &call_sign);
        let r = self.registrations.get_mut(id).unwrap();
        r.status = "approved";
        r.certificate_pem = Some(pem_text);
    }

    /// State a scenario starts from, put in directly rather than by many
    /// requests: `pending_registrations` (`count` more waiting requests,
    /// not counted by the rate limit) and `pending_joins` (`count`
    /// unconfirmed joins on `call_sign`).
    fn setup(&mut self, step: &Value) {
        let count = step["count"].as_u64().unwrap();
        match step["setup"].as_str().unwrap() {
            "pending_registrations" => {
                for i in 0..count {
                    self.registrations.insert(
                        new_uuid(),
                        Registration {
                            call_sign: format!("wdx{i}"),
                            csr_pem: String::new(),
                            token_sha: Vec::new(),
                            status: "pending",
                            certificate_pem: None,
                        },
                    );
                }
            }
            "pending_joins" => {
                let now = self.now();
                let st = self
                    .stations
                    .get_mut(step["call_sign"].as_str().unwrap())
                    .unwrap();
                for i in 0..count {
                    st.grants.insert(
                        format!("crew{i}"),
                        Grant {
                            status: "pending",
                            claimed_at: Some(now),
                            confirmed_at: None,
                            departed_at: None,
                            last_event: now,
                        },
                    );
                }
            }
            other => panic!("unknown setup step {other}"),
        }
    }

    fn operator(&mut self, step: &Value) {
        let s = |k: &str| step[k].as_str().unwrap().to_string();
        match step["operator"].as_str().unwrap() {
            "approve" => self.approve(&s("registration")),
            "reject" => {
                self.registrations
                    .get_mut(&s("registration"))
                    .unwrap()
                    .status = "rejected";
            }
            "revoke" => {
                let cs = s("call_sign");
                for c in self.certs.values_mut().filter(|c| c.call_sign == cs) {
                    c.revoked = true;
                }
            }
            "disable" => self.stations.get_mut(&s("call_sign")).unwrap().enabled = false,
            "enable" => self.stations.get_mut(&s("call_sign")).unwrap().enabled = true,
            "advance_days" => self.offset += Duration::days(step["days"].as_i64().unwrap()),
            "advance_hours" => self.offset += Duration::hours(step["hours"].as_i64().unwrap()),
            "confirm" => {
                let now = self.now();
                let st = self.stations.get_mut(&s("call_sign")).unwrap();
                let g = st.grants.get_mut(&s("account")).unwrap();
                g.status = "active";
                g.confirmed_at = Some(now);
            }
            "sign_key" => {
                let st = self.stations.get_mut(&s("call_sign")).unwrap();
                if let Some(k) = st.pending_key.take() {
                    st.current_key = Some(k);
                }
                st.key_serial += 1;
            }
            other => panic!("unknown operator step {other}"),
        }
    }
}

/// A Station name as the Wharf takes it (ADR-011, server
/// `accounts/names.rs` `AccountName::vessel` at `23e0141`), normalized:
/// trimmed and lowercased, 1 to 32 of `a-z 0-9 . - _`, starting and ending
/// with a letter or digit, no two separators in a row, not reserved, and a
/// call sign, a four-letter ship call or an interim Grid name.
fn station_name(raw: &str) -> Option<String> {
    const RESERVED: &[&str] = &[
        "abuse",
        "admin",
        "administrator",
        "hostmaster",
        "mailer-daemon",
        "noc",
        "noreply",
        "no-reply",
        "postmaster",
        "root",
        "security",
        "ship",
        "support",
        "webmaster",
    ];
    let n = raw.trim().to_ascii_lowercase();
    let alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let sep = |c: u8| matches!(c, b'.' | b'-' | b'_');
    let b = n.as_bytes();
    let syntax = (1..=32).contains(&b.len())
        && b.iter().all(|&c| alnum(c) || sep(c))
        && alnum(b[0])
        && alnum(b[b.len() - 1])
        && !b.windows(2).any(|w| sep(w[0]) && sep(w[1]))
        && !RESERVED.contains(&n.as_str());
    // ITU-style call sign: 3 to 7 letters and digits, a digit at index 1 to
    // 3 after a prefix with a letter, and at least one character after it.
    let call_sign = (3..=7).contains(&b.len())
        && b.iter().all(u8::is_ascii_alphanumeric)
        && (1..=3).any(|i| {
            i + 1 < b.len() && b[i].is_ascii_digit() && b[..i].iter().any(u8::is_ascii_alphabetic)
        });
    let ship_call = b.len() == 4 && b.iter().all(u8::is_ascii_lowercase);
    let grid = n.rsplit_once('-').is_some_and(|(boat, suffix)| {
        const SAFE: &[u8] = b"abcdefghjkmnpqrstuvwxyz23456789";
        !boat.is_empty()
            && boat.bytes().all(alnum)
            && suffix.len() == 4
            && suffix.bytes().all(|c| SAFE.contains(&c))
    });
    (syntax && (call_sign || ship_call || grid)).then_some(n)
}

fn valid_kind(k: &str) -> bool {
    let b = k.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'.'))
}

// ----------------------------------------------------- HTTP over mutual TLS

struct Request {
    body: Value,
    bearer: Option<String>,
    cert_sha: Option<String>,
}

struct Mock {
    addr: SocketAddr,
    state: Arc<Mutex<State>>,
}

impl Mock {
    fn url(&self) -> WharfUrl {
        WharfUrl::parse(&format!("https://{}", self.addr)).unwrap()
    }
}

async fn start_mock() -> Mock {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let ca_key = KeyPair::generate().unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "mock Wharf Station CA");
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let ca_issuer = Issuer::new(ca_params, ca_key);

    let server_key = KeyPair::generate().unwrap();
    let mut sp = CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    sp.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let server_cert = sp.signed_by(&server_key, &ca_issuer).unwrap();

    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca_cert.der().clone()).unwrap();
    // Explicit provider (rustls 0.23.49 deprecates the default-provider builders).
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        provider.clone(),
    )
    .allow_unauthenticated()
    .build()
    .unwrap();
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            vec![server_cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(server_key.serialize_der())),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).unwrap();
    let state = Arc::new(Mutex::new(State {
        ca_issuer,
        ca_cert,
        registrations: HashMap::new(),
        stations: HashMap::new(),
        certs: HashMap::new(),
        offset: Duration::ZERO,
        directory_key: SigningKey::from_bytes(&seed),
        canned: None,
        requests: 0,
        registration_window: None,
    }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let st = state.clone();
    tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            let st = st.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    return;
                };
                let cert_sha = tls
                    .get_ref()
                    .1
                    .peer_certificates()
                    .and_then(|c| c.first())
                    .map(|c| hex(&sha256(c)));
                let Some((method, path, headers, body)) = read_http(&mut tls).await else {
                    return;
                };
                let bearer = headers
                    .get("authorization")
                    .and_then(|v| v.split_once(' '))
                    .filter(|(s, _)| s.eq_ignore_ascii_case("bearer"))
                    .map(|(_, t)| t.trim().to_string());
                let limit = body_limit(&path);
                if body.len() > limit {
                    let too_large = reply(
                        413,
                        json!({"error": format!("the body is over {limit} bytes"), "limit_bytes": limit}),
                    );
                    st.lock().unwrap().requests += 1;
                    let _ = write_response(&mut tls, &too_large).await;
                    return;
                }
                let body = if body.is_empty() {
                    Value::Null
                } else {
                    match serde_json::from_slice(&body) {
                        Ok(v) => v,
                        Err(_) => {
                            let _ = write_response(&mut tls, &error(400, "bad JSON")).await;
                            return;
                        }
                    }
                };
                let req = Request {
                    body,
                    bearer,
                    cert_sha,
                };
                let resp = st.lock().unwrap().handle(&method, &path, &req);
                let _ = write_response(&mut tls, &resp).await;
            });
        }
    });
    Mock { addr, state }
}

type Head = (String, String, HashMap<String, String>, Vec<u8>);

async fn read_http<S: AsyncReadExt + Unpin>(s: &mut S) -> Option<Head> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 || buf.len() > 64 * 1024 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8(buf[..end].to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let first: Vec<_> = lines.next()?.split(' ').collect();
    let headers: HashMap<String, String> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let len: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = buf[end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((
        first.first()?.to_string(),
        first.get(1)?.to_string(),
        headers,
        body,
    ))
}

async fn write_response<S: AsyncWriteExt + Unpin>(s: &mut S, r: &Response) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} X\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        r.status,
        if r.json {
            "application/json"
        } else {
            "text/plain"
        },
        r.body.len()
    );
    for (k, v) in &r.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).await?;
    s.write_all(r.body.as_bytes()).await?;
    s.shutdown().await
}

// ------------------------------------------------------------- the client

/// A Station's side: its keys, the certificates it was given, and the
/// values the vectors captured.
struct Client {
    url: WharfUrl,
    ca_pem: String,
    keys: HashMap<String, KeyPair>,
    /// PEM, by key slot.
    certs: HashMap<String, String>,
    caps: Map<String, Value>,
}

type Answer = Result<wharf_client::Answer, WharfError>;

impl Client {
    fn key(&mut self, slot: &str) -> &KeyPair {
        self.keys
            .entry(slot.to_string())
            .or_insert_with(|| KeyPair::generate().unwrap())
    }

    fn csr(&mut self, slot: &str) -> String {
        let key = self.key(slot);
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "station");
        params.serialize_request(key).unwrap().pem().unwrap()
    }

    /// Fill `{name}` from the captures, `<csr:slot>` with a fresh CSR and
    /// `<pad:N>` with `N` spaces. A CSR may be padded: `<csr:slot><pad:N>`.
    fn fill(&mut self, v: &Value) -> Value {
        match v {
            Value::String(s) => {
                let (s, pad) = match s.rsplit_once("<pad:") {
                    Some((head, n)) => {
                        let n: usize = n.strip_suffix('>').unwrap().parse().unwrap();
                        (head.to_string(), " ".repeat(n))
                    }
                    None => (s.clone(), String::new()),
                };
                if let Some(slot) = s.strip_prefix("<csr:").and_then(|r| r.strip_suffix('>')) {
                    return json!(self.csr(slot) + &pad);
                }
                let s = &(s + &pad);
                let mut out = s.clone();
                for (k, cap) in &self.caps {
                    let pat = format!("{{{k}}}");
                    if out == pat {
                        return cap.clone();
                    }
                    if let Some(c) = cap.as_str() {
                        out = out.replace(&pat, c);
                    }
                }
                json!(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| self.fill(x)).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, x)| (k.clone(), self.fill(x))).collect())
            }
            other => other.clone(),
        }
    }

    /// Send through the Station's own client (`src/wharf_client`): its TLS,
    /// its HTTP and its CA pin.
    async fn send(&mut self, who: Option<&str>, req: &Value) -> Answer {
        let identity = match who {
            None => None,
            Some("foreign") => Some(foreign_identity()),
            Some(slot) => {
                let cert = self.certs.get(slot).expect("certificate for slot");
                Some(Identity::from_pem(cert, &self.keys[slot].serialize_pem()).unwrap())
            }
        };
        let link = Link::new(&self.url, &self.ca_pem, identity).unwrap();
        let req = self.fill(req);
        link.send(
            req["method"].as_str().unwrap(),
            req["path"].as_str().unwrap(),
            req["bearer"].as_str(),
            req.get("body"),
        )
        .await
    }
}

fn foreign_identity() -> Identity {
    let ca_key = KeyPair::generate().unwrap();
    let mut cp = CertificateParams::default();
    cp.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = Issuer::new(cp, ca_key);
    let key = KeyPair::generate().unwrap();
    let mut p = CertificateParams::default();
    p.distinguished_name.push(DnType::CommonName, "wdx1234");
    p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let cert = p.signed_by(&key, &ca).unwrap();
    Identity::from_pem(&cert.pem(), &key.serialize_pem()).unwrap()
}

// ------------------------------------------------------------ the matcher

/// Does `got` match the vector's `want`? Placeholders `<kind>` or
/// `<kind as name>` match by shape and capture; `{name}` must equal a
/// capture; everything else is exact. Objects must have the same keys.
fn matches(want: &Value, got: &Value, client: &mut Client, at: &str) -> Result<(), String> {
    match (want, got) {
        (Value::String(w), _) if w.starts_with('<') && w.ends_with('>') => {
            let inner = &w[1..w.len() - 1];
            let (kind, name) = match inner.split_once(" as ") {
                Some((k, n)) => (k, Some(n)),
                None => (inner, None),
            };
            let s = got.as_str().ok_or(format!("{at}: want {w}, got {got}"))?;
            let ok = match kind {
                "text" => !s.is_empty(),
                "uuid" => uuid::Uuid::parse_str(s).is_ok(),
                "token" => s.len() >= 32,
                "hex" => !s.is_empty() && s.bytes().all(|c| c.is_ascii_hexdigit()),
                "hex64" => s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()),
                "hex32" => s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit()),
                "rfc3339" => parse_rfc3339(s).is_some(),
                "base64url" => unb64url(s).is_some_and(|b| !b.is_empty()),
                "base64url:64" => unb64url(s).is_some_and(|b| b.len() == 64),
                "pem:ca" | "pem:certificate" => pem::parse(s)
                    .is_ok_and(|p| p.tag() == "CERTIFICATE" && !p.contents().is_empty()),
                other => return Err(format!("{at}: unknown placeholder {other}")),
            };
            if !ok {
                return Err(format!("{at}: {got} is not a {kind}"));
            }
            if let Some(n) = name {
                if kind == "pem:certificate" {
                    client.certs.insert(n.to_string(), s.to_string());
                }
                client.caps.insert(n.to_string(), got.clone());
            }
            Ok(())
        }
        (Value::String(w), _) if w.starts_with('{') && w.ends_with('}') => {
            let cap = client
                .caps
                .get(&w[1..w.len() - 1])
                .ok_or(format!("{at}: no {w}"))?;
            (cap == got)
                .then_some(())
                .ok_or(format!("{at}: want {w} = {cap}, got {got}"))
        }
        (Value::Object(w), Value::Object(g)) => {
            let wk: BTreeSet<_> = w.keys().collect();
            let gk: BTreeSet<_> = g.keys().collect();
            if wk != gk {
                return Err(format!("{at}: keys {wk:?}, got {gk:?}"));
            }
            for (k, v) in w {
                matches(v, &g[k], client, &format!("{at}.{k}"))?;
            }
            Ok(())
        }
        (Value::Array(w), Value::Array(g)) if w.len() == g.len() => {
            for (i, (a, b)) in w.iter().zip(g).enumerate() {
                matches(a, b, client, &format!("{at}[{i}]"))?;
            }
            Ok(())
        }
        _ => (want == got)
            .then_some(())
            .ok_or(format!("{at}: want {want}, got {got}")),
    }
}

// ------------------------------------------------------------- the runner

async fn run_vectors(file: &str) {
    let path = format!("{}/tests/vectors/wharf/{file}", env!("CARGO_MANIFEST_DIR"));
    let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mock = start_mock().await;
    let mut client = Client {
        url: mock.url(),
        ca_pem: mock.state.lock().unwrap().ca_pem(),
        keys: HashMap::new(),
        certs: HashMap::new(),
        caps: Map::new(),
    };
    for (i, step) in doc["steps"].as_array().unwrap().iter().enumerate() {
        let at = format!(
            "{file} step {i} ({})",
            step["name"].as_str().unwrap_or("unnamed")
        );
        if step.get("operator").is_some() {
            let filled = client.fill(step);
            mock.state.lock().unwrap().operator(&filled);
            continue;
        }
        if step["setup"] == "register" {
            register(&mut client, &mock, step).await;
            continue;
        }
        if step.get("setup").is_some() {
            mock.state.lock().unwrap().setup(step);
            continue;
        }
        let who = step["as"].as_str();
        let answer = client.send(who, &step["request"]).await;
        let want = &step["response"];
        match answer {
            // The refusal can be cut off by the closing connection.
            Err(WharfError::Tls(why) | WharfError::Transport(why)) => {
                assert_eq!(want["tls"], "refused", "{at}: {why}");
            }
            Err(other) => panic!("{at}: {other}"),
            Ok(answer) => {
                let (status, body) = (answer.status, &answer.body);
                assert!(
                    want.get("tls").is_none(),
                    "{at}: TLS was not refused ({status})"
                );
                assert_eq!(
                    Some(u64::from(status)),
                    want["status"].as_u64(),
                    "{at}: {}",
                    String::from_utf8_lossy(body)
                );
                if let Some(h) = want.get("headers").and_then(Value::as_object) {
                    for (k, v) in h {
                        assert_eq!(answer.header(k), v.as_str(), "{at}: {k}");
                    }
                }
                if let Some(t) = want.get("text") {
                    assert_eq!(t.as_str(), std::str::from_utf8(body).ok(), "{at}");
                } else if let Some(wb) = want.get("body") {
                    let got: Value = serde_json::from_slice(body)
                        .unwrap_or_else(|e| panic!("{at}: not JSON ({e})"));
                    if let Err(e) = matches(wb, &got, &mut client, &at) {
                        panic!("{e}");
                    }
                }
            }
        }
    }
    // The pinned CA is the CA the TLS chain uses.
    if let (Some(sha), Some(pem_text)) = (client.caps.get("ca_sha"), client.caps.get("ca_pem")) {
        let der = pem_der(pem_text.as_str().unwrap()).unwrap();
        assert_eq!(sha.as_str().unwrap(), hex(&sha256(&der)));
        assert_eq!(der, pem_der(&client.ca_pem).unwrap());
    }
}

/// `{"setup": "register"}`: register `call_sign` with key `key`, approve it,
/// and keep the certificate, as the registration vectors do step by step.
async fn register(client: &mut Client, mock: &Mock, step: &Value) {
    let slot = step["key"].as_str().unwrap();
    let req = json!({"method": "POST", "path": "/v0/stations/registrations",
                     "body": {"call_sign": step["call_sign"], "csr_pem": format!("<csr:{slot}>")}});
    let answer = client.send(None, &req).await.unwrap();
    assert_eq!(answer.status, 202, "setup registration");
    let r: Value = serde_json::from_slice(&answer.body).unwrap();
    let id = r["registration_id"].as_str().unwrap();
    mock.state.lock().unwrap().approve(id);
    let poll = json!({"method": "GET", "path": format!("/v0/stations/registrations/{id}"),
                      "bearer": r["poll_token"]});
    let answer = client.send(None, &poll).await.unwrap();
    assert_eq!(answer.status, 200, "setup poll");
    let p: Value = serde_json::from_slice(&answer.body).unwrap();
    client.certs.insert(
        slot.to_string(),
        p["certificate_pem"].as_str().unwrap().to_string(),
    );
}

#[tokio::test]
async fn registration_limit_vectors() {
    run_vectors("registration_limits.json").await;
}

#[tokio::test]
async fn station_limit_vectors() {
    run_vectors("station_limits.json").await;
}

#[tokio::test]
async fn transport_vectors() {
    run_vectors("transport.json").await;
}

#[tokio::test]
async fn registration_vectors() {
    run_vectors("registration.json").await;
}

#[tokio::test]
async fn identity_vectors() {
    run_vectors("identity.json").await;
}

#[tokio::test]
async fn grants_vectors() {
    run_vectors("grants.json").await;
}

#[tokio::test]
async fn telemetry_vectors() {
    run_vectors("telemetry.json").await;
}

#[tokio::test]
async fn keys_vectors() {
    run_vectors("keys.json").await;
}

/// Every vector file has a test above, so a new file is not silently skipped.
#[test]
fn every_vector_file_runs() {
    let dir = format!("{}/tests/vectors/wharf", env!("CARGO_MANIFEST_DIR"));
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    files.sort();
    assert_eq!(
        files,
        [
            "grants.json",
            "identity.json",
            "keys.json",
            "registration.json",
            "registration_limits.json",
            "station_limits.json",
            "telemetry.json",
            "transport.json"
        ]
    );
}

#[test]
fn base64url_round_trips() {
    for n in 0..70 {
        let b: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
        assert_eq!(unb64url(&b64url(&b)), Some(b));
    }
    assert_eq!(b64url(&[0xff; 32]).len(), 43);
}

// ------------------------------- the client's own flow (station #808)

/// A Station's state file in a directory of its own.
struct Boat {
    dir: std::path::PathBuf,
}

const NOW: i64 = 1_800_000_000;

impl Boat {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("wharf-client-{}", new_uuid()));
        std::fs::create_dir(&dir).unwrap();
        Self { dir }
    }
    fn store(&self) -> WharfStore {
        WharfStore::new(self.dir.join("wharf.json"))
    }
    fn client(&self) -> WharfClient {
        WharfClient::new(self.store())
    }
    fn file(&self) -> Option<String> {
        std::fs::read_to_string(self.dir.join("wharf.json")).ok()
    }
    async fn register(&self, mock: &Mock) -> Result<wharf_client::Requested, WharfError> {
        let sha = mock.state.lock().unwrap().ca_sha();
        self.client()
            .register(&mock.url(), "wdx1234", &sha, false, NOW)
            .await
    }
    /// Registered, approved and in use.
    async fn joined(mock: &Mock) -> (Self, wharf_client::Whoami) {
        let boat = Self::new();
        let id = boat.register(mock).await.unwrap().registration_id;
        mock.state.lock().unwrap().approve(&id);
        match boat.client().poll().await.unwrap() {
            Standing::Approved(who) => (boat, who),
            other => panic!("{other:?}"),
        }
    }
}

impl Drop for Boat {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn answer_with(mock: &Mock, canned: Option<Canned>) {
    mock.state.lock().unwrap().canned = canned;
}

fn requests(mock: &Mock) -> u32 {
    mock.state.lock().unwrap().requests
}

#[tokio::test]
async fn a_station_registers_waits_and_is_approved() {
    let mock = start_mock().await;
    let boat = Boat::new();
    // A name the Wharf would refuse is refused here; nothing is sent.
    let sha = mock.state.lock().unwrap().ca_sha();
    let bad = boat
        .client()
        .register(&mock.url(), "boat1", &sha, false, NOW)
        .await;
    assert!(
        matches!(&bad, Err(WharfError::Local(why)) if why.contains("boat1")),
        "{bad:?}"
    );
    assert_eq!(requests(&mock), 0);
    let requested = boat.register(&mock).await.unwrap();
    {
        // The operator compares this with what the Wharf shows.
        let state = mock.state.lock().unwrap();
        let csr = &state.registrations[&requested.registration_id].csr_pem;
        assert_eq!(requested.csr_sha256, hex(&sha256(csr.trim().as_bytes())));
    }
    assert_eq!(
        boat.client().poll().await.unwrap(),
        Standing::Pending(requested.clone())
    );
    // A second request needs --replace, and none is sent.
    let before = requests(&mock);
    let again = boat.register(&mock).await;
    assert!(matches!(again, Err(WharfError::Local(_))), "{again:?}");
    assert_eq!(requests(&mock), before);

    mock.state
        .lock()
        .unwrap()
        .approve(&requested.registration_id);
    let Standing::Approved(who) = boat.client().poll().await.unwrap() else {
        panic!("not approved");
    };
    assert_eq!(who.call_sign, "wdx1234");
    assert_eq!(boat.client().whoami().await.unwrap(), who);
    // The poll token is gone with the request.
    assert!(boat.store().load().unwrap().pending.is_none());
}

#[tokio::test]
async fn a_rejected_or_forgotten_registration_is_dropped() {
    let mock = start_mock().await;
    let boat = Boat::new();
    let id = boat.register(&mock).await.unwrap().registration_id;
    mock.state
        .lock()
        .unwrap()
        .operator(&json!({"operator": "reject", "registration": id}));
    assert_eq!(boat.client().poll().await.unwrap(), Standing::Rejected);
    let none = boat.client().poll().await;
    assert!(matches!(none, Err(WharfError::Local(_))), "{none:?}");

    boat.register(&mock).await.unwrap();
    mock.state.lock().unwrap().registrations.clear();
    let gone = boat.client().poll().await;
    assert!(
        matches!(gone, Err(WharfError::Refused { status: 404, .. })),
        "{gone:?}"
    );
    boat.register(&mock).await.unwrap();
}

/// Neither a Wharf with another CA, nor one that repeats the right CA
/// without holding a certificate from it, gets anything saved.
#[tokio::test]
async fn registration_trusts_only_the_ca_the_operator_named() {
    let (real, impostor) = (start_mock().await, start_mock().await);
    let real_sha = real.state.lock().unwrap().ca_sha();
    let boat = Boat::new();
    let refused = boat
        .client()
        .register(&impostor.url(), "wdx1234", &real_sha, false, NOW)
        .await;
    assert!(
        matches!(&refused, Err(WharfError::Untrusted(why)) if why.contains("fingerprint")),
        "{refused:?}"
    );
    let ca_pem = real.state.lock().unwrap().ca_pem();
    let relayed = json!({
        "registration_id": new_uuid(), "poll_token": "omp_relayed", "status": "pending",
        "csr_sha256": "0".repeat(64), "server_ca_sha256": real_sha, "server_ca_pem": ca_pem,
    });
    let canned = Canned {
        status: 202,
        headers: vec![],
        body: relayed,
    };
    answer_with(&impostor, Some(canned.clone()));
    let refused = boat
        .client()
        .register(&impostor.url(), "wdx1234", &real_sha, false, NOW)
        .await;
    assert!(
        matches!(&refused, Err(WharfError::Untrusted(why)) if why.contains("its certificate")),
        "{refused:?}"
    );
    // The right Wharf, but the CSR it names is not the one sent.
    answer_with(&real, Some(canned));
    let refused = boat.register(&real).await;
    assert!(
        matches!(refused, Err(WharfError::Protocol(_))),
        "{refused:?}"
    );
    assert_eq!(boat.file(), None);
}

#[tokio::test]
async fn an_approval_with_the_wrong_certificate_is_not_taken() {
    let mock = start_mock().await;
    let boat = Boat::new();
    let id = boat.register(&mock).await.unwrap().registration_id;
    let before = boat.file();
    let approved = |pem: String| Canned {
        status: 200,
        headers: vec![],
        body: json!({"id": id, "call_sign": "wdx1234", "status": "approved", "certificate_pem": pem}),
    };
    // Signed by the right CA, for another key.
    let other = Boat::joined(&mock).await.0.store().load().unwrap();
    let ca_pem = mock.state.lock().unwrap().ca_pem();
    for pem in [other.current.unwrap().certificate_pem, ca_pem, "x".into()] {
        answer_with(&mock, Some(approved(pem)));
        let got = boat.client().poll().await;
        assert!(
            matches!(got, Err(WharfError::Untrusted(_) | WharfError::Protocol(_))),
            "{got:?}"
        );
        assert_eq!(boat.file(), before, "still waiting");
    }
}

/// The call sign binds the certificate to this Station (Helios and Athena
/// on #831): an approval for another Station is not taken, and nothing is
/// saved.
#[tokio::test]
async fn an_approval_for_another_call_sign_is_not_taken() {
    let mock = start_mock().await;
    let boat = Boat::new();
    let id = boat.register(&mock).await.unwrap().registration_id;
    let before = boat.file();
    // A real certificate for this boat's key, from the right CA.
    mock.state.lock().unwrap().approve(&id);
    let pem = mock.state.lock().unwrap().registrations[&id]
        .certificate_pem
        .clone()
        .unwrap();
    answer_with(
        &mock,
        Some(Canned {
            status: 200,
            headers: vec![],
            body: json!({"id": id, "call_sign": "wdx9999", "status": "approved", "certificate_pem": pem}),
        }),
    );
    let got = boat.client().poll().await;
    assert!(
        matches!(&got, Err(WharfError::Protocol(why)) if why.contains("approved for wdx9999, not wdx1234")),
        "{got:?}"
    );
    assert_eq!(boat.file(), before, "still waiting, nothing taken");
    // The same approval with this Station's call sign is taken.
    answer_with(&mock, None);
    assert!(matches!(
        boat.client().poll().await,
        Ok(Standing::Approved(_))
    ));
}

/// A Wharf that knows this certificate as another Station is not believed.
#[tokio::test]
async fn whoami_for_another_call_sign_is_refused() {
    let mock = start_mock().await;
    let (boat, who) = Boat::joined(&mock).await;
    let before = boat.file();
    answer_with(
        &mock,
        Some(Canned {
            status: 200,
            headers: vec![],
            body: json!({
                "station_id": who.station_id, "call_sign": "wdx9999",
                "certificate_serial": who.certificate_serial,
                "certificate_not_after": who.certificate_not_after,
            }),
        }),
    );
    let got = boat.client().whoami().await;
    assert!(
        matches!(&got, Err(WharfError::Protocol(why)) if why.contains("knows this certificate as wdx9999")),
        "{got:?}"
    );
    assert_eq!(boat.file(), before);
}

#[tokio::test]
async fn a_certificate_is_renewed_when_due_and_the_old_one_retires() {
    let mock = start_mock().await;
    let (boat, who) = Boat::joined(&mock).await;
    let early = boat.client().renew(NOW).await;
    assert!(
        matches!(&early, Err(WharfError::NotDue { renewable_from }) if parse_rfc3339(renewable_from).is_some()),
        "{early:?}"
    );
    let old = boat.store().load().unwrap().current.unwrap();
    mock.state
        .lock()
        .unwrap()
        .operator(&json!({"operator": "advance_days", "days": 300}));
    let new = boat.client().renew(NOW).await.unwrap();
    assert_eq!(new.station_id, who.station_id);
    assert_ne!(new.certificate_serial, who.certificate_serial);
    let now = boat.store().load().unwrap().current.unwrap();
    assert_ne!(now.key_pem, old.key_pem);
    // The first use of the new certificate retired the old one.
    let identity = Identity::from_pem(&old.certificate_pem, &old.key_pem).unwrap();
    let answer = Link::new(&mock.url(), &old.ca_pem, Some(identity))
        .unwrap()
        .send("GET", "/v0/station/whoami", None, None)
        .await
        .unwrap();
    assert_eq!(answer.status, 403);
}

#[tokio::test]
async fn a_renewal_that_goes_wrong_keeps_the_certificate_in_use() {
    let mock = start_mock().await;
    let (boat, who) = Boat::joined(&mock).await;
    let before = boat.file();
    let mine = boat.store().load().unwrap().current.unwrap();
    for (status, body) in [
        (503, json!(null)),
        (422, json!({"error": "CSR does not parse or verify"})),
        (200, json!({"certificate_pem": "x"})),
        // The old certificate, which is not for the new key.
        (200, json!({"certificate_pem": mine.certificate_pem})),
    ] {
        answer_with(
            &mock,
            Some(Canned {
                status,
                headers: vec![],
                body,
            }),
        );
        boat.client().renew(NOW).await.unwrap_err();
        assert_eq!(boat.file(), before);
    }
    answer_with(&mock, None);
    assert_eq!(boat.client().whoami().await.unwrap(), who);
}

/// After a 429 nothing is sent until the wait is over, also by a new
/// process on the same state file.
#[tokio::test]
async fn a_rate_limit_is_waited_out() {
    let mock = start_mock().await;
    let limited = |headers| Canned {
        status: 429,
        headers,
        body: json!({"error": "try again later"}),
    };
    let boat = Boat::new();
    let sha = mock.state.lock().unwrap().ca_sha();
    let register = |now| {
        let (client, url, sha) = (boat.client(), mock.url(), sha.clone());
        async move { client.register(&url, "wdx1234", &sha, false, now).await }
    };
    let wait = |got: Result<_, WharfError>| match got {
        Err(WharfError::RateLimited { wait }) => wait.as_secs(),
        Err(other) => panic!("{other}"),
        Ok(()) => panic!("not limited"),
    };
    answer_with(&mock, Some(limited(vec![])));
    assert_eq!(wait(register(NOW).await.map(drop)), 3600);
    answer_with(&mock, None);
    let sent = requests(&mock);
    assert_eq!(wait(register(NOW + 3599).await.map(drop)), 1);
    assert_eq!(requests(&mock), sent, "asked during the wait");
    let id = register(NOW + 3600).await.unwrap().registration_id;
    mock.state.lock().unwrap().approve(&id);
    boat.client().poll().await.unwrap();

    answer_with(&mock, Some(limited(vec![("retry-after", "120")])));
    assert_eq!(wait(boat.client().renew(NOW).await.map(drop)), 120);
    answer_with(&mock, None);
    assert_eq!(wait(boat.client().renew(NOW + 60).await.map(drop)), 60);
    let after = boat.client().renew(NOW + 120).await;
    assert!(matches!(after, Err(WharfError::NotDue { .. })), "{after:?}");
}

/// The Wharf's renewal limit answers `Retry-After: 86400`; the client keeps
/// that whole day, and no more than a day.
#[tokio::test]
async fn a_day_long_wait_is_kept() {
    let mock = start_mock().await;
    for (sent, kept) in [("86400", 86400), ("999999", 86400)] {
        // A fresh Station each time: a kept wait stops the next request.
        let (boat, _) = Boat::joined(&mock).await;
        answer_with(
            &mock,
            Some(Canned {
                status: 429,
                headers: vec![("retry-after", sent)],
                body: json!({"error": "try again later"}),
            }),
        );
        match boat.client().renew(NOW).await {
            Err(WharfError::RateLimited { wait }) => assert_eq!(wait.as_secs(), kept, "{sent}"),
            other => panic!("{other:?}"),
        }
        answer_with(&mock, None);
    }
}

#[tokio::test]
async fn replacing_a_registration_keeps_the_old_certificate_until_approval() {
    let mock = start_mock().await;
    let (boat, who) = Boat::joined(&mock).await;
    let sha = mock.state.lock().unwrap().ca_sha();
    let refused = boat.register(&mock).await;
    assert!(matches!(refused, Err(WharfError::Local(_))), "{refused:?}");
    let next = boat
        .client()
        .register(&mock.url(), "wdx1234", &sha, true, NOW)
        .await
        .unwrap();
    assert_eq!(boat.client().whoami().await.unwrap(), who);
    mock.state.lock().unwrap().approve(&next.registration_id);
    let Standing::Approved(new) = boat.client().poll().await.unwrap() else {
        panic!("not approved");
    };
    assert_eq!(new.station_id, who.station_id);
    assert_ne!(new.certificate_serial, who.certificate_serial);
}

#[tokio::test]
async fn no_wharf_at_the_address_is_a_transport_error() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    let sha = mock.state.lock().unwrap().ca_sha();
    // A port that was free a moment ago.
    let port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let nobody = WharfUrl::parse(&format!("https://127.0.0.1:{port}")).unwrap();
    let got = boat
        .client()
        .register(&nobody, "wdx1234", &sha, true, NOW)
        .await;
    assert!(matches!(got, Err(WharfError::Transport(_))), "{got:?}");
}

/// The command, as an operator runs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_operator_command() {
    let mock = start_mock().await;
    let boat = Boat::new();
    let file = boat.dir.join("wharf.json");
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_oceanmail-station-wharf"))
            .args(args)
            .arg("--state-file")
            .arg(&file)
            .output()
            .unwrap();
        let line: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        (
            out.status.code().unwrap(),
            line,
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    assert_eq!(run(&["status"]).1["state"], "not_registered");
    let (url, sha) = (mock.url().to_string(), mock.state.lock().unwrap().ca_sha());
    let (code, line, err) = run(&[
        "register",
        "--url",
        &url,
        "--call-sign",
        "wdx1234",
        "--ca-sha256",
        &sha,
    ]);
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(line["state"], "waiting_for_wharf_operator");
    assert_eq!(run(&["status"]).1, line);
    mock.state
        .lock()
        .unwrap()
        .approve(line["registration_id"].as_str().unwrap());
    assert_eq!(run(&["status"]).1["state"], "registered");
    let (code, _, err) = run(&["renew"]);
    assert_eq!(code, 75, "{err}");
    assert!(err.contains("can be renewed from"), "{err}");
    mock.state
        .lock()
        .unwrap()
        .operator(&json!({"operator": "revoke", "call_sign": "wdx1234"}));
    let (code, line, err) = run(&["status"]);
    assert_eq!((code, line), (1, Value::Null));
    assert!(err.contains("refused this (403)"), "{err}");
    assert_eq!(run(&["status", "--replace"]).0, 2);
}

// --------------------------------------- the control calls (station #813)

fn unix(text: &Value) -> i64 {
    parse_rfc3339(text.as_str().unwrap())
        .unwrap()
        .unix_timestamp()
}

/// One vector request as the typed call that a Station makes, and its
/// answer back in the contract's words. `Err` is the status the Wharf
/// refuses with, or 422 for what the client does not send at all.
async fn typed(client: &WharfClient, request: &Value) -> Result<Value, u16> {
    let body = &request["body"];
    let refused = |err: WharfError| match err {
        WharfError::Refused { status, .. } => status,
        WharfError::Local(_) => 422,
        other => panic!("{request}: {other}"),
    };
    match request["path"].as_str().unwrap() {
        "/v0/station/grant-events" => {
            let event = GrantEvent {
                event_id: body["event_id"].as_str().unwrap().parse().unwrap(),
                account: body["account"].as_str().unwrap().into(),
                change: match body["kind"].as_str().unwrap() {
                    "joined" => Change::Joined,
                    _ => Change::Departed,
                },
                occurred_at: unix(&body["occurred_at"]),
            };
            let result = client.report_grant(&event, NOW).await.map_err(refused)?;
            let result = match result {
                GrantResult::PendingConfirmation => "pending_confirmation",
                GrantResult::AlreadyActive => "already_active",
                GrantResult::Departed => "departed",
                GrantResult::NotOnStation => "not_on_station",
                GrantResult::Stale => "stale",
            };
            Ok(json!({"event_id": event.event_id, "result": result}))
        }
        "/v0/station/grants" => {
            let list = client.grants(NOW).await.map_err(refused)?;
            Ok(list
                .into_iter()
                .map(|g| {
                    let status = match g.status {
                        GrantStatus::Active => "active",
                        GrantStatus::Departed => "departed",
                    };
                    json!({"account": g.account, "call_sign": g.call_sign, "status": status,
                           "claimed_at": g.claimed_at, "confirmed_at": g.confirmed_at,
                           "departed_at": g.departed_at})
                })
                .collect())
        }
        "/v0/station/telemetry" => {
            let mut events = Vec::new();
            for event in body["events"].as_array().unwrap() {
                let Some(data) = event["data"].as_object() else {
                    // The type has no room for it.
                    return Err(422);
                };
                events.push(TelemetryEvent {
                    seq: event["seq"].as_u64().unwrap(),
                    occurred_at: unix(&event["occurred_at"]),
                    kind: event["kind"].as_str().unwrap().into(),
                    data: data.clone(),
                });
            }
            let ack = client.send_telemetry(&events, NOW).await.map_err(refused)?;
            Ok(
                json!({"accepted": ack.accepted, "duplicates": ack.duplicates,
                      "acked_through": ack.acked_through}),
            )
        }
        other => panic!("no typed call for {other}"),
    }
}

/// The `grants` and `telemetry` vectors through the typed calls. `keys` has
/// its own test below, because its answer goes into the key directory.
#[tokio::test]
async fn the_typed_calls_follow_the_vectors() {
    for file in ["grants.json", "telemetry.json"] {
        let path = format!("{}/tests/vectors/wharf/{file}", env!("CARGO_MANIFEST_DIR"));
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let mock = start_mock().await;
        let (boat, _) = Boat::joined(&mock).await;
        // Only for the matcher's captures; these vectors keep none.
        let mut matcher = Client {
            url: mock.url(),
            ca_pem: String::new(),
            keys: HashMap::new(),
            certs: HashMap::new(),
            caps: Map::new(),
        };
        let mut asked = 0;
        for (i, step) in doc["steps"].as_array().unwrap().iter().enumerate() {
            if step.get("operator").is_some() {
                mock.state.lock().unwrap().operator(step);
            }
            let Some(request) = step.get("request") else {
                continue;
            };
            asked += 1;
            let want = &step["response"];
            match typed(&boat.client(), request).await {
                Ok(got) => {
                    assert_eq!(want["status"], 200, "{file} step {i}");
                    matches(
                        &want["body"],
                        &got,
                        &mut matcher,
                        &format!("{file} step {i}"),
                    )
                    .unwrap();
                }
                Err(status) => assert_eq!(want["status"], status, "{file} step {i}"),
            }
        }
        assert!(asked >= 8, "{file}");
    }
}

#[tokio::test]
async fn a_sealing_key_is_handed_in_signed_and_read_back() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    let client = boat.client();
    let signer = mock.state.lock().unwrap().directory_key.verifying_key();
    let directory = KeyDirectory::new(DirectoryKey::parse(&b64url(signer.as_bytes())).unwrap());
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    key_directory::initialize(&db).unwrap();
    // 2026-12-29, inside the mock's records.
    let now = 1_798_500_000;

    let refused = client.submit_sealing_key(&[0; 32], now).await;
    assert!(
        matches!(refused, Err(WharfError::Refused { status: 422, .. })),
        "{refused:?}"
    );
    let key = [7; 32];
    let handed_in = client.submit_sealing_key(&key, now).await.unwrap();
    assert_eq!(handed_in, KeyStanding::Pending);
    client.fetch_keys(&directory, &mut db, now).await.unwrap();
    let found = |db: &_| directory.sealing_key(db, "wdx1234", now).unwrap();
    assert_eq!(found(&db), Err(NoKey::Unknown));

    mock.state
        .lock()
        .unwrap()
        .operator(&json!({"operator": "sign_key", "call_sign": "wdx1234"}));
    let again = client.submit_sealing_key(&key, now).await.unwrap();
    assert_eq!(again, KeyStanding::Current);
    let added = client.fetch_keys(&directory, &mut db, now).await.unwrap();
    assert_eq!(added.changed, ["wdx1234"]);
    assert_eq!(found(&db).unwrap().public, key);

    // A Wharf that serves nothing, or records of its own making, takes
    // nothing away and adds nothing.
    for body in [
        json!({"records": []}),
        json!({"records": [{"record": "e30", "signature": b64url(&[1; 64]),
                            "directory_key_id": hex(&sha256(signer.as_bytes())[..16])}]}),
    ] {
        answer_with(
            &mock,
            Some(Canned {
                status: 200,
                headers: vec![],
                body,
            }),
        );
        let added = client.fetch_keys(&directory, &mut db, now).await.unwrap();
        assert!(added.changed.is_empty());
        assert_eq!(found(&db).unwrap().public, key);
    }
}

/// Too many open joins must not stop the departure that frees a place. The
/// wait outlives the process, and does not put an old certificate back.
#[tokio::test]
async fn a_control_rate_limit_holds_only_its_own_kind_of_request() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    let event = |change| GrantEvent {
        event_id: uuid::Uuid::new_v4(),
        account: "ann".into(),
        change,
        occurred_at: OffsetDateTime::now_utc().unix_timestamp(),
    };
    answer_with(
        &mock,
        Some(Canned {
            status: 429,
            headers: vec![],
            body: json!({"error": "too many unconfirmed joins"}),
        }),
    );
    let limited = boat
        .client()
        .report_grant(&event(Change::Joined), NOW)
        .await;
    assert!(
        matches!(limited, Err(WharfError::RateLimited { wait }) if wait.as_secs() == 3600),
        "{limited:?}"
    );
    answer_with(&mock, None);
    let sent = requests(&mock);
    let waits = boat
        .client()
        .report_grant(&event(Change::Joined), NOW + 10)
        .await;
    assert!(
        matches!(waits, Err(WharfError::RateLimited { .. })),
        "{waits:?}"
    );
    assert_eq!(requests(&mock), sent, "asked during the wait");

    let left = boat
        .client()
        .report_grant(&event(Change::Departed), NOW + 10)
        .await;
    assert_eq!(left.unwrap(), GrantResult::NotOnStation);
    boat.client().grants(NOW + 10).await.unwrap();
    let later = boat
        .client()
        .report_grant(&event(Change::Joined), NOW + 3600)
        .await;
    assert_eq!(later.unwrap(), GrantResult::PendingConfirmation);
}

#[tokio::test]
async fn answers_that_do_not_fit_the_question_are_not_taken() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    let client = boat.client();
    let say = |status, body| {
        answer_with(
            &mock,
            Some(Canned {
                status,
                headers: vec![],
                body,
            }),
        )
    };
    let protocol = |what: &str, err: Option<WharfError>| {
        assert!(
            matches!(err, Some(WharfError::Protocol(_))),
            "{what}: {err:?}"
        )
    };
    let event = GrantEvent {
        event_id: uuid::Uuid::new_v4(),
        account: "ann".into(),
        change: Change::Joined,
        occurred_at: NOW,
    };
    say(200, json!({"event_id": new_uuid(), "result": "stale"}));
    protocol(
        "another event",
        client.report_grant(&event, NOW).await.err(),
    );
    say(200, json!({"event_id": event.event_id, "result": "maybe"}));
    protocol("a new result", client.report_grant(&event, NOW).await.err());
    say(
        200,
        json!([{"account": "ann", "call_sign": "kx9zz", "status": "active",
                "claimed_at": null, "confirmed_at": null, "departed_at": null}]),
    );
    protocol("another Station's grant", client.grants(NOW).await.err());
    say(202, json!({"status": "current"}));
    protocol(
        "202 but current",
        client.submit_sealing_key(&[7; 32], NOW).await.err(),
    );
    let one = [TelemetryEvent {
        seq: 1,
        occurred_at: NOW,
        kind: "link.up".into(),
        data: Map::new(),
    }];
    say(
        200,
        json!({"accepted": 0, "duplicates": 0, "acked_through": 1}),
    );
    protocol(
        "an event lost",
        client.send_telemetry(&one, NOW).await.err(),
    );

    // Not registered: nothing is sent.
    let nobody = Boat::new();
    let sent = requests(&mock);
    let got = nobody.client().send_telemetry(&one, NOW).await;
    assert!(matches!(got, Err(WharfError::Local(_))), "{got:?}");
    assert_eq!(requests(&mock), sent);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_keys_command_fills_the_station_database() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    boat.client()
        .submit_sealing_key(&[7; 32], NOW)
        .await
        .unwrap();
    mock.state
        .lock()
        .unwrap()
        .operator(&json!({"operator": "sign_key", "call_sign": "wdx1234"}));
    let key = b64url(
        mock.state
            .lock()
            .unwrap()
            .directory_key
            .verifying_key()
            .as_bytes(),
    );
    let db = boat.dir.join("station.db");
    let run = |key: &str| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_oceanmail-station-wharf"))
            .args(["keys", "--directory-key", key, "--state-db"])
            .arg(&db)
            .arg("--state-file")
            .arg(boat.dir.join("wharf.json"))
            .output()
            .unwrap();
        let line: Value = serde_json::from_slice(&out.stdout).unwrap_or(Value::Null);
        let err = String::from_utf8(out.stderr).unwrap();
        (out.status.code().unwrap(), line, err)
    };
    // It does not make a database that the Station would never read.
    let (code, _, err) = run(&key);
    assert_eq!(code, 1, "{err}");
    assert!(!db.exists());
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("CREATE TABLE t (x)")
        .unwrap();

    let (code, line, err) = run(&key);
    assert_eq!((code, err.as_str()), (0, ""));
    let none: [&str; 0] = [];
    assert_eq!(
        line,
        json!({"changed": ["wdx1234"], "conflicts": none, "nothing_new": 0, "refused": 0})
    );
    assert_eq!(run(&key).1["nothing_new"], 1);
    // Another directory key: the record is not its own.
    let other = SigningKey::from_bytes(&[9; 32]).verifying_key();
    let (code, line, err) = run(&b64url(other.as_bytes()));
    assert_eq!((code, &line["refused"]), (0, &json!(1)));
    assert!(err.contains("signed by another directory key"), "{err}");
    assert_eq!(run("nonsense").0, 1);
}

/// Codex on #887: a `Retry-After` past the 1 h default is kept, not taken
/// for a clock that went back and ignored.
#[tokio::test]
async fn a_long_retry_after_is_waited_out() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    answer_with(
        &mock,
        Some(Canned {
            status: 429,
            headers: vec![("retry-after", "7200")],
            body: json!({"error": "slow down"}),
        }),
    );
    let limited = boat.client().grants(NOW).await;
    assert!(
        matches!(limited, Err(WharfError::RateLimited { wait }) if wait.as_secs() == 7200),
        "{limited:?}"
    );
    answer_with(&mock, None);
    let sent = requests(&mock);
    for at in [NOW + 10, NOW + 3700] {
        let waits = boat.client().grants(at).await;
        assert!(
            matches!(waits, Err(WharfError::RateLimited { .. })),
            "{waits:?}"
        );
    }
    assert_eq!(requests(&mock), sent, "asked during the wait");
    boat.client().grants(NOW + 7200).await.unwrap();
}

/// Codex on #887: the wait after a `429` is written under the state file's
/// lock, so it can never undo a renewal saved meanwhile. With the lock
/// held elsewhere, nothing is written.
#[tokio::test]
async fn a_control_wait_is_written_under_the_lock() {
    let mock = start_mock().await;
    let (boat, _) = Boat::joined(&mock).await;
    answer_with(
        &mock,
        Some(Canned {
            status: 429,
            headers: vec![],
            body: json!({"error": "slow down"}),
        }),
    );
    let held = boat.store().lock().unwrap();
    let got = boat.client().grants(NOW).await;
    assert!(matches!(got, Err(WharfError::Busy)), "{got:?}");
    assert!(boat.store().load().unwrap().control_after.is_empty());
    drop(held);
    let got = boat.client().grants(NOW).await;
    assert!(
        matches!(got, Err(WharfError::RateLimited { .. })),
        "{got:?}"
    );
    assert!(boat
        .store()
        .load()
        .unwrap()
        .control_after
        .contains_key("grants"));
}
