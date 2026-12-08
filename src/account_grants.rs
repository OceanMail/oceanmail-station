//! ADR-013 §4: account grants for paired devices.
//!
//! A device gets access to a mail account only when that account's own mail
//! credential is presented once, by the device itself, over TLS or loopback.
//! The Station checks the credential with an IMAP LOGIN against its own mail
//! store (Dovecot on loopback) and never stores it. Captain/Admin authority
//! never creates a grant.
use crate::auth::{private_response, AccountGrant, AccountPermission, AuthError, LabAuth};
use axum::{
    extract::{Path as ApiPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use rusqlite::{params, Connection};
use serde::Deserialize;
use serde_json::json;
use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
};

/// Failed credential checks per device within the window before that device
/// is refused until the window passes.
pub const ACCOUNT_FAILURE_LIMIT: usize = 5;
const ACCOUNT_FAILURE_WINDOW: i64 = 600;
const IMAP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_LINE: usize = 8 * 1024;
const MAX_PASSWORD: usize = 1024;

pub fn initialize_account_grant_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS device_account_grants (\n\
             device_id TEXT NOT NULL,\n\
             account_id TEXT NOT NULL,\n\
             permissions_json TEXT NOT NULL,\n\
             granted_at_unix INTEGER NOT NULL,\n\
             PRIMARY KEY (device_id, account_id)\n\
         );",
    )
}

/// Mail login names: letters, digits and `. _ + @ -`, 1 to 128 characters.
pub fn valid_account_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+@-".contains(&c))
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_account_grant_schema(&connection)?;
    Ok(connection)
}

pub fn load_account_grants(db: &Path, device_id: &str) -> rusqlite::Result<Vec<AccountGrant>> {
    let connection = open(db)?;
    let mut statement = connection.prepare(
        "SELECT account_id, permissions_json FROM device_account_grants\n\
         WHERE device_id = ?1 ORDER BY account_id",
    )?;
    let rows = statement.query_map(params![device_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut grants = Vec::new();
    for row in rows {
        let (account_id, permissions_json) = row?;
        // A row that no longer parses grants nothing (fail closed).
        if let Ok(permissions) = serde_json::from_str::<Vec<AccountPermission>>(&permissions_json) {
            grants.push(AccountGrant::new(account_id, permissions));
        }
    }
    Ok(grants)
}

fn store_grant(
    db: &Path,
    device_id: &str,
    account_id: &str,
    permissions: &[AccountPermission],
    now: i64,
) -> rusqlite::Result<()> {
    let mut connection = open(db)?;
    // The grant and its audit event commit together.
    let connection = connection.transaction()?;
    connection.execute(
        "INSERT INTO device_account_grants(device_id, account_id, permissions_json, granted_at_unix)\n\
         VALUES (?1, ?2, ?3, ?4)\n\
         ON CONFLICT(device_id, account_id) DO UPDATE SET\n\
           permissions_json = excluded.permissions_json, granted_at_unix = excluded.granted_at_unix",
        params![
            device_id,
            account_id,
            serde_json::to_string(permissions).unwrap_or_else(|_| "[]".into()),
            now
        ],
    )?;
    log_grant_event(
        &connection,
        device_id,
        account_id,
        now,
        "account_grant_added",
        "device",
    )?;
    connection.commit()
}

fn remove_grant(db: &Path, device_id: &str, account_id: &str, now: i64) -> rusqlite::Result<bool> {
    remove_grant_as(db, device_id, account_id, now, "device")
}

/// `actor` is `device` (the device dropped its own grant) or
/// `account_holder` (the holder removed it with their mail credential).
fn remove_grant_as(
    db: &Path,
    device_id: &str,
    account_id: &str,
    now: i64,
    actor: &str,
) -> rusqlite::Result<bool> {
    let mut connection = open(db)?;
    // The removal and its audit event commit together.
    let connection = connection.transaction()?;
    let removed = connection.execute(
        "DELETE FROM device_account_grants WHERE device_id = ?1 AND account_id = ?2",
        params![device_id, account_id],
    )? > 0;
    if removed {
        log_grant_event(
            &connection,
            device_id,
            account_id,
            now,
            "account_grant_removed",
            actor,
        )?;
    }
    connection.commit()?;
    Ok(removed)
}

/// Grant changes go to the device event log like pairing and revocation:
/// device and account only, never the credential.
fn log_grant_event(
    connection: &Connection,
    device_id: &str,
    account_id: &str,
    now: i64,
    event: &str,
    actor: &str,
) -> rusqlite::Result<()> {
    crate::devices::initialize_device_schema(connection)?;
    crate::devices::log_event(
        connection,
        Some(device_id),
        None,
        now,
        event,
        actor,
        Some(account_id),
    )
}

/// Every device holding a grant for `account_id`, with its label, for the
/// account holder's own view. Revoked devices hold no grants.
fn load_account_devices(db: &Path, account_id: &str) -> rusqlite::Result<Vec<serde_json::Value>> {
    let connection = open(db)?;
    crate::devices::initialize_device_schema(&connection)?;
    let mut statement = connection.prepare(
        "SELECT g.device_id, d.label, g.permissions_json, g.granted_at_unix\n\
         FROM device_account_grants g LEFT JOIN paired_devices d ON d.device_id = g.device_id\n\
         WHERE g.account_id = ?1 ORDER BY g.granted_at_unix, g.device_id",
    )?;
    let rows = statement.query_map(params![account_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, i64>(3)?,
        ))
    })?;
    let mut devices = Vec::new();
    for row in rows {
        let (device_id, label, permissions_json, granted_at) = row?;
        let permissions: Vec<AccountPermission> =
            serde_json::from_str(&permissions_json).unwrap_or_default();
        devices.push(json!({
            "device_id": device_id,
            "label": label,
            "permissions": permissions,
            "granted_at_unix": granted_at,
        }));
    }
    Ok(devices)
}

