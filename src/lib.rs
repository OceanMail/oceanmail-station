use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    env,
    error::Error,
    fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::process::Command;
use uuid::Uuid;

pub mod account_grants;
pub mod auth;
pub mod band2_fairness;
pub mod capacity_tier;
pub mod classify;
pub mod delivery_approval;
pub mod delivery_repair;
pub mod devices;
pub mod emergency_forward;
pub mod gateway_policy;
pub mod key_directory;
pub mod lan_tls;
pub mod lease;
pub mod mercury_pin;
pub mod object_store;
pub mod ocp_airtime;
pub mod ocp_live_session;
pub mod ocp_scheduler;
pub mod ocp_session_usage;
pub mod ocp_throughput;
pub mod pairing_pake;
pub mod pairing_screens;
pub mod pairing_ui;
pub mod radio_borrow;
pub mod relay_lock;
pub use oceanmail_ocp as ocp;
pub mod radio_observer;
pub mod rendezvous;
pub mod repair_store;
pub mod route_admission;
pub mod scheduler_store;
pub mod scheduling_harness;
pub mod scheduling_state;
pub mod sending_grants;
pub mod station_name;
pub mod station_policy;
pub mod status_api;
pub mod status_summary;
pub mod submission;
pub mod web_ui;
pub mod wharf_client;

#[cfg(test)]
mod loopback_guard_tests {
    use super::check_loopback_headers;
    use axum::http::{HeaderMap, HeaderValue};

    fn h(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.insert(*k, HeaderValue::from_static(v));
        }
        m
    }

    #[test]
    fn loopback_hosts_and_origins_pass() {
        for host in [
            "127.0.0.1:8080",
            "127.0.0.1",
            "localhost:8080",
            "LOCALHOST",
            "[::1]:8080",
            "[::1]",
            "127.1.2.3:1",
        ] {
            assert_eq!(
                check_loopback_headers(&h(&[("host", host)])),
                Ok(()),
                "{host}"
            );
        }
        assert_eq!(check_loopback_headers(&h(&[])), Ok(()));
        assert_eq!(
            check_loopback_headers(&h(&[
                ("host", "127.0.0.1:8080"),
                ("origin", "http://localhost:8080"),
                ("sec-fetch-site", "same-origin")
            ])),
            Ok(())
        );
    }

    #[test]
    fn forged_or_cross_site_requests_are_refused() {
        for host in [
            "evil.example",
            "evil.example:8080",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "10.0.0.5:8080",
            "[::2]:80",
            "::1",
            "127.0.0.1:80x",
            "[::1]x",
        ] {
            assert!(
                check_loopback_headers(&h(&[("host", host)])).is_err(),
                "{host}"
            );
        }
        for origin in [
            "http://evil.example",
            "null",
            "https://127.0.0.1.evil.example",
            "file://",
            "http://localhost/x",
        ] {
            assert!(
                check_loopback_headers(&h(&[("host", "127.0.0.1:8080"), ("origin", origin)]))
                    .is_err(),
                "{origin}"
            );
        }
        assert!(check_loopback_headers(&h(&[
            ("host", "127.0.0.1"),
            ("sec-fetch-site", "cross-site")
        ]))
        .is_err());
    }
}

pub type AnyError = Box<dyn Error + Send + Sync>;

pub const API_VERSION: &str = "v1";
pub const SERVICE_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StationCapabilities {
    pub mail_submission: &'static str,
    pub mail_retrieval: &'static str,
    pub outbound_queue_observation: &'static str,
    pub constrained_transport: &'static str,
    pub queue_mutation: bool,
    pub api_authentication: bool,
    pub lan_exposure: bool,
}

impl Default for StationCapabilities {
    fn default() -> Self {
        Self {
            mail_submission: "smtp",
            mail_retrieval: "imap",
            outbound_queue_observation: "postfix-json-lines",
            constrained_transport: "ocp-mercury",
            queue_mutation: false,
            api_authentication: false,
            lan_exposure: false,
        }
    }
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StationRecord {
    pub station_id: String,
    pub station_name: String,
    pub created_at_unix: i64,
    pub api_version: &'static str,
    pub service_version: &'static str,
    pub capabilities: StationCapabilities,
}

#[derive(Clone, Debug)]
pub struct AppState {
    pub station: StationRecord,
    pub postqueue_path: PathBuf,
    pub state_db_path: PathBuf,
}

#[derive(Debug, Serialize)]
pub struct HealthResponse {
    pub status: &'static str,
    pub service: &'static str,
    pub api_version: &'static str,
    pub service_version: &'static str,
    pub station_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueRecipient {
    pub address: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delay_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutboundQueueEntry {
    pub observation_id: String,
    pub queue_name: String,
    pub queue_id: String,
    pub arrival_time_unix: i64,
    pub message_size: i64,
    pub sender: String,
    pub recipients: Vec<QueueRecipient>,
    pub delivery_state: String,
}

#[derive(Debug, Serialize)]
pub struct OutboundQueueSnapshot {
    pub source: &'static str,
    pub observed_at_unix: i64,
    pub entries: Vec<OutboundQueueEntry>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OutboundQueueHistoryJob {
    pub observation_id: String,
    pub queue_id: String,
    pub arrival_time_unix: i64,
    pub first_seen_at_unix: i64,
    pub last_seen_at_unix: i64,
    pub last_queue_name: String,
    pub last_delivery_state: String,
    pub sender: String,
    pub message_size: i64,
    pub recipients: Vec<QueueRecipient>,
    pub present_in_postfix: bool,
    pub left_postfix_at_unix: Option<i64>,
    pub evidence_state: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct OutboundQueueEvent {
    pub event_id: i64,
    pub observation_id: String,
    pub observed_at_unix: i64,
    pub event_type: String,
    pub queue_name: Option<String>,
    pub delivery_state: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct OutboundQueueHistory {
    pub source: &'static str,
    pub jobs: Vec<OutboundQueueHistoryJob>,
    pub events: Vec<OutboundQueueEvent>,
}

#[derive(Debug, Deserialize)]
struct PostfixQueueRecipient {
    address: String,
    #[serde(default)]
    delay_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct PostfixQueueEntry {
    queue_name: String,
    queue_id: String,
    arrival_time: i64,
    message_size: i64,
    sender: String,
    #[serde(default)]
    recipients: Vec<PostfixQueueRecipient>,
}

#[derive(Debug)]
enum ApiError {
    ServiceUnavailable(String),
}

#[derive(Debug, Serialize)]
struct ErrorBody {
    error: &'static str,
    message: String,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            ApiError::ServiceUnavailable(message) => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(ErrorBody {
                    error: "service_unavailable",
                    message,
                }),
            )
                .into_response(),
        }
    }
}

/// Health only: the one unauthenticated route served on the TLS LAN
/// listener (devices need the Station id before pairing completes).
pub fn build_health_router(state: AppState) -> Router {
    Router::new()
        .route("/api/v1/health", get(health))
        .with_state(state)
}

/// Loopback request guard (station #11). Not authentication: it only stops
/// a browser from reaching the loopback API from another site. A request is
/// refused with 403 when its `Host` is not a loopback name (DNS rebinding),
/// its `Origin` is present and not a loopback origin, or `Sec-Fetch-Site`
/// says `cross-site`. Requests without these headers (curl, scripts) pass.
pub fn check_loopback_headers(h: &axum::http::HeaderMap) -> Result<(), &'static str> {
    use axum::http::header::{HOST, ORIGIN};
    if let Some(host) = h.get(HOST) {
        let host = host.to_str().map_err(|_| "Host is not ASCII")?;
        if !is_loopback_authority(host) {
            return Err("Host is not a loopback name");
        }
    }
    if let Some(origin) = h.get(ORIGIN) {
        let origin = origin.to_str().map_err(|_| "Origin is not ASCII")?;
        let authority = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"))
            .ok_or("Origin is not a loopback origin")?;
        if authority.contains('/') || !is_loopback_authority(authority) {
            return Err("Origin is not a loopback origin");
        }
    }
    if h.get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
    {
        return Err("cross-site request");
    }
    Ok(())
}

/// `localhost`, or a loopback IP literal, with an optional numeric port.
fn is_loopback_authority(a: &str) -> bool {
    let host = if let Some(rest) = a.strip_prefix('[') {
        match rest.split_once(']') {
            Some((h, tail)) if tail.is_empty() || is_port(tail) => h,
            _ => return false,
        }
    } else {
        match a.rsplit_once(':') {
            Some((h, p)) if is_port(&format!(":{p}")) && !h.contains(':') => h,
            Some(_) => return false,
            None => a,
        }
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_port(tail: &str) -> bool {
    tail.strip_prefix(':')
        .is_some_and(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()))
}

/// Axum middleware for [`check_loopback_headers`].
pub async fn loopback_guard(req: axum::extract::Request, next: axum::middleware::Next) -> Response {
    if let Err(why) = check_loopback_headers(req.headers()) {
        return (StatusCode::FORBIDDEN, why).into_response();
    }
    next.run(req).await
}

/// Loopback credential gate (station #116). Authenticates the request and
/// requires `StationStatusRead` before the handler runs. A missing, unknown
/// or expired credential is 401; a credential without the permission is 403.
/// Answers that pass are marked private and uncached. This is in addition
/// to [`loopback_guard`], which is not authentication.
pub async fn require_station_status_read(
    State(auth): State<auth::LabAuth>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    use axum::http::{header, HeaderValue};
    let allowed = auth
        .authenticate(req.headers(), now_unix())
        .and_then(|context| context.require_station(auth::StationPermission::StationStatusRead));
    if let Err(err) = allowed {
        return err.into_response();
    }
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(header::VARY, HeaderValue::from_static("Authorization"));
    response
}

/// Loopback Station routes. `/api/v1/health` is public; the Station record
/// and the outbound queue routes need a `StationStatusRead` credential
/// (station #116).
pub fn build_router(state: AppState, auth: auth::LabAuth) -> Router {
    let gated = Router::new()
        .route("/api/v1/station", get(station))
        .route("/api/v1/queues/outbound", get(outbound_queue))
        .route(
            "/api/v1/queues/outbound/history",
            get(outbound_queue_history),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            auth,
            require_station_status_read,
        ));
    Router::new()
        .route("/api/v1/health", get(health))
        .merge(gated)
        .with_state(state)
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        service: "oceanmail-station",
        api_version: API_VERSION,
        service_version: SERVICE_VERSION,
        station_id: state.station.station_id,
    })
}

async fn station(State(state): State<AppState>) -> Json<StationRecord> {
    Json(state.station)
}

async fn outbound_queue(
    State(state): State<AppState>,
) -> Result<Json<OutboundQueueSnapshot>, ApiError> {
    let output = Command::new(&state.postqueue_path)
        .arg("-j")
        .output()
        .await
        .map_err(|err| {
            ApiError::ServiceUnavailable(format!(
                "cannot execute {}: {err}",
                state.postqueue_path.display()
            ))
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(ApiError::ServiceUnavailable(format!(
            "{} -j exited with {}{}",
            state.postqueue_path.display(),
            output.status,
            if stderr.is_empty() {
                String::new()
            } else {
                format!(": {stderr}")
            }
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries = parse_postqueue_json_lines(&stdout, &state.station.station_id)
        .map_err(ApiError::ServiceUnavailable)?;
    let observed_at_unix = now_unix();
    // Read-only (station #11): a GET never writes Station state. The
    // background queue observer is the only writer of queue evidence.

    Ok(Json(OutboundQueueSnapshot {
        source: "postfix",
        observed_at_unix,
        entries,
    }))
}

async fn outbound_queue_history(
    State(state): State<AppState>,
) -> Result<Json<OutboundQueueHistory>, ApiError> {
    load_outbound_history(&state.state_db_path)
        .map(Json)
        .map_err(|err| ApiError::ServiceUnavailable(format!("cannot load queue history: {err}")))
}

pub fn parse_postqueue_json_lines(
    input: &str,
    station_id: &str,
) -> Result<Vec<OutboundQueueEntry>, String> {
    let mut entries = Vec::new();

    for (index, line) in input.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }

        let raw: PostfixQueueEntry = serde_json::from_str(line)
            .map_err(|err| format!("invalid postqueue JSON on line {}: {err}", index + 1))?;

        let delivery_state = classify_queue_state(&raw.queue_name).to_string();
        let observation_id = format!("{station_id}:postfix:{}:{}", raw.queue_id, raw.arrival_time);

        entries.push(OutboundQueueEntry {
            observation_id,
            queue_name: raw.queue_name,
            queue_id: raw.queue_id,
            arrival_time_unix: raw.arrival_time,
            message_size: raw.message_size,
            sender: raw.sender,
            recipients: raw
                .recipients
                .into_iter()
                .map(|recipient| QueueRecipient {
                    address: recipient.address,
                    delay_reason: recipient.delay_reason,
                })
                .collect(),
            delivery_state,
        });
    }

    Ok(entries)
}

fn classify_queue_state(queue_name: &str) -> &'static str {
    match queue_name {
        "active" => "selected_for_delivery",
        "deferred" => "deferred",
        "hold" => "held",
        "corrupt" => "error",
        "incoming" | "maildrop" => "queued",
        _ => "queued",
    }
}

pub fn initialize_station(db_path: &Path, requested_name: &str) -> Result<StationRecord, AnyError> {
    if let Some(parent) = db_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut connection = Connection::open(db_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    // Refuse a database from a newer build before touching it at all, so an
    // older binary never writes into a schema it does not understand. This
    // first check, before the journal mode is set, keeps a newer file as it
    // was; the check inside the transaction below is the one that holds.
    refuse_newer_schema(&connection, db_path)?;
    connection.execute_batch(STATION_CONNECTION_PRAGMAS)?;
    // BEGIN IMMEDIATE (not the default DEFERRED) so a concurrent writer
    // contends at BEGIN, where busy_timeout retries it. A deferred
    // transaction only takes a SHARED lock at its first read; if two
    // connections both do that and then both try to upgrade to a writer
    // lock, SQLite returns SQLITE_BUSY immediately to avoid an upgrade
    // deadlock, without ever invoking the busy handler.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Under the write lock: check the version again (another process may
    // have upgraded the file since the check above), then create the v1
    // tables and stamp the version in this same transaction. A refusal
    // rolls the table creation back, so nothing is left behind (#143).
    refuse_newer_schema(&transaction, db_path)?;
    create_station_tables(&transaction)?;
    record_schema_version(&transaction, db_path)?;

    let station_id =
        metadata_get(&transaction, "station_id")?.unwrap_or_else(|| Uuid::new_v4().to_string());
    metadata_put_if_absent(&transaction, "station_id", &station_id)?;

    // The package starts the service before setup gives the Station its name,
    // so a stored UNNAMED_STATION gives way to a name once there is one. A
    // real name stays (ADR-024).
    let station_name = match metadata_get(&transaction, "station_name")? {
        Some(stored) if stored != UNNAMED_STATION => stored,
        _ => {
            transaction.execute(
                "INSERT INTO station_metadata(key, value) VALUES ('station_name', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [requested_name],
            )?;
            requested_name.to_string()
        }
    };

    let created_at_unix = match metadata_get(&transaction, "created_at_unix")? {
        Some(value) => value.parse::<i64>()?,
        None => {
            let now = now_unix();
            metadata_put_if_absent(&transaction, "created_at_unix", &now.to_string())?;
            now
        }
    };

    transaction.commit()?;

    Ok(StationRecord {
        station_id,
        station_name,
        created_at_unix,
        api_version: API_VERSION,
        service_version: SERVICE_VERSION,
        capabilities: StationCapabilities::default(),
    })
}

/// Schema version this build writes to `PRAGMA user_version` (#143).
///
/// Version 1 is the layout that existed before versioning: every table is
/// created with `CREATE TABLE IF NOT EXISTS`. A future migration bumps this
/// and upgrades databases that report a lower number.
pub const STATION_SCHEMA_VERSION: i64 = 1;

/// Columns of the tables `initialize_schema` owns, as created at version 1.
/// An unversioned database is stamped as version 1 only when these match.
const STATION_SCHEMA_V1_TABLES: &[(&str, &[&str])] = &[
    ("station_metadata", &["key", "value"]),
    (
        "observed_outbound_jobs",
        &[
            "observation_id",
            "queue_id",
            "arrival_time_unix",
            "first_seen_at_unix",
            "last_seen_at_unix",
            "last_queue_name",
            "last_delivery_state",
            "sender",
            "message_size",
            "recipients_json",
            "present_in_postfix",
            "left_postfix_at_unix",
        ],
    ),
    (
        "observed_outbound_events",
        &[
            "event_id",
            "observation_id",
            "observed_at_unix",
            "event_type",
            "queue_name",
            "delivery_state",
        ],
    ),
];

/// Read `PRAGMA user_version` (0 when the database has never been stamped).
pub fn station_schema_version(connection: &Connection) -> Result<i64, AnyError> {
    Ok(connection.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn newer_schema_error(db_path: &Path, found: i64) -> AnyError {
    format!(
        "station database {} has schema version {found}, but this oceanmail-station \
         build ({SERVICE_VERSION}) understands schema version {STATION_SCHEMA_VERSION} \
         at most; refusing to start. Run a newer build, or restore a backup taken \
         by this one.",
        db_path.display()
    )
    .into()
}

fn refuse_newer_schema(connection: &Connection, db_path: &Path) -> Result<(), AnyError> {
    let found = station_schema_version(connection)?;
    if found > STATION_SCHEMA_VERSION {
        return Err(newer_schema_error(db_path, found));
    }
    Ok(())
}

/// Stamp the schema version inside the start-up transaction. A new or
/// unversioned database becomes version 1 once its tables have the v1
/// columns; a newer one (written by another process since the first check)
/// is refused.
fn record_schema_version(transaction: &Transaction<'_>, db_path: &Path) -> Result<(), AnyError> {
    let found = station_schema_version(transaction)?;
    if found > STATION_SCHEMA_VERSION {
        return Err(newer_schema_error(db_path, found));
    }
    if found == STATION_SCHEMA_VERSION {
        return Ok(());
    }
    if found != 0 {
        // Unreachable while STATION_SCHEMA_VERSION is 1; a later bump puts
        // its migrations here.
        return Err(format!(
            "station database {} has schema version {found} and no migration to \
             version {STATION_SCHEMA_VERSION} exists; refusing to start.",
            db_path.display()
        )
        .into());
    }
    verify_v1_tables(transaction, db_path)?;
    transaction.pragma_update(None, "user_version", STATION_SCHEMA_VERSION)?;
    Ok(())
}

fn verify_v1_tables(connection: &Connection, db_path: &Path) -> Result<(), AnyError> {
    for (table, expected) in STATION_SCHEMA_V1_TABLES {
        let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?1)")?;
        let present: HashSet<String> = statement
            .query_map([table], |row| row.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        let missing: Vec<&str> = expected
            .iter()
            .copied()
            .filter(|column| !present.contains(*column))
            .collect();
        if !missing.is_empty() {
            return Err(format!(
                "station database {} has no schema version, and its {table} table \
                 is missing column(s) {}; refusing to treat it as schema version \
                 {STATION_SCHEMA_VERSION}.",
                db_path.display(),
                missing.join(", ")
            )
            .into());
        }
    }
    Ok(())
}

/// Per-connection settings. Outside any transaction: SQLite ignores
/// `foreign_keys` inside one, and the journal mode cannot change inside one.
const STATION_CONNECTION_PRAGMAS: &str = "PRAGMA journal_mode=WAL;\n\
     PRAGMA foreign_keys=ON;";

fn initialize_schema(connection: &Connection) -> Result<(), AnyError> {
    connection.execute_batch(STATION_CONNECTION_PRAGMAS)?;
    create_station_tables(connection)
}

/// The tables `initialize_schema` owns (version 1). DDL is transactional in
/// SQLite, so `initialize_station` runs this inside its start-up
/// transaction, and a refused database is left without them (#143).
fn create_station_tables(connection: &Connection) -> Result<(), AnyError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS station_metadata (\n\
             key TEXT PRIMARY KEY NOT NULL,\n\
             value TEXT NOT NULL\n\
         );\n\
         CREATE TABLE IF NOT EXISTS observed_outbound_jobs (\n\
             observation_id TEXT PRIMARY KEY NOT NULL,\n\
             queue_id TEXT NOT NULL,\n\
             arrival_time_unix INTEGER NOT NULL,\n\
             first_seen_at_unix INTEGER NOT NULL,\n\
             last_seen_at_unix INTEGER NOT NULL,\n\
             last_queue_name TEXT NOT NULL,\n\
             last_delivery_state TEXT NOT NULL,\n\
             sender TEXT NOT NULL,\n\
             message_size INTEGER NOT NULL,\n\
             recipients_json TEXT NOT NULL,\n\
             present_in_postfix INTEGER NOT NULL,\n\
             left_postfix_at_unix INTEGER\n\
         );\n\
         CREATE TABLE IF NOT EXISTS observed_outbound_events (\n\
             event_id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             observation_id TEXT NOT NULL,\n\
             observed_at_unix INTEGER NOT NULL,\n\
             event_type TEXT NOT NULL,\n\
             queue_name TEXT,\n\
             delivery_state TEXT,\n\
             FOREIGN KEY(observation_id) REFERENCES observed_outbound_jobs(observation_id)\n\
         );\n\
         CREATE INDEX IF NOT EXISTS observed_outbound_events_observation_idx\n\
             ON observed_outbound_events(observation_id, event_id);",
    )?;
    Ok(())
}

/// The recipients a job has had, in the order first seen: `known` (what the
/// history already holds) plus any new address in `seen` (this snapshot),
/// with each address's delay reason taken from this snapshot when it is
/// listed. Postfix lists only the recipients it has still to deliver: once
/// one is handed on (to the OCP pipe, for one) it leaves the listing, and
/// an active job whose last recipient is done but whose queue file is not
/// yet removed lists none. Replacing the list would drop exactly the
/// recipients whose mail left Postfix, so the history never shrinks it.
fn merge_recipients(
    mut known: Vec<QueueRecipient>,
    seen: &[QueueRecipient],
) -> Vec<QueueRecipient> {
    for recipient in seen {
        match known.iter_mut().find(|k| k.address == recipient.address) {
            Some(k) => k.delay_reason.clone_from(&recipient.delay_reason),
            None => known.push(recipient.clone()),
        }
    }
    known
}

pub fn reconcile_outbound_snapshot(
    db_path: &Path,
    entries: &[OutboundQueueEntry],
    observed_at_unix: i64,
) -> Result<(), AnyError> {
    let mut connection = Connection::open(db_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    initialize_schema(&connection)?;
    // BEGIN IMMEDIATE: see the comment in initialize_station. This is the
    // path queue_observer_loop and the HTTP handler both hit concurrently,
    // so it's the site where the deferred-transaction upgrade deadlock
    // actually shows up in the live daemon.
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;

    let current_ids: HashSet<&str> = entries
        .iter()
        .map(|entry| entry.observation_id.as_str())
        .collect();

    for entry in entries {
        let existing: Option<(String, String, i64, String)> = transaction
            .query_row(
                "SELECT last_queue_name, last_delivery_state, present_in_postfix, recipients_json\n\
                 FROM observed_outbound_jobs WHERE observation_id = ?1",
                params![entry.observation_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;

        match existing {
            None => {
                let recipients_json = serde_json::to_string(&entry.recipients)?;
                transaction.execute(
                    "INSERT INTO observed_outbound_jobs(\n\
                         observation_id, queue_id, arrival_time_unix, first_seen_at_unix,\n\
                         last_seen_at_unix, last_queue_name, last_delivery_state, sender,\n\
                         message_size, recipients_json, present_in_postfix, left_postfix_at_unix\n\
                     ) VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?6, ?7, ?8, ?9, 1, NULL)",
                    params![
                        entry.observation_id,
                        entry.queue_id,
                        entry.arrival_time_unix,
                        observed_at_unix,
                        entry.queue_name,
                        entry.delivery_state,
                        entry.sender,
                        entry.message_size,
                        recipients_json,
                    ],
                )?;
                insert_outbound_event(
                    &transaction,
                    &entry.observation_id,
                    observed_at_unix,
                    "first_seen",
                    Some(&entry.queue_name),
                    Some(&entry.delivery_state),
                )?;
            }
            Some((last_queue_name, last_delivery_state, present_in_postfix, known_json)) => {
                let known: Vec<QueueRecipient> = serde_json::from_str(&known_json)?;
                let recipients_json =
                    serde_json::to_string(&merge_recipients(known, &entry.recipients))?;
                transaction.execute(
                    "UPDATE observed_outbound_jobs SET\n\
                         last_seen_at_unix = ?2, last_queue_name = ?3,\n\
                         last_delivery_state = ?4, sender = ?5, message_size = ?6,\n\
                         recipients_json = ?7, present_in_postfix = 1,\n\
                         left_postfix_at_unix = NULL\n\
                     WHERE observation_id = ?1",
                    params![
                        entry.observation_id,
                        observed_at_unix,
                        entry.queue_name,
                        entry.delivery_state,
                        entry.sender,
                        entry.message_size,
                        recipients_json,
                    ],
                )?;

                if present_in_postfix == 0 {
                    insert_outbound_event(
                        &transaction,
                        &entry.observation_id,
                        observed_at_unix,
                        "reappeared",
                        Some(&entry.queue_name),
                        Some(&entry.delivery_state),
                    )?;
                } else if last_queue_name != entry.queue_name
                    || last_delivery_state != entry.delivery_state
                {
                    insert_outbound_event(
                        &transaction,
                        &entry.observation_id,
                        observed_at_unix,
                        "queue_state_changed",
                        Some(&entry.queue_name),
                        Some(&entry.delivery_state),
                    )?;
                }
            }
        }
    }

    let mut statement = transaction.prepare(
        "SELECT observation_id, last_queue_name, last_delivery_state\n\
         FROM observed_outbound_jobs WHERE present_in_postfix = 1",
    )?;
    let present_rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    drop(statement);

    for (observation_id, queue_name, delivery_state) in present_rows {
        if current_ids.contains(observation_id.as_str()) {
            continue;
        }

        transaction.execute(
            "UPDATE observed_outbound_jobs SET\n\
                 present_in_postfix = 0, left_postfix_at_unix = ?2\n\
             WHERE observation_id = ?1",
            params![observation_id, observed_at_unix],
        )?;
        insert_outbound_event(
            &transaction,
            &observation_id,
            observed_at_unix,
            "left_postfix_queue",
            Some(&queue_name),
            Some(&delivery_state),
        )?;
    }

    transaction.commit()?;
    Ok(())
}

fn insert_outbound_event(
    transaction: &Transaction<'_>,
    observation_id: &str,
    observed_at_unix: i64,
    event_type: &str,
    queue_name: Option<&str>,
    delivery_state: Option<&str>,
) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT INTO observed_outbound_events(\n\
             observation_id, observed_at_unix, event_type, queue_name, delivery_state\n\
         ) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            observation_id,
            observed_at_unix,
            event_type,
            queue_name,
            delivery_state
        ],
    )?;
    Ok(())
}

pub fn load_outbound_history(db_path: &Path) -> Result<OutboundQueueHistory, AnyError> {
    let connection = Connection::open(db_path)?;
    connection.busy_timeout(std::time::Duration::from_secs(5))?;
    initialize_schema(&connection)?;

    let mut job_statement = connection.prepare(
        "SELECT observation_id, queue_id, arrival_time_unix, first_seen_at_unix,\n\
                last_seen_at_unix, last_queue_name, last_delivery_state, sender,\n\
                message_size, recipients_json, present_in_postfix, left_postfix_at_unix\n\
         FROM observed_outbound_jobs ORDER BY first_seen_at_unix, observation_id",
    )?;
    let raw_jobs = job_statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, String>(9)?,
                row.get::<_, i64>(10)?,
                row.get::<_, Option<i64>>(11)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut jobs = Vec::with_capacity(raw_jobs.len());
    for raw in raw_jobs {
        let recipients: Vec<QueueRecipient> = serde_json::from_str(&raw.9)?;
        let present_in_postfix = raw.10 != 0;
        jobs.push(OutboundQueueHistoryJob {
            observation_id: raw.0,
            queue_id: raw.1,
            arrival_time_unix: raw.2,
            first_seen_at_unix: raw.3,
            last_seen_at_unix: raw.4,
            last_queue_name: raw.5,
            last_delivery_state: raw.6,
            sender: raw.7,
            message_size: raw.8,
            recipients,
            present_in_postfix,
            left_postfix_at_unix: raw.11,
            evidence_state: if present_in_postfix {
                "present_in_postfix".to_string()
            } else {
                "left_postfix_queue".to_string()
            },
        });
    }

    let mut event_statement = connection.prepare(
        "SELECT event_id, observation_id, observed_at_unix, event_type,\n\
                queue_name, delivery_state\n\
         FROM observed_outbound_events ORDER BY event_id",
    )?;
    let events = event_statement
        .query_map([], |row| {
            Ok(OutboundQueueEvent {
                event_id: row.get(0)?,
                observation_id: row.get(1)?,
                observed_at_unix: row.get(2)?,
                event_type: row.get(3)?,
                queue_name: row.get(4)?,
                delivery_state: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    Ok(OutboundQueueHistory {
        source: "station-sqlite-postfix-evidence",
        jobs,
        events,
    })
}

fn metadata_get(transaction: &Transaction<'_>, key: &str) -> rusqlite::Result<Option<String>> {
    transaction
        .query_row(
            "SELECT value FROM station_metadata WHERE key = ?1",
            params![key],
            |row| row.get(0),
        )
        .optional()
}

fn metadata_put_if_absent(
    transaction: &Transaction<'_>,
    key: &str,
    value: &str,
) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT OR IGNORE INTO station_metadata(key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

pub fn parse_loopback_bind(value: &str) -> Result<SocketAddr, AnyError> {
    let address: SocketAddr = value.parse()?;
    if !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "Phase 4 refuses non-loopback API bind {address}; authentication/LAN exposure are not implemented"
            ),
        )
        .into());
    }
    Ok(address)
}

pub fn default_state_db_path() -> PathBuf {
    if let Ok(path) = env::var("OCEANMAIL_STATE_DB") {
        return PathBuf::from(path);
    }

    if let Ok(base) = env::var("XDG_STATE_HOME") {
        return PathBuf::from(base)
            .join("oceanmail-station")
            .join("station.db");
    }

    if let Ok(home) = env::var("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("oceanmail-station")
            .join("station.db");
    }

    PathBuf::from("station.db")
}

/// The name of a Station that `oceanmail-station-setup` has not named yet.
pub const UNNAMED_STATION: &str = "oceanmail-station";

/// `OCEANMAIL_STATION_NAME`, which setup writes, or [`UNNAMED_STATION`]. Not
/// the host name: a stored name is kept for good.
pub fn default_station_name() -> String {
    env::var("OCEANMAIL_STATION_NAME")
        .ok()
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| UNNAMED_STATION.to_string())
}

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn station_identity_survives_restart() {
        let root = env::temp_dir().join(format!("oceanmail-station-test-{}", Uuid::new_v4()));
        let db = root.join("station.db");

        let first = initialize_station(&db, "first-name").expect("first initialization");
        let second = initialize_station(&db, "different-name").expect("second initialization");

        assert_eq!(first.station_id, second.station_id);
        assert_eq!(first.station_name, "first-name");
        assert_eq!(second.station_name, "first-name");
        assert_eq!(first.created_at_unix, second.created_at_unix);

        let _ = fs::remove_dir_all(root);
    }

    /// The package starts the service before setup: the first name given
    /// replaces the placeholder, and no later one replaces that.
    #[test]
    fn setup_names_a_station_that_already_started() {
        let (root, db) = schema_test_db("unnamed");
        let first = initialize_station(&db, UNNAMED_STATION).expect("before setup");
        assert_eq!(first.station_name, UNNAMED_STATION);
        let named = initialize_station(&db, "wkrp").expect("after setup");
        assert_eq!(named.station_name, "wkrp");
        assert_eq!(named.station_id, first.station_id);
        for later in [UNNAMED_STATION, "kslw"] {
            let again = initialize_station(&db, later).expect("restart");
            assert_eq!(again.station_name, "wkrp");
        }
        let _ = fs::remove_dir_all(root);
    }

    fn schema_test_db(label: &str) -> (PathBuf, PathBuf) {
        let root = env::temp_dir().join(format!("oceanmail-schema-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create test dir");
        let db = root.join("station.db");
        (root, db)
    }

    fn user_version(db: &Path) -> i64 {
        station_schema_version(&Connection::open(db).expect("open")).expect("user_version")
    }

    #[test]
    fn new_database_records_schema_version() {
        let (root, db) = schema_test_db("new");
        initialize_station(&db, "new-db").expect("initialize");
        assert_eq!(user_version(&db), STATION_SCHEMA_VERSION);
        // A restart keeps the version and the identity.
        initialize_station(&db, "new-db").expect("restart");
        assert_eq!(user_version(&db), STATION_SCHEMA_VERSION);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unversioned_database_is_verified_and_stamped_version_1() {
        let (root, db) = schema_test_db("unversioned");
        {
            // A database as written before #143: same tables, user_version 0.
            let connection = Connection::open(&db).expect("open");
            initialize_schema(&connection).expect("pre-#143 schema");
            connection
                .execute(
                    "INSERT INTO station_metadata(key, value) VALUES ('station_id', 'legacy-id'),\
                     ('station_name', 'legacy-name'), ('created_at_unix', '1700000000')",
                    [],
                )
                .expect("legacy metadata");
        }
        assert_eq!(user_version(&db), 0);

        let station = initialize_station(&db, "ignored").expect("initialize legacy");
        assert_eq!(station.station_id, "legacy-id");
        assert_eq!(station.station_name, "legacy-name");
        assert_eq!(station.created_at_unix, 1_700_000_000);
        assert_eq!(user_version(&db), 1);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn unversioned_database_with_unexpected_table_is_refused() {
        let (root, db) = schema_test_db("mismatch");
        Connection::open(&db)
            .expect("open")
            .execute_batch("CREATE TABLE station_metadata (key TEXT PRIMARY KEY NOT NULL);")
            .expect("odd table");

        let error = initialize_station(&db, "mismatch")
            .expect_err("a table without the v1 columns must not be stamped")
            .to_string();
        assert!(error.contains("no schema version"), "{error}");
        assert!(error.contains("station_metadata"), "{error}");
        assert!(error.contains("value"), "{error}");
        assert_eq!(user_version(&db), 0, "a refused database stays unversioned");
        assert_eq!(
            table_names(&db),
            vec!["station_metadata".to_string()],
            "a refused database gets none of the other v1 tables"
        );
        let _ = fs::remove_dir_all(root);
    }

    fn table_names(db: &Path) -> Vec<String> {
        let connection = Connection::open(db).expect("open");
        let mut statement = connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .expect("prepare");
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .expect("query")
            .collect::<Result<_, _>>()
            .expect("names")
    }

    /// The Codex/Six race (#406 B2): another process stamps a newer version
    /// after the first check. The start-up transaction must refuse it and
    /// leave none of the v1 tables behind. A busy handler on the station's
    /// connection cannot be hooked here, so the newer version is set while a
    /// second connection holds the write lock, and released once the first
    /// check has passed (the station waits for the lock in BEGIN IMMEDIATE).
    #[test]
    fn newer_version_written_before_the_lock_is_refused_with_no_tables_left() {
        let (root, db) = schema_test_db("race");
        let mut other = Connection::open(&db).expect("open other");
        other
            .execute_batch("PRAGMA journal_mode=WAL;")
            .expect("wal");
        let hold = other
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .expect("hold the write lock");
        hold.pragma_update(None, "user_version", STATION_SCHEMA_VERSION + 1)
            .expect("newer version, not yet committed");

        let db_for_station = db.clone();
        let station = std::thread::spawn(move || initialize_station(&db_for_station, "race"));
        // The station's first check reads the committed version (0), then
        // waits for the write lock. Commit the newer version under it.
        std::thread::sleep(std::time::Duration::from_millis(300));
        hold.commit().expect("commit newer version");

        let error = station
            .join()
            .expect("station thread")
            .expect_err("a version stamped before the lock must be refused")
            .to_string();
        assert!(error.contains("refusing to start"), "{error}");
        assert_eq!(user_version(&db), STATION_SCHEMA_VERSION + 1);
        assert!(
            table_names(&db).is_empty(),
            "no v1 tables left: {:?}",
            table_names(&db)
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn newer_database_is_refused_at_start_and_left_untouched() {
        let (root, db) = schema_test_db("too-new");
        let newer = STATION_SCHEMA_VERSION + 1;
        Connection::open(&db)
            .expect("open")
            .pragma_update(None, "user_version", newer)
            .expect("set newer version");

        let error = initialize_station(&db, "too-new")
            .expect_err("a newer schema must be refused")
            .to_string();
        assert!(
            error.contains(&format!("schema version {newer}")),
            "{error}"
        );
        assert!(error.contains("refusing to start"), "{error}");
        assert!(error.contains(&db.display().to_string()), "{error}");

        let connection = Connection::open(&db).expect("reopen");
        assert_eq!(station_schema_version(&connection).expect("version"), newer);
        let tables: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .expect("count tables");
        assert_eq!(tables, 0, "no tables are created in a refused database");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn parses_postfix_json_lines_and_ignores_unknown_fields() {
        let input = concat!(
            "{\"queue_name\":\"deferred\",\"queue_id\":\"ABC123\",\"arrival_time\":1700000000,\"message_size\":572,\"sender\":\"alice@stationa.test\",\"future_field\":true,\"recipients\":[{\"address\":\"bob@stationb.test\",\"delay_reason\":\"deferred transport\"}]}\n",
            "{\"queue_name\":\"active\",\"queue_id\":\"XYZ789\",\"arrival_time\":1700000010,\"message_size\":640,\"sender\":\"carol@stationa.test\",\"recipients\":[{\"address\":\"dave@stationb.test\"}]}\n"
        );

        let entries = parse_postqueue_json_lines(input, "station-uuid").expect("parse queue");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].delivery_state, "deferred");
        assert_eq!(
            entries[0].recipients[0].delay_reason.as_deref(),
            Some("deferred transport")
        );
        assert_eq!(entries[1].delivery_state, "selected_for_delivery");
        assert!(entries[1].observation_id.contains("XYZ789"));
    }

    #[test]
    fn observation_id_survives_postfix_queue_state_transition() {
        let deferred = "{\"queue_name\":\"deferred\",\"queue_id\":\"ABC123\",\"arrival_time\":1700000000,\"message_size\":572,\"sender\":\"alice@stationa.test\",\"recipients\":[{\"address\":\"bob@stationb.test\"}]}\n";
        let active = "{\"queue_name\":\"active\",\"queue_id\":\"ABC123\",\"arrival_time\":1700000000,\"message_size\":572,\"sender\":\"alice@stationa.test\",\"recipients\":[{\"address\":\"bob@stationb.test\"}]}\n";

        let deferred_entry = parse_postqueue_json_lines(deferred, "station-uuid")
            .expect("parse deferred")
            .remove(0);
        let active_entry = parse_postqueue_json_lines(active, "station-uuid")
            .expect("parse active")
            .remove(0);

        assert_eq!(deferred_entry.observation_id, active_entry.observation_id);
        assert_eq!(deferred_entry.delivery_state, "deferred");
        assert_eq!(active_entry.delivery_state, "selected_for_delivery");
    }

    #[test]
    fn durable_history_records_evidence_without_claiming_delivery() {
        let root = env::temp_dir().join(format!("oceanmail-history-test-{}", Uuid::new_v4()));
        let db = root.join("station.db");
        let station = initialize_station(&db, "history-test").expect("initialize station");

        let deferred = "{\"queue_name\":\"deferred\",\"queue_id\":\"ABC123\",\"arrival_time\":1700000000,\"message_size\":572,\"sender\":\"alice@stationa.test\",\"recipients\":[{\"address\":\"bob@stationb.test\"}]}\n";
        let active = "{\"queue_name\":\"active\",\"queue_id\":\"ABC123\",\"arrival_time\":1700000000,\"message_size\":572,\"sender\":\"alice@stationa.test\",\"recipients\":[{\"address\":\"bob@stationb.test\"}]}\n";

        let deferred_entries = parse_postqueue_json_lines(deferred, &station.station_id).unwrap();
        reconcile_outbound_snapshot(&db, &deferred_entries, 100).unwrap();

        let active_entries = parse_postqueue_json_lines(active, &station.station_id).unwrap();
        reconcile_outbound_snapshot(&db, &active_entries, 110).unwrap();
        reconcile_outbound_snapshot(&db, &[], 120).unwrap();

        let history_after_leave = load_outbound_history(&db).unwrap();
        assert_eq!(history_after_leave.jobs.len(), 1);
        let job = &history_after_leave.jobs[0];
        assert!(!job.present_in_postfix);
        assert_eq!(job.first_seen_at_unix, 100);
        assert_eq!(job.last_seen_at_unix, 110);
        assert_eq!(job.left_postfix_at_unix, Some(120));
        assert_eq!(job.evidence_state, "left_postfix_queue");
        assert_eq!(job.last_delivery_state, "selected_for_delivery");
        assert_eq!(
            history_after_leave
                .events
                .iter()
                .map(|event| event.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["first_seen", "queue_state_changed", "left_postfix_queue"]
        );
        assert!(history_after_leave
            .events
            .iter()
            .all(|event| !event.event_type.contains("delivered")
                && !event.event_type.contains("transmitted")));

        reconcile_outbound_snapshot(&db, &deferred_entries, 130).unwrap();
        let history_after_return = load_outbound_history(&db).unwrap();
        assert!(history_after_return.jobs[0].present_in_postfix);
        assert_eq!(history_after_return.jobs[0].left_postfix_at_unix, None);
        assert_eq!(
            history_after_return.events.last().unwrap().event_type,
            "reappeared"
        );

        let reopened = load_outbound_history(&db).unwrap();
        assert_eq!(reopened.jobs.len(), 1);
        assert_eq!(reopened.events.len(), 4);

        let _ = fs::remove_dir_all(root);
    }

    /// Postfix lists only the recipients still to deliver. The packaged
    /// two-Station test failed with "no job for recipient" when the
    /// observer polled between the OCP pipe taking the mail and Postfix
    /// removing the queue file: the active job then lists no recipients
    /// (the line below is real `postqueue -j` output from Postfix 3.8 in
    /// that window), and the history used to replace bob with nothing.
    #[test]
    fn history_keeps_recipients_postfix_no_longer_lists() {
        let root = env::temp_dir().join(format!("oceanmail-history-test-{}", Uuid::new_v4()));
        let db = root.join("station.db");
        let station = initialize_station(&db, "history-test").expect("initialize station");
        let snapshot = |line: &str, at: i64| {
            let entries = parse_postqueue_json_lines(line, &station.station_id).unwrap();
            reconcile_outbound_snapshot(&db, &entries, at).unwrap();
        };
        fn addresses(job: &OutboundQueueHistoryJob) -> Vec<(&str, Option<&str>)> {
            job.recipients
                .iter()
                .map(|r| (r.address.as_str(), r.delay_reason.as_deref()))
                .collect()
        }

        // One recipient: held, then active with its recipient done, then gone.
        snapshot("{\"queue_name\": \"deferred\", \"queue_id\": \"66C8B9236C\", \"arrival_time\": 1797182892, \"message_size\": 247, \"forced_expire\": false, \"sender\": \"alice@stationa.test\", \"recipients\": [{\"address\": \"bob@stationb.test\", \"delay_reason\": \"deferred transport\"}]}", 100);
        snapshot("{\"queue_name\": \"active\", \"queue_id\": \"66C8B9236C\", \"arrival_time\": 1797182892, \"message_size\": 247, \"forced_expire\": false, \"sender\": \"alice@stationa.test\", \"recipients\": []}", 110);
        snapshot("", 120);
        let history = load_outbound_history(&db).unwrap();
        assert_eq!(history.jobs.len(), 1);
        assert_eq!(history.jobs[0].evidence_state, "left_postfix_queue");
        assert_eq!(
            addresses(&history.jobs[0]),
            vec![("bob@stationb.test", Some("deferred transport"))]
        );

        // Two recipients: bob is handed on and leaves the listing while
        // carol waits; carol's delay reason follows the latest snapshot.
        snapshot("{\"queue_name\": \"active\", \"queue_id\": \"B2\", \"arrival_time\": 1797182900, \"message_size\": 300, \"sender\": \"alice@stationa.test\", \"recipients\": [{\"address\": \"bob@stationb.test\"}, {\"address\": \"carol@stationc.test\"}]}", 130);
        snapshot("{\"queue_name\": \"deferred\", \"queue_id\": \"B2\", \"arrival_time\": 1797182900, \"message_size\": 300, \"sender\": \"alice@stationa.test\", \"recipients\": [{\"address\": \"carol@stationc.test\", \"delay_reason\": \"deferred transport\"}]}", 140);
        let history = load_outbound_history(&db).unwrap();
        let job = history.jobs.iter().find(|j| j.queue_id == "B2").unwrap();
        assert!(job.present_in_postfix);
        assert_eq!(
            addresses(job),
            vec![
                ("bob@stationb.test", None),
                ("carol@stationc.test", Some("deferred transport"))
            ]
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn empty_postfix_queue_is_valid() {
        let entries = parse_postqueue_json_lines("\n", "station-uuid").expect("empty queue");
        assert!(entries.is_empty());
    }

    #[test]
    fn loopback_binding_is_required() {
        assert!(parse_loopback_bind("127.0.0.1:8080").is_ok());
        assert!(parse_loopback_bind("[::1]:8080").is_ok());
        assert!(parse_loopback_bind("0.0.0.0:8080").is_err());
    }

    #[test]
    fn non_loopback_and_malformed_binds_are_rejected() {
        // A private-LAN address is not loopback and must be refused in Phase 4
        // (no authentication / LAN exposure implemented yet).
        for value in [
            "192.168.1.10:8080",
            "10.0.0.1:8080",
            "0.0.0.0:8080",
            "[::]:8080",
            "example.test:8080", // not an IP:port at all
            "127.0.0.1",         // missing port
            "",
        ] {
            assert!(
                parse_loopback_bind(value).is_err(),
                "must reject non-loopback/malformed bind {value:?}"
            );
        }
        // IPv4-mapped IPv6 loopback and an alternate loopback host are still loopback.
        assert!(parse_loopback_bind("127.0.0.2:9000").is_ok());
    }

    #[test]
    fn classify_queue_state_maps_every_known_postfix_queue() {
        // These strings are the Station's evidence vocabulary for a Postfix
        // queue observation. Pin every mapping so a rename can't silently
        // change what a recorded observation means.
        assert_eq!(classify_queue_state("active"), "selected_for_delivery");
        assert_eq!(classify_queue_state("deferred"), "deferred");
        assert_eq!(classify_queue_state("hold"), "held");
        assert_eq!(classify_queue_state("corrupt"), "error");
        assert_eq!(classify_queue_state("incoming"), "queued");
        assert_eq!(classify_queue_state("maildrop"), "queued");
        // An unknown/novel queue name must fall back to the weakest claim
        // ("queued"), never to a stronger delivery-implying state.
        for unknown in ["", "bounce", "future_queue", "ACTIVE"] {
            assert_eq!(
                classify_queue_state(unknown),
                "queued",
                "unknown queue {unknown:?} must degrade to the weakest claim"
            );
        }
    }

    #[test]
    fn malformed_postqueue_line_fails_closed_with_line_number() {
        // A single bad line must reject the whole snapshot (fail closed), not
        // silently drop the bad entry and keep the good ones — a partial parse
        // would under-report the queue and corrupt the evidence record.
        let input = concat!(
            "{\"queue_name\":\"deferred\",\"queue_id\":\"OK1\",\"arrival_time\":1,\"message_size\":1,\"sender\":\"a@b.test\"}\n",
            "{not valid json}\n"
        );
        let err = parse_postqueue_json_lines(input, "station-uuid")
            .expect_err("a malformed line must fail the whole parse");
        assert!(
            err.contains("line 2"),
            "error should name the offending line, got: {err}"
        );

        // A line missing a required field also fails (serde, no default).
        let missing_field =
            "{\"queue_id\":\"X\",\"arrival_time\":1,\"message_size\":1,\"sender\":\"a@b.test\"}\n";
        assert!(parse_postqueue_json_lines(missing_field, "s").is_err());
    }

    #[test]
    fn blank_lines_between_entries_are_skipped() {
        let input = "\n   \n{\"queue_name\":\"active\",\"queue_id\":\"Q\",\"arrival_time\":1,\"message_size\":1,\"sender\":\"a@b.test\"}\n\n";
        let entries = parse_postqueue_json_lines(input, "s").expect("parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].queue_id, "Q");
    }

    #[test]
    fn service_unavailable_error_renders_as_503_json() {
        let response =
            ApiError::ServiceUnavailable("postqueue missing".to_string()).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[test]
    fn history_on_fresh_db_is_empty_but_well_formed() {
        let root = env::temp_dir().join(format!("oceanmail-empty-history-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).expect("create temp dir");
        let db = root.join("station.db");
        // load_outbound_history initializes the schema itself, so it must work
        // on a database file that has never seen a snapshot.
        let history = load_outbound_history(&db).expect("empty history loads");
        assert!(history.jobs.is_empty());
        assert!(history.events.is_empty());
        assert_eq!(history.source, "station-sqlite-postfix-evidence");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reobservation_without_queue_change_records_no_event() {
        // Re-seeing the same job in the same queue state must NOT invent an
        // event. Only a real queue/state transition, departure or reappearance
        // is evidence; a steady observation is not.
        let root = env::temp_dir().join(format!("oceanmail-noevent-{}", Uuid::new_v4()));
        let db = root.join("station.db");
        let station = initialize_station(&db, "noevent-test").expect("init");
        let line = "{\"queue_name\":\"deferred\",\"queue_id\":\"ABC\",\"arrival_time\":1700000000,\"message_size\":10,\"sender\":\"a@b.test\",\"recipients\":[{\"address\":\"c@d.test\"}]}\n";
        let entries = parse_postqueue_json_lines(line, &station.station_id).unwrap();

        reconcile_outbound_snapshot(&db, &entries, 100).unwrap();
        reconcile_outbound_snapshot(&db, &entries, 110).unwrap(); // identical re-observation
        let history = load_outbound_history(&db).unwrap();

        assert_eq!(history.jobs.len(), 1);
        assert_eq!(history.jobs[0].last_seen_at_unix, 110, "last_seen advances");
        assert_eq!(history.jobs[0].first_seen_at_unix, 100);
        assert_eq!(
            history
                .events
                .iter()
                .map(|e| e.event_type.as_str())
                .collect::<Vec<_>>(),
            vec!["first_seen"],
            "a steady re-observation must add no further event"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn recipient_delay_reason_round_trips_through_evidence_store() {
        // delay_reason is Option and is skipped when None; make sure both the
        // present and absent cases survive the JSON column round-trip.
        let root = env::temp_dir().join(format!("oceanmail-rcpt-{}", Uuid::new_v4()));
        let db = root.join("station.db");
        let station = initialize_station(&db, "rcpt-test").expect("init");
        let line = "{\"queue_name\":\"deferred\",\"queue_id\":\"R\",\"arrival_time\":1,\"message_size\":1,\"sender\":\"a@b.test\",\"recipients\":[{\"address\":\"with@d.test\",\"delay_reason\":\"connection timed out\"},{\"address\":\"without@d.test\"}]}\n";
        let entries = parse_postqueue_json_lines(line, &station.station_id).unwrap();
        reconcile_outbound_snapshot(&db, &entries, 1).unwrap();

        let history = load_outbound_history(&db).unwrap();
        let recipients = &history.jobs[0].recipients;
        assert_eq!(recipients.len(), 2);
        assert_eq!(
            recipients[0].delay_reason.as_deref(),
            Some("connection timed out")
        );
        assert_eq!(recipients[1].delay_reason, None);
        let _ = fs::remove_dir_all(root);
    }
}