// ---------------------------------------------------------------- IMAP check

#[derive(Debug, PartialEq, Eq)]
pub enum VerifyError {
    /// The mail store could not be reached or answered unexpectedly.
    Unavailable,
}

/// Checks a mail credential with IMAP LOGIN against the Station's own mail
/// store. Loopback only: the credential never leaves the Station host.
#[derive(Clone, Debug)]
pub struct ImapVerifier {
    addr: SocketAddr,
}

/// `OCEANMAIL_IMAP_VERIFY_ADDR`, e.g. `127.0.0.1:143`. Refuses non-loopback.
pub fn parse_imap_verify_addr(value: &str) -> io::Result<ImapVerifier> {
    let addr: SocketAddr = value
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid IMAP verify address"))?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IMAP verify address must be loopback",
        ));
    }
    Ok(ImapVerifier { addr })
}

async fn read_line(reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>) -> Option<String> {
    let mut line = Vec::new();
    let read = (&mut *reader)
        .take(MAX_LINE as u64)
        .read_until(b'\n', &mut line)
        .await
        .ok()?;
    if read == 0 || !line.ends_with(b"\n") {
        return None;
    }
    Some(String::from_utf8_lossy(&line).trim_end().to_string())
}

impl ImapVerifier {
    /// Ok(true) = accepted, Ok(false) = rejected (`NO`), Err = no usable answer.
    pub async fn verify(&self, account: &str, password: &str) -> Result<bool, VerifyError> {
        if !valid_account_id(account)
            || password.is_empty()
            || password.len() > MAX_PASSWORD
            || password.bytes().any(|b| b == 0)
        {
            return Ok(false);
        }
        tokio::time::timeout(IMAP_TIMEOUT, self.login(account, password))
            .await
            .unwrap_or(Err(VerifyError::Unavailable))
    }

    async fn login(&self, account: &str, password: &str) -> Result<bool, VerifyError> {
        let stream = TcpStream::connect(self.addr)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        let (read, mut write) = stream.into_split();
        let mut reader = BufReader::new(read);
        let greeting = read_line(&mut reader)
            .await
            .ok_or(VerifyError::Unavailable)?;
        if !greeting.starts_with("* OK") {
            return Err(VerifyError::Unavailable);
        }
        // Synchronizing literals carry any byte except NUL, so no quoting rules
        // apply to the password.
        write
            .write_all(format!("a1 LOGIN {{{}}}\r\n", account.len()).as_bytes())
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        if !self.continuation(&mut reader).await? {
            return Ok(false);
        }
        let mut second = account.as_bytes().to_vec();
        second.extend_from_slice(format!(" {{{}}}\r\n", password.len()).as_bytes());
        write
            .write_all(&second)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        if !self.continuation(&mut reader).await? {
            return Ok(false);
        }
        let mut third = password.as_bytes().to_vec();
        third.extend_from_slice(b"\r\n");
        write
            .write_all(&third)
            .await
            .map_err(|_| VerifyError::Unavailable)?;
        let result = loop {
            let line = read_line(&mut reader)
                .await
                .ok_or(VerifyError::Unavailable)?;
            if line.starts_with("a1 OK") {
                break Ok(true);
            }
            if line.starts_with("a1 NO") {
                break no_response(&line);
            }
            if line.starts_with("a1 ") {
                break Err(VerifyError::Unavailable);
            }
            // Untagged data (CAPABILITY etc.) is ignored.
        };
        let _ = write.write_all(b"a2 LOGOUT\r\n").await;
        result
    }

    /// True on `+` continuation; false if the server ended the command
    /// with NO; error otherwise.
    async fn continuation(
        &self,
        reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
    ) -> Result<bool, VerifyError> {
        loop {
            let line = read_line(reader).await.ok_or(VerifyError::Unavailable)?;
            if line.starts_with('+') {
                return Ok(true);
            }
            if line.starts_with("a1 NO") {
                return no_response(&line);
            }
            if line.starts_with("a1 ") {
                return Err(VerifyError::Unavailable);
            }
        }
    }
}

/// A tagged `NO`: a rejected credential, unless its response code says the
/// mail store itself cannot check it now (RFC 5530), which is not the
/// user's fault and must not count as a failed attempt.
fn no_response(line: &str) -> Result<bool, VerifyError> {
    const NOT_THE_USER: [&str; 3] = ["[UNAVAILABLE]", "[PRIVACYREQUIRED]", "[SERVERBUG]"];
    let upper = line.to_ascii_uppercase();
    if NOT_THE_USER.iter().any(|code| upper.contains(code)) {
        Err(VerifyError::Unavailable)
    } else {
        Ok(false)
    }
}

// ---------------------------------------------------------------- HTTP

#[derive(Clone)]
pub struct AccountGrantState {
    pub auth: LabAuth,
    pub db_path: PathBuf,
    pub verifier: Option<ImapVerifier>,
    failures: Arc<Mutex<Vec<(String, i64)>>>,
}

impl AccountGrantState {
    pub fn new(auth: LabAuth, db_path: PathBuf, verifier: Option<ImapVerifier>) -> Self {
        Self {
            auth,
            db_path,
            verifier,
            failures: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn locked_out(&self, device_id: &str, now: i64) -> bool {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.retain(|(_, t)| now - *t < ACCOUNT_FAILURE_WINDOW);
        failures.iter().filter(|(d, _)| d == device_id).count() >= ACCOUNT_FAILURE_LIMIT
    }

    fn note_failure(&self, device_id: &str, now: i64) {
        let mut failures = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        failures.push((device_id.to_string(), now));
    }
}

pub fn build_account_grant_router(state: AccountGrantState) -> Router {
    Router::new()
        .route("/api/v1/devices/self/accounts", get(list_own).post(add_own))
        .route(
            "/api/v1/devices/self/accounts/{account_id}",
            delete(remove_own),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/grants",
            post(holder_list),
        )
        .route(
            "/api/v1/devices/self/accounts/{account_id}/grants/{device_id}/remove",
            post(holder_remove),
        )
        .with_state(state)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    private_response(json!({ "error": code }), status)
}

/// Only a paired device acting for itself; lab runtime credentials cannot
/// create or hold device grants.
fn device(state: &AccountGrantState, headers: &HeaderMap) -> Result<String, AuthError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context
        .paired_device_id()
        .map(str::to_string)
        .ok_or(AuthError::Forbidden)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddBody {
    account: String,
    password: String,
    #[serde(default)]
    permissions: Option<Vec<AccountPermission>>,
}

async fn add_own(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    Json(body): Json<AddBody>,
) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    let Some(verifier) = state.verifier.clone() else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_verification_not_configured",
        );
    };
    let now = crate::now_unix();
    if !valid_account_id(&body.account) {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if state.locked_out(&device_id, now) {
        return error(StatusCode::TOO_MANY_REQUESTS, "too_many_failures");
    }
    let permissions = body.permissions.unwrap_or_else(|| {
        vec![
            AccountPermission::ContextRead,
            AccountPermission::SentEvidenceRead,
        ]
    });
    let mut permissions = permissions;
    permissions.sort_by_key(|p| format!("{p:?}"));
    permissions.dedup();
    if permissions.is_empty() {
        return error(StatusCode::BAD_REQUEST, "invalid_request");
    }
    if let Err(response) = check_holder(
        &state,
        &verifier,
        &device_id,
        &body.account,
        &body.password,
        now,
    )
    .await
    {
        return *response;
    }
    match store_grant(&state.db_path, &device_id, &body.account, &permissions, now) {
        Ok(()) => private_response(
            json!({ "account_id": body.account, "permissions": permissions }),
            StatusCode::CREATED,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

async fn list_own(State(state): State<AccountGrantState>, headers: HeaderMap) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    match load_account_grants(&state.db_path, &device_id) {
        Ok(grants) => private_response(json!({ "account_grants": grants }), StatusCode::OK),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

async fn remove_own(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
) -> Response {
    let device_id = match device(&state, &headers) {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };
    match remove_grant(&state.db_path, &device_id, &account_id, crate::now_unix()) {
        Ok(removed) => private_response(
            json!({ "account_id": account_id, "removed": removed }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

/// The account holder's own mail credential, checked against the Station's
/// mail store, with the per-device failure lockout.
async fn check_holder(
    state: &AccountGrantState,
    verifier: &ImapVerifier,
    device_id: &str,
    account: &str,
    password: &str,
    now: i64,
) -> Result<(), Box<Response>> {
    match verifier.verify(account, password).await {
        Ok(true) => Ok(()),
        Ok(false) => {
            state.note_failure(device_id, now);
            // Wrong password and unknown account are indistinguishable.
            Err(Box::new(error(
                StatusCode::FORBIDDEN,
                "account_credential_rejected",
            )))
        }
        Err(VerifyError::Unavailable) => Err(Box::new(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        ))),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HolderBody {
    password: String,
}

/// Common gate for the holder routes: a paired device, a configured mail
/// store, a valid account name, no lockout, and the holder's credential.
async fn holder_gate(
    state: &AccountGrantState,
    headers: &HeaderMap,
    account_id: &str,
    password: &str,
) -> Result<(), Box<Response>> {
    let device_id = device(state, headers).map_err(|e| Box::new(e.into_response()))?;
    let Some(verifier) = state.verifier.clone() else {
        return Err(Box::new(error(
            StatusCode::SERVICE_UNAVAILABLE,
            "account_verification_not_configured",
        )));
    };
    let now = crate::now_unix();
    if !valid_account_id(account_id) {
        return Err(Box::new(error(StatusCode::BAD_REQUEST, "invalid_request")));
    }
    if state.locked_out(&device_id, now) {
        return Err(Box::new(error(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_failures",
        )));
    }
    check_holder(state, &verifier, &device_id, account_id, password, now).await
}

/// The account holder lists every device granted to their account.
async fn holder_list(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath(account_id): ApiPath<String>,
    Json(body): Json<HolderBody>,
) -> Response {
    if let Err(response) = holder_gate(&state, &headers, &account_id, &body.password).await {
        return *response;
    }
    match load_account_devices(&state.db_path, &account_id) {
        Ok(devices) => private_response(
            json!({ "account_id": account_id, "devices": devices }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

/// The account holder removes any device's grant to their account, for
/// example a lost phone, without the Station admin.
async fn holder_remove(
    State(state): State<AccountGrantState>,
    headers: HeaderMap,
    ApiPath((account_id, device_id)): ApiPath<(String, String)>,
    Json(body): Json<HolderBody>,
) -> Response {
    if let Err(response) = holder_gate(&state, &headers, &account_id, &body.password).await {
        return *response;
    }
    match remove_grant_as(
        &state.db_path,
        &device_id,
        &account_id,
        crate::now_unix(),
        "account_holder",
    ) {
        Ok(removed) => private_response(
            json!({ "account_id": account_id, "device_id": device_id, "removed": removed }),
            StatusCode::OK,
        ),
        Err(_) => error(StatusCode::SERVICE_UNAVAILABLE, "service_unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    /// Minimal IMAP server: accepts LOGIN with synchronizing literals.
    async fn fake_imap(user: &'static str, pass: &'static str) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let (read, mut write) = stream.into_split();
                    let mut reader = BufReader::new(read);
                    write.write_all(b"* OK ready\r\n").await.unwrap();
                    let mut line = String::new();
                    reader.read_line(&mut line).await.unwrap();
                    let n1: usize = line
                        .trim_end()
                        .trim_end_matches('}')
                        .rsplit('{')
                        .next()
                        .unwrap()
                        .parse()
                        .unwrap();
                    write.write_all(b"+ go\r\n").await.unwrap();
                    let mut buf = vec![0u8; n1];
                    reader.read_exact(&mut buf).await.unwrap();
                    let got_user = String::from_utf8(buf).unwrap();
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    let n2: usize = line
                        .trim()
                        .trim_end_matches('}')
                        .trim_start_matches('{')
                        .parse()
                        .unwrap();
                    write.write_all(b"+ go\r\n").await.unwrap();
                    let mut buf = vec![0u8; n2];
                    reader.read_exact(&mut buf).await.unwrap();
                    let got_pass = String::from_utf8(buf).unwrap();
                    line.clear();
                    reader.read_line(&mut line).await.unwrap();
                    write
                        .write_all(b"* CAPABILITY IMAP4rev1\r\n")
                        .await
                        .unwrap();
                    if got_user == user && got_pass == pass {
                        write.write_all(b"a1 OK Logged in\r\n").await.unwrap();
                    } else {
                        write
                            .write_all(b"a1 NO [AUTHENTICATIONFAILED] no\r\n")
                            .await
                            .unwrap();
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn imap_login_accepts_only_the_right_credential() {
        let addr = fake_imap("alice@boat", "p\"w {3}\\x").await;
        let verifier = ImapVerifier { addr };
        assert_eq!(verifier.verify("alice@boat", "p\"w {3}\\x").await, Ok(true));
        assert_eq!(verifier.verify("alice@boat", "wrong").await, Ok(false));
        assert_eq!(verifier.verify("bob@boat", "p\"w {3}\\x").await, Ok(false));
        // Rejected locally without contacting the server.
        assert_eq!(verifier.verify("bad name", "x").await, Ok(false));
        assert_eq!(verifier.verify("alice@boat", "").await, Ok(false));
        assert_eq!(verifier.verify("alice@boat", "a\0b").await, Ok(false));
    }

    #[tokio::test]
    async fn unreachable_mail_store_is_unavailable_not_rejected() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let verifier = ImapVerifier { addr };
        assert_eq!(
            verifier.verify("alice", "pw").await,
            Err(VerifyError::Unavailable)
        );
    }

    #[test]
    fn verify_address_must_be_loopback() {
        assert!(parse_imap_verify_addr("127.0.0.1:143").is_ok());
        assert!(parse_imap_verify_addr("[::1]:143").is_ok());
        assert!(parse_imap_verify_addr("192.168.1.2:143").is_err());
        assert!(parse_imap_verify_addr("nonsense").is_err());
    }

    #[test]
    fn server_side_no_is_unavailable_not_rejected() {
        assert!(matches!(
            no_response("a1 NO [UNAVAILABLE] backend down"),
            Err(VerifyError::Unavailable)
        ));
        assert!(matches!(
            no_response("a1 NO [serverbug] oops"),
            Err(VerifyError::Unavailable)
        ));
        assert!(matches!(
            no_response("a1 NO [AUTHENTICATIONFAILED] bad"),
            Ok(false)
        ));
    }

    #[test]
    fn grants_store_load_and_remove() {
        let root = std::env::temp_dir().join(format!("oceanmail-grants-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        store_grant(
            &db,
            "dev-1",
            "alice",
            &[AccountPermission::SentEvidenceRead],
            10,
        )
        .unwrap();
        let grants = load_account_grants(&db, "dev-1").unwrap();
        assert_eq!(grants.len(), 1);
        assert!(load_account_grants(&db, "dev-2").unwrap().is_empty());
        assert!(remove_grant(&db, "dev-1", "alice", 0).unwrap());
        assert!(load_account_grants(&db, "dev-1").unwrap().is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// Against a real Dovecot: `OCEANMAIL_TEST_IMAP_ADDR=127.0.0.1:143
    /// OCEANMAIL_TEST_IMAP_USER=.. OCEANMAIL_TEST_IMAP_PASS=.. cargo test -- --ignored`.
    #[tokio::test]
    #[ignore]
    async fn real_imap_server_login() {
        let addr = std::env::var("OCEANMAIL_TEST_IMAP_ADDR").unwrap();
        let user = std::env::var("OCEANMAIL_TEST_IMAP_USER").unwrap();
        let pass = std::env::var("OCEANMAIL_TEST_IMAP_PASS").unwrap();
        let verifier = parse_imap_verify_addr(&addr).unwrap();
        assert_eq!(verifier.verify(&user, &pass).await, Ok(true));
        assert_eq!(verifier.verify(&user, "definitely-wrong").await, Ok(false));
        assert_eq!(verifier.verify("nobody-here", &pass).await, Ok(false));
    }
}
