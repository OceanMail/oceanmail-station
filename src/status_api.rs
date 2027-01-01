//! Read-only link/radio status and per-message evidence trail.
//!
//! Every route authenticates (Phase 4J bearer) and checks an explicit Station
//! permission before any database lookup. The daemon still binds loopback
//! only; see docs/STATION_STATUS_API.md and the proposed ADR-013 for LAN.
//!
//! Evidence rules (AGENTS.md "Evidence truthfulness"):
//! - Each trail step is filled only from its own recorder's rows.
//! - A step with no row stays `recorded: false`, even when a later step is
//!   recorded. Nothing is inferred backwards or forwards.
//! - Steps with no recorder at all (`sent_over_link`,
//!   `remote_mailbox_receipt_observed`, `returned_remote_receipt_observed`,
//!   `read_by_recipient`) are always empty and say so.
//! - The OCP link (`oceanmail-ocp station`) keeps its custody and hand-off
//!   records in its spool state directory, not in this database. This API
//!   reads them read-only and bounded (see `scan_ocp_spool`): aggregate counts
//!   in the link view, and per-message OCP steps joined by Message-ID and
//!   fingerprint in the evidence trail. It never writes to the spool.
//!   Session attempts are still not recorded anywhere this API can read.
//! - The outbound queue routes (station #133) list `SPOOL/out/PEER` read-only:
//!   item count, bytes and oldest item per peer. That is queued, not sent.
//!   A queue that cannot be read is `unknown` with null counts, never zero.

use crate::auth::{private_response, AccountPermission, AuthError, LabAuth, StationPermission};
use crate::ocp::session::PeerAuthStatus;
use crate::ocp_live_session::LiveState;
use crate::ocp_waiting::WaitingItems;
use crate::radio_observer::SharedRadioObservation;
use crate::status_summary::{queue_reading, IndicatorState, SharedQueueObserverStatus};
use axum::{
    extract::{Path as ApiPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const DEFAULT_ATTEMPT_LIMIT: usize = 50;
pub const MAX_ATTEMPT_LIMIT: usize = 500;
const MAX_ID_LEN: usize = 512;

#[derive(Clone)]
pub struct StatusApiState {
    pub db_path: PathBuf,
    /// OCP spool state directory (`OCEANMAIL_OCP_STATE_DIR`), read-only.
    pub ocp_state_dir: PathBuf,
    pub auth: LabAuth,
    pub radio: SharedRadioObservation,
    /// The background Postfix queue observer: says whether the queue flags
    /// in the database are current.
    pub queue: SharedQueueObserverStatus,
}

pub fn build_status_router(state: StatusApiState) -> Router {
    Router::new()
        .route("/api/v1/link", get(link_summary))
        .route("/api/v1/link/airtime", get(link_airtime))
        .route("/api/v1/link/attempts", get(link_attempts))
        .route("/api/v1/link/outbound-queue", get(outbound_queue))
        .route(
            "/api/v1/link/outbound-queue/summary",
            get(outbound_queue_summary),
        )
        .route("/api/v1/messages/evidence", get(evidence_by_message_id))
        .route(
            "/api/v1/messages/{observation_id}/evidence",
            get(evidence_by_observation_id),
        )
        .route("/api/v1/accounts/{account_id}/sent", get(account_sent))
        .route(
            "/api/v1/accounts/{account_id}/dashboard",
            get(account_dashboard),
        )
        .route(
            "/api/v1/accounts/{account_id}/messages/evidence",
            get(account_evidence_by_message_id),
        )
        .route(
            "/api/v1/accounts/{account_id}/messages/{observation_id}/evidence",
            get(account_evidence_by_observation_id),
        )
        .with_state(state)
}

// ---------------------------------------------------------------- errors

#[derive(Debug)]
pub enum StatusError {
    Auth(AuthError),
    NotFound,
    BadRequest(&'static str),
    Unavailable,
}

impl From<AuthError> for StatusError {
    fn from(value: AuthError) -> Self {
        Self::Auth(value)
    }
}

impl IntoResponse for StatusError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(err) => err.into_response(),
            Self::NotFound => {
                private_response(json!({"error": "not_found"}), StatusCode::NOT_FOUND)
            }
            Self::BadRequest(reason) => private_response(
                json!({"error": "bad_request", "message": reason}),
                StatusCode::BAD_REQUEST,
            ),
            // Never echo SQLite/path details to a LAN-facing client later.
            Self::Unavailable => private_response(
                json!({"error": "service_unavailable"}),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        }
    }
}

fn authorize(
    state: &StatusApiState,
    headers: &HeaderMap,
    permission: StationPermission,
) -> Result<(), StatusError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context.require_station(permission)?;
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, StatusError> + Send + 'static,
) -> Result<T, StatusError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| StatusError::Unavailable)?
}

fn open(db_path: &std::path::Path) -> Result<Connection, StatusError> {
    let connection = Connection::open(db_path).map_err(|_| StatusError::Unavailable)?;
    connection
        .busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|_| StatusError::Unavailable)?;
    Ok(connection)
}

fn table_present(connection: &Connection, table: &str) -> Result<bool, StatusError> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()
        .map(|row| row.is_some())
        .map_err(|_| StatusError::Unavailable)
}

fn db<T>(result: rusqlite::Result<T>) -> Result<T, StatusError> {
    result.map_err(|_| StatusError::Unavailable)
}

// ---------------------------------------------------------------- link

#[derive(Debug, Serialize)]
pub struct LinkSummary {
    pub source: &'static str,
    pub observed_at_unix: i64,
    /// True only when the OCP spool state directory exists and is readable.
    /// It says the recorder's directory is there, not that a link worked.
    pub transport_recorder_present: bool,
    /// Always empty: the link view carries no peer-correlated detail.
    pub remote_systems: Vec<Value>,
    /// Aggregate counts per OCP evidence kind. No sender, recipient,
    /// Message-ID, fingerprint or peer.
    pub ocp_spool: OcpLinkView,
    pub radio: Value,
    /// Today's metered OCP airtime (station #681), from the `ocp_airtime`
    /// ledger in the Station database, read-only. `null` when there is no
    /// ledger there (the link is not metering into this database), and
    /// also `null` with `airtime_error` set when it can't be read: never
    /// zeros for a ledger that isn't there. Local counting only, no
    /// balances.
    pub airtime: Option<AirtimeToday>,
    /// Set only when the airtime ledger can't be read: a fixed text, no
    /// path or database detail.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub airtime_error: Option<&'static str>,
    /// The OCP session that runs now (station #810), `null` when the
    /// daemon shows none. See [`session_view`].
    pub session: Option<Value>,
    /// Set only when the session file can't be read: a fixed text.
    /// `session` is then `null`, and whether one runs is unknown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_error: Option<&'static str>,
    pub not_available: Vec<&'static str>,
    /// Things an operator should know about what the counts leave out.
    /// Fixed texts only: no path, peer or message detail.
    pub warnings: Vec<&'static str>,
    pub note: &'static str,
}

/// One UTC day's metered airtime, in whole seconds (rounded down).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct AirtimeToday {
    /// `unix / 86400` of the day shown.
    pub utc_day: i64,
    /// Calls this Station placed: dial, session and teardown.
    pub placed_s: u64,
    /// Sessions a peer placed and this Station answered.
    pub answered_s: u64,
}

const AIRTIME_UNREADABLE: &str =
    "unknown: the airtime ledger (ocp_airtime) in the Station database could not be read";

/// Today's airtime for the link view: the day's totals, `None` with no
/// ledger, or the fixed error text when it can't be read.
pub fn airtime_today(
    db_path: &Path,
    now_unix: i64,
) -> (Option<AirtimeToday>, Option<&'static str>) {
    let day = crate::ocp_airtime::utc_day(now_unix);
    match crate::ocp_airtime::read_day(db_path, day) {
        Ok(Some(d)) => (
            Some(AirtimeToday {
                utc_day: day,
                placed_s: d.placed.as_secs(),
                answered_s: d.answered.as_secs(),
            }),
            None,
        ),
        Ok(None) => (None, None),
        Err(_) => (None, Some(AIRTIME_UNREADABLE)),
    }
}

/// The running session for the link view, from the file the OCP daemon
/// refreshes in `ocp_state_dir`. A file that is no longer refreshed gives
/// `{"state": "stale"}` without figures: it does not show that a session
/// runs. No peer, address or fingerprint.
pub fn session_view(ocp_state_dir: &Path, now_unix: i64) -> (Option<Value>, Option<&'static str>) {
    match crate::ocp_live_session::read(ocp_state_dir, now_unix) {
        Ok(LiveState::None) => (None, None),
        Ok(LiveState::Stale { updated_unix }) => (
            Some(json!({"state": "stale", "updated_unix": updated_unix})),
            None,
        ),
        Ok(LiveState::Running(live)) => {
            let mut view = json!(live);
            view["state"] = json!("running");
            (Some(view), None)
        }
        Err(e) => (None, Some(e)),
    }
}

/// Days `/api/v1/link/airtime` gives when `days` is not set (station #750).
pub const DEFAULT_AIRTIME_DAYS: u32 = 7;
/// The most days it gives: the ledger's [`KEEP_DAYS`](crate::ocp_airtime::KEEP_DAYS)
/// (station #734), so every day asked for is one the ledger still keeps.
pub const MAX_AIRTIME_DAYS: u32 = crate::ocp_airtime::KEEP_DAYS as u32;
const AIRTIME_DAYS_INVALID: &str = "days must be a whole number 1..=400";

/// `days` as given: parsed by [`airtime_days_param`], so that anything
/// but a whole number in range gets the one fixed text.
#[derive(Debug, Deserialize)]
pub struct AirtimeQuery {
    days: Option<String>,
}

/// `days=N`: digits only, 1 to [`MAX_AIRTIME_DAYS`]; absent is
/// [`DEFAULT_AIRTIME_DAYS`].
pub fn airtime_days_param(raw: Option<&str>) -> Result<u32, StatusError> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_AIRTIME_DAYS);
    };
    raw.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| raw.parse::<u32>().ok())
        .flatten()
        .filter(|n| (1..=MAX_AIRTIME_DAYS).contains(n))
        .ok_or(StatusError::BadRequest(AIRTIME_DAYS_INVALID))
}

/// Metered airtime for each of `days` UTC days, today first.
#[derive(Debug, Serialize)]
pub struct LinkAirtime {
    pub observed_at_unix: i64,
    pub days: u32,
    /// One entry per day from today back, zeros for a day with no row.
    /// `null` with no ledger, and `null` with `airtime_error` when it
    /// can't be read, as in the link view (station #681).
    pub airtime: Option<Vec<AirtimeToday>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub airtime_error: Option<&'static str>,
}

/// `days` UTC days of airtime from the day of `now_unix` back: the
/// entries, `None` with no ledger, or the fixed error text.
pub fn airtime_days(
    db_path: &Path,
    now_unix: i64,
    days: u32,
) -> (Option<Vec<AirtimeToday>>, Option<&'static str>) {
    let today = crate::ocp_airtime::utc_day(now_unix);
    match crate::ocp_airtime::read_days(db_path, today, days) {
        Ok(Some(rows)) => (
            Some(
                rows.into_iter()
                    .map(|(utc_day, d)| AirtimeToday {
                        utc_day,
                        placed_s: d.placed.as_secs(),
                        answered_s: d.answered.as_secs(),
                    })
                    .collect(),
            ),
            None,
        ),
        Ok(None) => (None, None),
        Err(_) => (None, Some(AIRTIME_UNREADABLE)),
    }
}

async fn link_airtime(
    State(state): State<StatusApiState>,
    Query(query): Query<AirtimeQuery>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let days = airtime_days_param(query.days.as_deref())?;
    let now = crate::now_unix();
    let db_path = state.db_path.clone();
    let (airtime, airtime_error) = blocking(move || Ok(airtime_days(&db_path, now, days))).await?;
    Ok(private_response(
        LinkAirtime {
            observed_at_unix: now,
            days,
            airtime,
            airtime_error,
        },
        StatusCode::OK,
    ))
}

const LINK_NOTE: &str = "The Station's link is OCP over Mercury (oceanmail-ocp.service). It records \
custody and hand-off in its spool state directory (custody-received.jsonl, custody-given.jsonl, \
handed-to-postfix.jsonl), not in the Station database. ocp_spool gives aggregate counts from those \
files only: custody is a fingerprint-verified durable copy at the next hop, and handed_to_postfix is \
a local hand-off; neither is delivery, mailbox receipt or reading. Session attempts are not recorded, \
so an empty attempt list is not proof of no link. session is a display of the OCP session that runs \
now: bytes handed to the modem are not bytes sent, and no figure in it is custody.";

const LINK_GAPS: &[&str] = &[
    "ocp_session_records: the OCP spool has no session or attempt log; only custody and hand-off counts are shown",
    "mercury_modem_state: the OCP link owns the Mercury control port; Station has no read path yet",
    "per_message_rf_transmission: no recorder proves a given message crossed the link",
    "grid_peer_state: GRID/CONTROL peer observations are not implemented",
];

/// Shown when `custody-given.jsonl` exists at the spool root (the parent of
/// the state directory). An `oceanmail-ocp station` daemon from before
/// station #112 wrote answered-call custody there; nothing reads it now.
const LEGACY_ANSWERED_CUSTODY_WARNING: &str = "legacy_answered_call_custody: custody-given.jsonl exists at the OCP spool root, where oceanmail-ocp station mode wrote answered-call custody before station #112. Those records are not read: they are in no count here and fill no evidence step.";

async fn link_summary(
    State(state): State<StatusApiState>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let now = crate::now_unix();
    let ocp_dir = state.ocp_state_dir.clone();
    let (ocp, (session, session_error)) =
        blocking(move || Ok((scan_ocp_spool(&ocp_dir), session_view(&ocp_dir, now)))).await?;
    let db_path = state.db_path.clone();
    let (airtime, airtime_error) = blocking(move || Ok(airtime_today(&db_path, now))).await?;
    let radio = state.radio.read().await.clone();
    let stale = radio.stale_at(now);
    let mut radio = serde_json::to_value(&radio).map_err(|_| StatusError::Unavailable)?;
    // Station #635: computed when read, so a stopped observer shows.
    radio["stale"] = json!(stale);
    let age = radio["last_snapshot"]["observed_at_unix"]
        .as_i64()
        .map(|at| now.saturating_sub(at));
    radio["last_snapshot_age_seconds"] = json!(age);
    Ok(private_response(
        LinkSummary {
            source: "station-sqlite-transport-evidence",
            observed_at_unix: now,
            transport_recorder_present: ocp.readable,
            remote_systems: Vec::new(),
            ocp_spool: ocp.link_view(),
            radio,
            airtime,
            airtime_error,
            session,
            session_error,
            not_available: LINK_GAPS.to_vec(),
            warnings: ocp.link_warnings(),
            note: LINK_NOTE,
        },
        StatusCode::OK,
    ))
}

#[derive(Debug, Deserialize)]
pub struct AttemptQuery {
    remote_system: Option<String>,
    limit: Option<usize>,
}

async fn link_attempts(
    State(state): State<StatusApiState>,
    Query(query): Query<AttemptQuery>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let limit = query.limit.unwrap_or(DEFAULT_ATTEMPT_LIMIT);
    if limit == 0 || limit > MAX_ATTEMPT_LIMIT {
        return Err(StatusError::BadRequest("limit must be 1..=500"));
    }
    if let Some(system) = &query.remote_system {
        if system.is_empty() || system.len() > MAX_ID_LEN {
            return Err(StatusError::BadRequest("invalid remote_system"));
        }
    }
    Ok(private_response(
        json!({
            "source": "station-sqlite-transport-evidence",
            "limit": limit,
            "attempts": [],
            "note": LINK_NOTE,
        }),
        StatusCode::OK,
    ))
}

// ---------------------------------------------------------------- evidence

/// The fixed step order. Order is presentation only: it never fills a step.
pub const TRAIL_STEPS: &[&str] = &[
    "ocp_custody_given",
    "handed_to_postfix",
    "accepted_into_station_postfix",
    "left_postfix_queue",
    "sent_over_link",
    "ocp_custody_received_by_next_hop",
    "remote_mailbox_receipt_observed",
    "returned_remote_receipt_observed",
    "read_by_recipient",
];

#[derive(Debug, Serialize)]
pub struct TrailStep {
    pub step: &'static str,
    pub recorded: bool,
    pub first_observed_at_unix: Option<i64>,
    /// Station has a recorder for this step at all.
    pub recorder_exists: bool,
    /// The recorder's table exists in this Station's state database, or for
    /// an OCP step, its spool file exists in the readable state directory.
    pub recorder_table_present: bool,
    pub proves: &'static str,
    pub does_not_prove: &'static str,
    pub records: Vec<Value>,
}

#[derive(Debug, Serialize)]
pub struct EvidenceTrail {
    pub source: &'static str,
    pub observation_id: String,
    pub message_id: Option<String>,
    pub postfix_queue_id: String,
    pub sender: String,
    pub recipients: Value,
    pub currently_present_in_postfix: bool,
    /// Last step in TRAIL_STEPS order that has its own record. Other steps
    /// before it may still be empty; they are not implied.
    pub strongest_recorded_step: Option<&'static str>,
    pub steps: Vec<TrailStep>,
    pub note: &'static str,
}

const TRAIL_NOTE: &str = "Each step is filled only from its own recorded evidence. An empty step means \
no record, never 'probably happened'. Postfix departure is not transmission; process success is not \
receipt; far-side mailbox receipt is not human reading. OCP steps are joined by Message-ID \
(a correlation key, not proof of identity), by the Postfix queue id oceanmail-ocp enqueue recorded \
within the arrival window, and by fingerprint.";

#[derive(Clone, Copy)]
enum Recorder {
    Table(&'static str),
    Ocp(OcpKind),
    None,
}

struct StepSpec {
    step: &'static str,
    recorder: Recorder,
    proves: &'static str,
    does_not_prove: &'static str,
}

const SPECS: &[StepSpec] = &[
    StepSpec {
        step: "ocp_custody_given",
        recorder: Recorder::Ocp(OcpKind::CustodyGiven),
        proves:
            "This Station took fingerprint-verified durable custody of the item from an OCP peer \
(custody-given.jsonl, status stored).",
        does_not_prove: "Delivery, mailbox receipt or reading.",
    },
    StepSpec {
        step: "handed_to_postfix",
        recorder: Recorder::Ocp(OcpKind::HandedToPostfix),
        proves:
            "The OCP link handed the received item to the local Postfix (handed-to-postfix.jsonl).",
        does_not_prove: "Delivery, mailbox receipt or reading: a local hand-off only.",
    },
    StepSpec {
        step: "accepted_into_station_postfix",
        recorder: Recorder::Table("observed_outbound_jobs"),
        proves: "The Station queue observer saw this job in the local Postfix queue.",
        does_not_prove: "Any transmission, transfer or delivery.",
    },
    StepSpec {
        step: "left_postfix_queue",
        recorder: Recorder::Table("observed_outbound_events"),
        proves: "The job disappeared from the local Postfix queue between two observations.",
        does_not_prove: "Why it left: not handoff, transmission, delivery or success.",
    },
    StepSpec {
        step: "sent_over_link",
        recorder: Recorder::None,
        proves: "Nothing: Station has no per-message transmission recorder.",
        does_not_prove: "Always empty until a per-message link recorder exists.",
    },
    StepSpec {
        step: "ocp_custody_received_by_next_hop",
        recorder: Recorder::Ocp(OcpKind::CustodyReceived),
        proves: "The next hop reported fingerprint-verified durable custody of the item \
(custody-received.jsonl, status stored).",
        does_not_prove:
            "Delivery, mailbox receipt or reading; the next hop may not be the destination.",
    },
    StepSpec {
        step: "remote_mailbox_receipt_observed",
        recorder: Recorder::None,
        proves: "Nothing: Station has no far-side mailbox recorder for the OCP link.",
        does_not_prove:
            "Always empty until such a recorder exists; OCP custody is not mailbox receipt.",
    },
    StepSpec {
        step: "returned_remote_receipt_observed",
        recorder: Recorder::None,
        proves: "Nothing: Station has no returned-receipt recorder for the OCP link.",
        does_not_prove: "Always empty until such a recorder exists; never implies human reading.",
    },
    StepSpec {
        step: "read_by_recipient",
        recorder: Recorder::None,
        proves: "Nothing: OceanMail has no read-receipt evidence source.",
        does_not_prove: "Always empty; no step implies reading.",
    },
];

fn rows_as_json(
    connection: &Connection,
    sql: &str,
    key: &str,
    columns: &[&str],
) -> Result<Vec<Value>, StatusError> {
    let mut statement = db(connection.prepare(sql))?;
    let rows = db(statement.query_map(params![key], |row| {
        let mut object = serde_json::Map::new();
        for (index, name) in columns.iter().enumerate() {
            let value: rusqlite::types::Value = row.get(index)?;
            object.insert(
                (*name).to_string(),
                match value {
                    rusqlite::types::Value::Null => Value::Null,
                    rusqlite::types::Value::Integer(i) => json!(i),
                    rusqlite::types::Value::Real(f) => json!(f),
                    rusqlite::types::Value::Text(t) => json!(t),
                    rusqlite::types::Value::Blob(_) => Value::Null,
                },
            );
        }
        Ok(Value::Object(object))
    }))?;
    db(rows.collect())
}

fn step_records(
    connection: &Connection,
    step: &str,
    observation_id: &str,
    job_first_seen: i64,
) -> Result<Vec<Value>, StatusError> {
    Ok(match step {
        "accepted_into_station_postfix" => {
            vec![
                json!({"observed_at_unix": job_first_seen, "evidence_source": "postfix-postqueue"}),
            ]
        }
        "left_postfix_queue" => rows_as_json(
            connection,
            "SELECT observed_at_unix, event_type, queue_name, delivery_state\n\
             FROM observed_outbound_events\n\
             WHERE observation_id = ?1 AND event_type IN ('left_postfix_queue', 'reappeared')\n\
             ORDER BY event_id",
            observation_id,
            &[
                "observed_at_unix",
                "event_type",
                "last_queue_name",
                "last_delivery_state",
            ],
        )?,
        _ => Vec::new(),
    })
}

/// One OCP step from the spool records matched to a message. A custody step
/// is recorded only by a status stored (0) record; mismatch or refused
/// records alone do not fill it. A record that names a different Message-ID
/// (joined through its fingerprint only) never fills a step: it is listed
/// with `message_id_conflict: true`, also when the step stays unrecorded.
fn ocp_trail_step(
    spec: &StepSpec,
    kind: OcpKind,
    ocp: &OcpSpoolScan,
    matched: &[&OcpRecord],
    key: &OcpKey,
) -> TrailStep {
    let message_id = key.message_id;
    let fills = |r: &OcpRecord| {
        !r.conflicts_with(message_id) && (!kind.is_custody() || r.status == Some(OCP_STATUS_STORED))
    };
    let of_kind: Vec<&OcpRecord> = matched.iter().copied().filter(|r| r.kind == kind).collect();
    let recorded = of_kind.iter().any(|r| fills(r));
    TrailStep {
        step: spec.step,
        recorded,
        first_observed_at_unix: of_kind
            .iter()
            .filter(|r| fills(r))
            .map(|r| r.ts.floor() as i64)
            .min(),
        recorder_exists: true,
        recorder_table_present: ocp.file_present(kind),
        proves: spec.proves,
        does_not_prove: spec.does_not_prove,
        // Unrecorded step: only the conflicting records are shown, so the
        // reader can see why a shared fingerprint did not fill it.
        records: of_kind
            .iter()
            .filter(|r| recorded || r.conflicts_with(message_id))
            .map(|r| r.trail_json(key))
            .collect(),
    }
}

const OCP_ONLY_NOTE: &str = "No Postfix observation is recorded for this Message-ID, so only the OCP spool steps are shown, matched on the Message-ID in the spool records (and by fingerprint from those). A record joined by fingerprint that itself names a different Message-ID is listed with message_id_conflict and fills no step. Message-ID is a correlation key, not proof of identity: a different item carrying the same Message-ID would match too. An empty step means no record, never 'probably happened'. OCP custody is not delivery, mailbox receipt or reading.";

/// Vessel-wide lookup of spool records by Message-ID when no observation is
/// recorded for it. `None` when no OCP step has a record. Never used on the
/// per-account routes: spool records carry no account binding.
pub fn ocp_spool_only_trail(ocp: &OcpSpoolScan, message_id: &str) -> Option<Value> {
    let key = OcpKey {
        message_id,
        queue: None,
        account_scoped: false,
    };
    let matched = ocp.matches(&key);
    let steps: Vec<TrailStep> = SPECS
        .iter()
        .filter_map(|spec| match spec.recorder {
            Recorder::Ocp(kind) => Some(ocp_trail_step(spec, kind, ocp, &matched, &key)),
            _ => None,
        })
        .collect();
    let strongest = steps.iter().rev().find(|s| s.recorded).map(|s| s.step)?;
    Some(json!({
        "source": "ocp-spool-only",
        "observation_id": Value::Null,
        "message_id": message_id,
        "postfix_observation_recorded": false,
        "strongest_recorded_step": strongest,
        "steps": steps,
        "note": OCP_ONLY_NOTE,
    }))
}

/// `None` when the observation is unknown. OCP steps stay empty (no spool).
pub fn load_evidence_trail(
    connection: &Connection,
    observation_id: &str,
) -> Result<Option<EvidenceTrail>, StatusError> {
    load_evidence_trail_with_ocp(connection, observation_id, &OcpSpoolScan::absent())
}

/// As `load_evidence_trail`, with OCP steps filled from one spool scan.
pub fn load_evidence_trail_with_ocp(
    connection: &Connection,
    observation_id: &str,
    ocp: &OcpSpoolScan,
) -> Result<Option<EvidenceTrail>, StatusError> {
    Ok(load_trail(connection, observation_id, ocp, None, false)?.map(|(trail, _)| trail))
}

/// As `load_evidence_trail_with_ocp`, for a per-account route: spool
/// records join on the Postfix queue id (and fingerprint from those), never
/// on the Message-ID alone, so a message of another account that carries
/// the same Message-ID shows nothing here.
pub fn load_account_evidence_trail_with_ocp(
    connection: &Connection,
    observation_id: &str,
    ocp: &OcpSpoolScan,
) -> Result<Option<EvidenceTrail>, StatusError> {
    Ok(load_trail(connection, observation_id, ocp, None, true)?.map(|(trail, _)| trail))
}

/// What the account Sent list says about one message beside its trail.
struct SentFacts {
    /// When Postfix took the message (the queue file's arrival time).
    submitted_at_unix: i64,
    /// A copy still waits in the OCP outbound queue. `None`: unknown, the
    /// queue could not be read.
    waiting_for_link: Option<bool>,
    next_hop_answer: Option<Value>,
}

/// The next hop's answer for a message: the newest stored custody, else the
/// newest refusal or mismatch. `None` when no next hop has answered.
fn next_hop_answer(matched: &[&OcpRecord], message_id: &str) -> Option<Value> {
    let record = matched
        .iter()
        .filter(|r| r.kind == OcpKind::CustodyReceived && !r.conflicts_with(message_id))
        .max_by(|a, b| {
            let stored = |r: &OcpRecord| r.status == Some(OCP_STATUS_STORED);
            stored(a)
                .cmp(&stored(b))
                .then_with(|| a.ts.total_cmp(&b.ts))
        })?;
    let auth = record.peer_auth.as_ref()?;
    Some(json!({
        "observed_at_unix": record.ts.floor() as i64,
        "status": record.status,
        "peer": record.peer,
        "peer_authenticated": matches!(auth, PeerAuthStatus::Authenticated { .. }),
        "text": custody_text(record.kind, record.status, auth, record.peer.as_deref()),
    }))
}

/// The one Message-ID that the message's own OCP copies carry: the records
/// and waiting items that name its Postfix queue id. `None` when none
/// carries one, or when they disagree.
fn carried_message_id<'a>(mut ids: impl Iterator<Item = &'a str>) -> Option<String> {
    let first = ids.next()?;
    ids.all(|id| id == first).then(|| first.to_string())
}

fn load_trail(
    connection: &Connection,
    observation_id: &str,
    ocp: &OcpSpoolScan,
    waiting: Option<&WaitingItems>,
    account_scoped: bool,
) -> Result<Option<(EvidenceTrail, SentFacts)>, StatusError> {
    if !table_present(connection, "observed_outbound_jobs")? {
        return Ok(None);
    }
    let job: Option<(String, i64, String, String, i64, i64)> = db(connection
        .query_row(
            "SELECT queue_id, first_seen_at_unix, sender, recipients_json, present_in_postfix,\n\
                    arrival_time_unix\n\
             FROM observed_outbound_jobs WHERE observation_id = ?1",
            params![observation_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional())?;
    let Some((queue_id, first_seen, sender, recipients_json, present, arrival)) = job else {
        return Ok(None);
    };
    let recorded_message_id: Option<String> =
        if table_present(connection, "observed_message_identities")? {
            db(connection
                .query_row(
                    "SELECT message_id FROM observed_message_identities WHERE observation_id = ?1",
                    params![observation_id],
                    |row| row.get(0),
                )
                .optional())?
        } else {
            None
        };

    // Station #113: join on the Postfix queue id (and arrival window) that
    // `enqueue` recorded, and on the Message-ID when one is recorded. Other
    // jobs with the same queue id make an overlapping record ambiguous.
    let other_arrivals: Vec<i64> = {
        let mut stmt = db(connection.prepare(
            "SELECT arrival_time_unix FROM observed_outbound_jobs\n\
             WHERE queue_id = ?1 AND observation_id != ?2",
        ))?;
        let rows = db(stmt.query_map(params![queue_id, observation_id], |row| row.get(0)))?;
        db(rows.collect::<Result<Vec<i64>, _>>())?
    };
    let queue = QueueKey {
        queue_id: queue_id.as_str(),
        arrival,
        other_arrivals: &other_arrivals,
    };
    let waiting_items: Option<Vec<_>> = waiting.map(|w| {
        w.with_queue_id(&queue_id)
            .iter()
            .filter(|item| queue.owns(item.enqueued_at_unix))
            .collect()
    });
    // No recorder writes the identity table now, so the Message-ID shown
    // comes from the message's own OCP copies. It is not a join key:
    // Message-IDs are chosen by senders and need not be unique, so a
    // derived one could join another message's custody to this trail. Only
    // a recorded Message-ID joins; otherwise the queue id (and fingerprint)
    // does, as before.
    let message_id = recorded_message_id.clone().or_else(|| {
        let waiting_ids: Vec<String> = waiting_items
            .iter()
            .flatten()
            .filter_map(|item| item.message_id())
            .collect();
        carried_message_id(
            ocp.records
                .iter()
                .filter(|r| queue.names(r))
                .filter_map(|r| r.message_id.as_deref())
                .chain(waiting_ids.iter().map(String::as_str)),
        )
    });
    let key = OcpKey {
        message_id: recorded_message_id.as_deref().unwrap_or(""),
        queue: Some(queue),
        account_scoped,
    };
    let ocp_matches = ocp.matches(&key);
    let facts = SentFacts {
        submitted_at_unix: arrival,
        waiting_for_link: waiting_items.map(|items| !items.is_empty()),
        next_hop_answer: next_hop_answer(&ocp_matches, message_id.as_deref().unwrap_or("")),
    };
    let mut steps = Vec::with_capacity(SPECS.len());
    for spec in SPECS {
        if let Recorder::Ocp(kind) = spec.recorder {
            steps.push(ocp_trail_step(spec, kind, ocp, &ocp_matches, &key));
            continue;
        }
        let table_present_now = match spec.recorder {
            Recorder::Table(table) => table_present(connection, table)?,
            _ => false,
        };
        let mut records = match spec.recorder {
            Recorder::Table(_) if table_present_now => {
                step_records(connection, spec.step, observation_id, first_seen)?
            }
            _ => Vec::new(),
        };
        // left_postfix_queue: a 'reappeared' row alone is not a departure.
        let recorded = if spec.step == "left_postfix_queue" {
            records
                .iter()
                .any(|r| r["event_type"] == "left_postfix_queue")
        } else {
            !records.is_empty()
        };
        if !recorded {
            records.clear();
        }
        let first = records
            .iter()
            .filter(|r| {
                spec.step != "left_postfix_queue" || r["event_type"] == "left_postfix_queue"
            })
            .filter_map(|r| r["observed_at_unix"].as_i64())
            .min();
        steps.push(TrailStep {
            step: spec.step,
            recorded,
            first_observed_at_unix: first,
            recorder_exists: !matches!(spec.recorder, Recorder::None),
            recorder_table_present: table_present_now,
            proves: spec.proves,
            does_not_prove: spec.does_not_prove,
            records,
        });
    }
    let strongest = steps.iter().rev().find(|s| s.recorded).map(|s| s.step);
    let recipients: Value =
        serde_json::from_str(&recipients_json).map_err(|_| StatusError::Unavailable)?;
    let trail = EvidenceTrail {
        source: "station-sqlite-evidence",
        observation_id: observation_id.to_string(),
        message_id,
        postfix_queue_id: queue_id,
        sender,
        recipients,
        currently_present_in_postfix: present != 0,
        strongest_recorded_step: strongest,
        steps,
        note: TRAIL_NOTE,
    };
    Ok(Some((trail, facts)))
}

fn valid_lookup_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_ID_LEN && !value.chars().any(char::is_control)
}

async fn trail_response(
    state: StatusApiState,
    observation_id: String,
) -> Result<Response, StatusError> {
    let db_path = state.db_path.clone();
    let ocp_dir = state.ocp_state_dir.clone();
    let trail = blocking(move || {
        let connection = open(&db_path)?;
        let ocp = scan_ocp_spool(&ocp_dir);
        load_evidence_trail_with_ocp(&connection, &observation_id, &ocp)
    })
    .await?
    .ok_or(StatusError::NotFound)?;
    Ok(private_response(trail, StatusCode::OK))
}

async fn evidence_by_observation_id(
    State(state): State<StatusApiState>,
    ApiPath(observation_id): ApiPath<String>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::OutboundEvidenceRead)?;
    if !valid_lookup_id(&observation_id) {
        return Err(StatusError::BadRequest("invalid observation_id"));
    }
    trail_response(state, observation_id).await
}

#[derive(Debug, Deserialize)]
pub struct MessageIdQuery {
    message_id: Option<String>,
}

/// Lookup by RFC 5322 Message-ID through the recorded message identity map.
/// When the map has no observation for it, the OCP spool is searched for
/// records carrying that Message-ID (vessel-wide route only).
/// Message-ID is a correlation key here, never an authorization scope.
async fn evidence_by_message_id(
    State(state): State<StatusApiState>,
    Query(query): Query<MessageIdQuery>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::OutboundEvidenceRead)?;
    let message_id = query
        .message_id
        .filter(|m| valid_lookup_id(m))
        .ok_or(StatusError::BadRequest("message_id required"))?;
    let db_path = state.db_path.clone();
    let ocp_dir = state.ocp_state_dir.clone();
    let lookup = message_id.clone();
    let observation_id = blocking(move || {
        let connection = open(&db_path)?;
        if !table_present(&connection, "observed_message_identities")? {
            return Ok(None);
        }
        db(connection
            .query_row(
                "SELECT observation_id FROM observed_message_identities WHERE message_id = ?1",
                params![lookup],
                |row| row.get::<_, String>(0),
            )
            .optional())
    })
    .await?;
    if let Some(observation_id) = observation_id {
        return trail_response(state, observation_id).await;
    }
    let spool_only =
        blocking(move || Ok(ocp_spool_only_trail(&scan_ocp_spool(&ocp_dir), &message_id)))
            .await?
            .ok_or(StatusError::NotFound)?;
    Ok(private_response(spool_only, StatusCode::OK))
}

// ---------------------------------------------------------------- per account

/// ADR-013 §5: the account grant is checked before any lookup, and a message
/// is visible only when Postfix reported this account submitted it
/// (submission.rs). Unbound, ambiguous and other accounts' messages are all
/// plain `not_found`, so the response never says whether a message exists.
fn authorize_account(
    state: &StatusApiState,
    headers: &HeaderMap,
    account_id: &str,
) -> Result<(), StatusError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context.require_account(account_id, AccountPermission::SentEvidenceRead)?;
    if !crate::account_grants::valid_account_id(account_id) {
        return Err(StatusError::BadRequest("invalid account_id"));
    }
    Ok(())
}

fn account_trail(
    connection: &Connection,
    account_id: &str,
    observation_id: &str,
    ocp_dir: &Path,
) -> Result<Option<Value>, StatusError> {
    let binding = db(crate::submission::submission_binding(
        connection,
        observation_id,
    ))?;
    let Some(binding) = binding.filter(|b| b.account_id == account_id) else {
        return Ok(None);
    };
    // The spool is read only after the account binding matched.
    let ocp = scan_ocp_spool(ocp_dir);
    let Some(trail) = load_account_evidence_trail_with_ocp(connection, observation_id, &ocp)?
    else {
        return Ok(None);
    };
    let mut value = serde_json::to_value(trail).map_err(|_| StatusError::Unavailable)?;
    value["submission_account"] = json!(binding);
    Ok(Some(value))
}

async fn account_trail_response(
    state: StatusApiState,
    account_id: String,
    observation_id: String,
) -> Result<Response, StatusError> {
    let db_path = state.db_path.clone();
    let ocp_dir = state.ocp_state_dir.clone();
    let trail = blocking(move || {
        let connection = open(&db_path)?;
        account_trail(&connection, &account_id, &observation_id, &ocp_dir)
    })
    .await?
    .ok_or(StatusError::NotFound)?;
    Ok(private_response(trail, StatusCode::OK))
}

async fn account_evidence_by_observation_id(
    State(state): State<StatusApiState>,
    ApiPath((account_id, observation_id)): ApiPath<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize_account(&state, &headers, &account_id)?;
    if !valid_lookup_id(&observation_id) {
        return Err(StatusError::BadRequest("invalid observation_id"));
    }
    account_trail_response(state, account_id, observation_id).await
}

async fn account_evidence_by_message_id(
    State(state): State<StatusApiState>,
    ApiPath(account_id): ApiPath<String>,
    Query(query): Query<MessageIdQuery>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize_account(&state, &headers, &account_id)?;
    let message_id = query
        .message_id
        .filter(|m| valid_lookup_id(m))
        .ok_or(StatusError::BadRequest("message_id required"))?;
    let db_path = state.db_path.clone();
    let observation_id = blocking(move || {
        let connection = open(&db_path)?;
        if !table_present(&connection, "observed_message_identities")? {
            return Ok(None);
        }
        db(connection
            .query_row(
                "SELECT observation_id FROM observed_message_identities WHERE message_id = ?1",
                params![message_id],
                |row| row.get::<_, String>(0),
            )
            .optional())
    })
    .await?
    .ok_or(StatusError::NotFound)?;
    account_trail_response(state, account_id, observation_id).await
}

#[derive(Debug, Deserialize)]
pub struct SentQuery {
    limit: Option<usize>,
}

/// The account's own outbound messages, newest first, each with the
/// strongest step actually recorded (never inferred).
async fn account_sent(
    State(state): State<StatusApiState>,
    ApiPath(account_id): ApiPath<String>,
    Query(query): Query<SentQuery>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize_account(&state, &headers, &account_id)?;
    let limit = query
        .limit
        .unwrap_or(DEFAULT_ATTEMPT_LIMIT)
        .clamp(1, MAX_ATTEMPT_LIMIT);
    let db_path = state.db_path.clone();
    let ocp_dir = state.ocp_state_dir.clone();
    let body = blocking(move || {
        let connection = open(&db_path)?;
        let ids = db(crate::submission::observations_for_account(
            &connection,
            &account_id,
            limit,
        ))?;
        // One bounded spool scan per request, not per message. The waiting
        // items first: one confirmed in between then shows in both scans,
        // not in neither.
        let (waiting, ocp) = if ids.is_empty() {
            (None, OcpSpoolScan::absent())
        } else {
            let waiting = crate::ocp_waiting::scan(&ocp_dir);
            (waiting, scan_ocp_spool(&ocp_dir))
        };
        let mut messages = Vec::with_capacity(ids.len());
        for observation_id in ids {
            if let Some((trail, facts)) =
                load_trail(&connection, &observation_id, &ocp, waiting.as_ref(), true)?
            {
                messages.push(json!({
                    "observation_id": trail.observation_id,
                    "message_id": trail.message_id,
                    "strongest_recorded_step": trail.strongest_recorded_step,
                    "currently_present_in_postfix": trail.currently_present_in_postfix,
                    "submitted_at_unix": facts.submitted_at_unix,
                    "waiting_for_link": facts.waiting_for_link,
                    "next_hop_answer": facts.next_hop_answer,
                }));
            }
        }
        Ok(json!({
            "source": "station-sqlite-evidence",
            "account_id": account_id,
            "binding_source": crate::submission::EVIDENCE_SOURCE,
            "messages": messages,
            "note": "Only messages Postfix reported as submitted by this account (SMTP AUTH at end of data). Locally injected mail, and mail accepted while the policy service was not running, is not listed.",
        }))
    })
    .await?;
    Ok(private_response(body, StatusCode::OK))
}

/// Station #770 (ADR-013 owner amendment D): the dashboard of one account,
/// for a device that account is signed in on: its own queue, its own budget
/// and its own Sent evidence, and nothing about any other account. Same
/// grant as [`account_sent`]; on a paired device that grant also needs the
/// pairing's `own_dashboard`. Counts cover the newest
/// [`MAX_ATTEMPT_LIMIT`] messages bound to the account.
///
/// The queue count comes from flags the background observer keeps in the
/// database. A failed, stuck or never finished poll leaves them as they were,
/// so the count is given only while the observer's reading is current. Else
/// the state is `unknown`, with the reason, and the count is null.
async fn account_dashboard(
    State(state): State<StatusApiState>,
    ApiPath(account_id): ApiPath<String>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize_account(&state, &headers, &account_id)?;
    let db_path = state.db_path.clone();
    // Read before the database: a poll in between makes the count newer than
    // the time given, never older.
    let observer = state.queue.read().await.clone();
    let (reading, why) = queue_reading(crate::now_unix(), &observer);
    let body = blocking(move || {
        let connection = open(&db_path)?;
        let ids = db(crate::submission::observations_for_account(
            &connection,
            &account_id,
            MAX_ATTEMPT_LIMIT,
        ))?;
        let mut in_postfix = 0usize;
        for observation_id in &ids {
            if load_account_evidence_trail_with_ocp(
                &connection,
                observation_id,
                &OcpSpoolScan::absent(),
            )?
            .is_some_and(|trail| trail.currently_present_in_postfix)
            {
                in_postfix += 1;
            }
        }
        let queue = if reading == IndicatorState::Observed {
            json!({
                "state": "known",
                "messages_in_postfix": in_postfix,
                "observed_at_unix": observer.last_success_at_unix,
            })
        } else {
            json!({
                "state": "unknown",
                "messages_in_postfix": null,
                "observed_at_unix": observer.last_success_at_unix,
                "observer": reading,
                "reason": why,
            })
        };
        Ok(json!({
            "source": "station-sqlite-evidence",
            "account_id": account_id,
            "binding_source": crate::submission::EVIDENCE_SOURCE,
            "queue": queue,
            "sent": {
                "messages": ids.len(),
                "limit": MAX_ATTEMPT_LIMIT,
                "list": format!("/api/v1/accounts/{account_id}/sent"),
            },
            "budget": {
                "state": "unknown",
                "reason": "this Station keeps no budget per account yet",
            },
            "note": "Only messages Postfix reported as submitted by this account (SMTP AUTH at end of data), the newest up to the limit. Locally injected mail, and mail accepted while the policy service was not running, is not counted.",
        }))
    })
    .await?;
    Ok(private_response(body, StatusCode::OK))
}

// ---------------------------------------------------------------- OCP spool

/// Environment variable naming the OCP spool state directory.
pub const OCP_STATE_DIR_ENV: &str = "OCEANMAIL_OCP_STATE_DIR";
/// State directory of the packaged `oceanmail-ocp station --spool
/// /var/spool/oceanmail/ocp` unit.
pub const DEFAULT_OCP_STATE_DIR: &str = "/var/spool/oceanmail/ocp/state";
/// Per file and request: only the newest bytes up to this cap are read.
pub const MAX_OCP_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Per file and request: only the newest lines up to this cap are parsed.
pub const MAX_OCP_LINES: usize = 20_000;
/// Same cap the OCP daemon applies to `message_id` (#95).
const MAX_OCP_MESSAGE_ID_BYTES: usize = 998;
/// Longest Postfix queue id a spool record may carry (station #113; the
/// same bound as `oceanmail-ocp enqueue --queue-id`).
const MAX_QUEUE_ID_BYTES: usize = 32;
const MAX_OCP_FIELD_BYTES: usize = 256;
const OCP_STATUS_STORED: u8 = 0;

/// `OCEANMAIL_OCP_STATE_DIR`, or the packaged default.
pub fn ocp_state_dir_from_env() -> PathBuf {
    std::env::var_os(OCP_STATE_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_OCP_STATE_DIR))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcpKind {
    /// Written by the Station as caller: the next hop took custody.
    CustodyReceived,
    /// Written when this Station took custody of a pulled item.
    CustodyGiven,
    /// Written when a received item was handed to the local Postfix.
    HandedToPostfix,
}

const OCP_KINDS: [OcpKind; 3] = [
    OcpKind::CustodyReceived,
    OcpKind::CustodyGiven,
    OcpKind::HandedToPostfix,
];

impl OcpKind {
    fn file_name(self) -> &'static str {
        match self {
            Self::CustodyReceived => "custody-received.jsonl",
            Self::CustodyGiven => "custody-given.jsonl",
            Self::HandedToPostfix => "handed-to-postfix.jsonl",
        }
    }
    fn is_custody(self) -> bool {
        !matches!(self, Self::HandedToPostfix)
    }
}

/// One parsed spool line. Sender and recipients are never kept.
#[derive(Debug, Clone)]
pub struct OcpRecord {
    kind: OcpKind,
    fp: String,
    message_id: Option<String>,
    peer: Option<String>,
    status: Option<u8>,
    /// Custody records only (ADR-026 §6). A record written before station
    /// #311, or with an unreadable field, is unauthenticated.
    peer_auth: Option<PeerAuthStatus>,
    /// `custody-received.jsonl` only (station #113): the Postfix queue id
    /// `enqueue` was given, and when it queued the item.
    queue_id: Option<String>,
    enqueued_at_unix: Option<i64>,
    ts: f64,
}

/// What a lookup joins spool records on: the observation's Message-ID (may
/// be empty: none recorded) and, for an observation, its Postfix queue id,
/// its arrival time and the arrival times of the other observed jobs with
/// the same queue id (station #113).
#[derive(Clone, Copy)]
struct OcpKey<'a> {
    message_id: &'a str,
    queue: Option<QueueKey<'a>>,
    /// A per-account route: records are anchored on the queue id only.
    /// Message-IDs are chosen by senders and need not be unique, so another
    /// account's message with the same Message-ID would otherwise join.
    account_scoped: bool,
}

#[derive(Clone, Copy)]
struct QueueKey<'a> {
    queue_id: &'a str,
    arrival: i64,
    /// Other observed jobs that Postfix gave the same queue id.
    other_arrivals: &'a [i64],
}

/// `at` lies in the arrival window of a job that arrived at `arrival`: the
/// window submission binding uses.
fn in_arrival_window(at: i64, arrival: i64) -> bool {
    at >= arrival - crate::submission::WINDOW_BEFORE_ARRIVAL
        && at <= arrival + crate::submission::WINDOW_AFTER_ARRIVAL
}

impl QueueKey<'_> {
    /// `enqueue` queued it at `at`, inside this observation's arrival window
    /// and no other observed job's with the same queue id.
    fn owns(&self, at: i64) -> bool {
        in_arrival_window(at, self.arrival)
            && !self
                .other_arrivals
                .iter()
                .any(|a| in_arrival_window(at, *a))
    }
    fn names(&self, r: &OcpRecord) -> bool {
        r.queue_id.as_deref() == Some(self.queue_id)
            && r.enqueued_at_unix.is_some_and(|at| self.owns(at))
    }
}

impl OcpKey<'_> {
    /// The record names this observation's queue id, and `enqueue` queued it
    /// inside this observation's arrival window and no other observed job's
    /// with that queue id: Postfix reuses queue ids, and a record two jobs
    /// could own joins neither (as in submission binding). A record without
    /// an enqueue time never joins: no guessing.
    fn queue_match(&self, r: &OcpRecord) -> bool {
        self.queue.is_some_and(|q| q.names(r))
    }
    fn message_id_match(&self, r: &OcpRecord) -> bool {
        !self.message_id.is_empty() && r.message_id.as_deref() == Some(self.message_id)
    }
}

impl OcpRecord {
    /// True when this record names a Message-ID other than the one asked
    /// for. Such a record can only have been joined through its fingerprint
    /// or queue id, and it is evidence about a message that calls itself
    /// something else. Without a Message-ID to compare, nothing conflicts.
    fn conflicts_with(&self, message_id: &str) -> bool {
        !message_id.is_empty()
            && self
                .message_id
                .as_deref()
                .is_some_and(|own| own != message_id)
    }

    /// `key` is what the lookup joined on. A record that matches neither the
    /// Message-ID nor the queue id was matched through its fingerprint. A
    /// per-account route never joins on the Message-ID, so it never says so,
    /// even for a record that carries the same one.
    fn trail_json(&self, key: &OcpKey) -> Value {
        let message_id = key.message_id;
        let joined_by = if !key.account_scoped && key.message_id_match(self) {
            "message_id"
        } else if key.queue_match(self) {
            "queue_id"
        } else {
            "fingerprint"
        };
        let mut v = json!({
            "observed_at_unix": self.ts.floor() as i64,
            "fp": self.fp,
            "evidence_source": format!("ocp-spool:{}", self.kind.file_name()),
            "joined_by": joined_by,
        });
        if let Some(peer) = &self.peer {
            v["peer"] = json!(peer);
        }
        if let Some(status) = self.status {
            v["status"] = json!(status);
        }
        if let Some(auth) = &self.peer_auth {
            // ADR-026 §6: say whether the peer proved its link key, never
            // more than the record shows.
            match auth {
                PeerAuthStatus::Authenticated { key_id } => {
                    v["peer_auth"] = json!("authenticated");
                    v["peer_key_id"] = json!(key_id);
                }
                PeerAuthStatus::Unauthenticated => v["peer_auth"] = json!("unauthenticated"),
            }
            v["custody_text"] = json!(custody_text(
                self.kind,
                self.status,
                auth,
                self.peer.as_deref()
            ));
        }
        if self.conflicts_with(message_id) {
            v["message_id_conflict"] = json!(true);
        }
        v
    }
}

/// Aggregate view of one spool file. Counts cover only the lines read.
#[derive(Debug, Clone, Default, Serialize)]
pub struct OcpKindSummary {
    pub file_present: bool,
    pub records: usize,
    /// Custody kinds only: records with status stored (0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custody_stored: Option<usize>,
    pub malformed_lines: usize,
    /// True when the byte or line cap cut older lines off.
    pub truncated: bool,
    pub latest_record_at_unix: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OcpLinkView {
    pub state_dir_readable: bool,
    pub custody_received: OcpKindSummary,
    pub custody_given: OcpKindSummary,
    pub handed_to_postfix: OcpKindSummary,
    pub max_bytes_read_per_file: u64,
    pub max_lines_read_per_file: usize,
}

/// One bounded, read-only pass over the three spool files.
#[derive(Debug, Clone)]
pub struct OcpSpoolScan {
    pub readable: bool,
    /// `custody-given.jsonl` exists as a file at the spool root (the parent
    /// of the state directory). Presence only: it is never opened.
    pub legacy_answered_custody_present: bool,
    summaries: [OcpKindSummary; 3],
    records: Vec<OcpRecord>,
}

impl OcpSpoolScan {
    pub fn absent() -> Self {
        Self {
            readable: false,
            legacy_answered_custody_present: false,
            summaries: Default::default(),
            records: Vec::new(),
        }
    }

    fn index(kind: OcpKind) -> usize {
        OCP_KINDS.iter().position(|k| *k == kind).unwrap_or(0)
    }

    pub fn summary(&self, kind: OcpKind) -> &OcpKindSummary {
        &self.summaries[Self::index(kind)]
    }

    fn file_present(&self, kind: OcpKind) -> bool {
        self.summary(kind).file_present
    }

    pub fn link_view(&self) -> OcpLinkView {
        OcpLinkView {
            state_dir_readable: self.readable,
            custody_received: self.summary(OcpKind::CustodyReceived).clone(),
            custody_given: self.summary(OcpKind::CustodyGiven).clone(),
            handed_to_postfix: self.summary(OcpKind::HandedToPostfix).clone(),
            max_bytes_read_per_file: MAX_OCP_FILE_BYTES,
            max_lines_read_per_file: MAX_OCP_LINES,
        }
    }

    pub fn link_warnings(&self) -> Vec<&'static str> {
        if self.legacy_answered_custody_present {
            vec![LEGACY_ANSWERED_CUSTODY_WARNING]
        } else {
            Vec::new()
        }
    }

    /// Records for one message: those carrying its Message-ID or (station
    /// #113) its Postfix queue id inside the arrival window, plus records of
    /// any kind with a fingerprint seen on one of those. Without either key
    /// nothing matches. A fingerprint-joined record may name a different
    /// Message-ID; `ocp_trail_step` keeps such a record from filling a step.
    ///
    /// On a per-account route (`key.account_scoped`) only the queue id
    /// anchors: a Message-ID alone never joins a record there.
    fn matches(&self, key: &OcpKey) -> Vec<&OcpRecord> {
        let anchor =
            |r: &OcpRecord| key.queue_match(r) || (!key.account_scoped && key.message_id_match(r));
        let fps: HashSet<&str> = self
            .records
            .iter()
            .filter(|r| anchor(r))
            .map(|r| r.fp.as_str())
            .collect();
        self.records
            .iter()
            .filter(|r| anchor(r) || fps.contains(r.fp.as_str()))
            .collect()
    }
}

pub fn scan_ocp_spool(dir: &Path) -> OcpSpoolScan {
    scan_ocp_spool_bounded(dir, MAX_OCP_FILE_BYTES, MAX_OCP_LINES)
}

pub fn scan_ocp_spool_bounded(dir: &Path, max_bytes: u64, max_lines: usize) -> OcpSpoolScan {
    let mut scan = OcpSpoolScan::absent();
    // "Readable" means the directory can be listed; a missing or unreadable
    // directory reports no recorder rather than zero records.
    if std::fs::read_dir(dir).is_err() {
        return scan;
    }
    scan.readable = true;
    // The state directory is `<spool>/state`; before station #112 the
    // responder path wrote custody at `<spool>/custody-given.jsonl`.
    scan.legacy_answered_custody_present = dir
        .parent()
        .map(|root| root.join(OcpKind::CustodyGiven.file_name()))
        .and_then(|path| std::fs::symlink_metadata(path).ok())
        .is_some_and(|meta| meta.is_file());
    for kind in OCP_KINDS {
        let (summary, records) = scan_file(&dir.join(kind.file_name()), kind, max_bytes, max_lines);
        scan.summaries[OcpSpoolScan::index(kind)] = summary;
        scan.records.extend(records);
    }
    scan
}

fn scan_file(
    path: &Path,
    kind: OcpKind,
    max_bytes: u64,
    max_lines: usize,
) -> (OcpKindSummary, Vec<OcpRecord>) {
    let mut summary = OcpKindSummary {
        custody_stored: kind.is_custody().then_some(0),
        ..Default::default()
    };
    let Ok(mut file) = std::fs::File::open(path) else {
        return (summary, Vec::new());
    };
    if !file.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return (summary, Vec::new());
    }
    summary.file_present = true;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return (summary, Vec::new());
    }
    let mut bytes = Vec::new();
    // take(): the file may grow while it is read.
    if file.take(max_bytes).read_to_end(&mut bytes).is_err() {
        return (summary, Vec::new());
    }
    let mut body: &[u8] = &bytes;
    if start > 0 {
        summary.truncated = true;
        // Drop the partial first line the seek landed in.
        body = match body.iter().position(|b| *b == b'\n') {
            Some(i) => &body[i + 1..],
            None => &[],
        };
    }
    let mut lines: Vec<&[u8]> = body.split(|b| *b == b'\n').collect();
    // A complete file ends with '\n', leaving one empty tail piece.
    if lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    if lines.len() > max_lines {
        summary.truncated = true;
        lines.drain(..lines.len() - max_lines);
    }
    let mut records = Vec::new();
    for line in lines {
        match parse_ocp_line(line, kind) {
            Some(record) => {
                summary.records += 1;
                if record.status == Some(OCP_STATUS_STORED) {
                    if let Some(n) = summary.custody_stored.as_mut() {
                        *n += 1;
                    }
                }
                let at = record.ts.floor() as i64;
                summary.latest_record_at_unix =
                    Some(summary.latest_record_at_unix.map_or(at, |l| l.max(at)));
                records.push(record);
            }
            None => summary.malformed_lines += 1,
        }
    }
    // An item handed over again after an in-doubt hand-off has two records
    // (station #218 item 4): count items, not lines.
    if kind == OcpKind::HandedToPostfix {
        summary.records = records
            .iter()
            .map(|r| r.fp.as_str())
            .collect::<HashSet<_>>()
            .len();
    }
    (summary, records)
}

fn short_text(value: &Value, max: usize) -> Option<String> {
    let s = value.as_str()?;
    (!s.is_empty() && s.len() <= max && !s.chars().any(char::is_control)).then(|| s.to_string())
}

/// ADR-026 §6 wording for one custody record, by direction and status.
/// `CustodyReceived`: the peer (the next hop) answered for our item.
/// `CustodyGiven`: this Station answered for the peer's item. Only status 0
/// (stored, fingerprint verified) is worded as accepted custody; 1 and 2
/// say what happened instead. An unauthenticated peer is only "a peer
/// claiming" its name. Lab `send` records carry no peer name; the text
/// then names none rather than invent one.
fn custody_text(
    kind: OcpKind,
    status: Option<u8>,
    auth: &PeerAuthStatus,
    peer: Option<&str>,
) -> String {
    let (who, proof) = match (auth, peer) {
        (PeerAuthStatus::Authenticated { .. }, Some(p)) => (p.to_string(), "authenticated"),
        (PeerAuthStatus::Authenticated { key_id }, None) => (
            format!("the peer holding link key {key_id}"),
            "authenticated",
        ),
        (PeerAuthStatus::Unauthenticated, Some(p)) => {
            (format!("a peer claiming {p}"), "not authenticated")
        }
        (PeerAuthStatus::Unauthenticated, None) => {
            ("an unnamed peer".to_string(), "not authenticated")
        }
    };
    let what = match (kind, status) {
        (OcpKind::CustodyReceived, Some(0)) => format!("custody accepted by {who}"),
        (OcpKind::CustodyReceived, Some(1)) => {
            format!("{who} reported a fingerprint mismatch: bytes discarded, no custody")
        }
        (OcpKind::CustodyReceived, Some(2)) => format!("{who} refused custody"),
        (OcpKind::CustodyGiven, Some(0)) => format!("custody accepted from {who}"),
        (OcpKind::CustodyGiven, Some(1)) => {
            format!("fingerprint mismatch on the item from {who}: bytes discarded, no custody")
        }
        (OcpKind::CustodyGiven, Some(2)) => format!("this Station refused custody from {who}"),
        (_, other) => format!(
            "custody status {} with {who}: not custody",
            other.map_or("unknown".to_string(), |s| s.to_string())
        ),
    };
    format!("{what} ({proof})")
}

/// `None` for any line that is not a well-formed record of `kind`.
fn parse_ocp_line(line: &[u8], kind: OcpKind) -> Option<OcpRecord> {
    let value: Value = serde_json::from_slice(line).ok()?;
    let object = value.as_object()?;
    let ts = object
        .get("ts")?
        .as_f64()
        .filter(|t| t.is_finite() && *t >= 0.0)?;
    let fp = short_text(object.get("fp")?, MAX_OCP_FIELD_BYTES)
        .filter(|f| f.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let status = if kind.is_custody() {
        Some(u8::try_from(object.get("status")?.as_u64()?).ok()?)
    } else {
        if object.get("evidence")?.as_str()? != "handed_to_postfix" {
            return None;
        }
        None
    };
    let peer = match object.get("peer") {
        None | Some(Value::Null) => None,
        Some(v) => Some(short_text(v, MAX_OCP_FIELD_BYTES)?),
    };
    // Optional (#95). Only compared, never echoed, so any characters are
    // kept (an unfolded header may hold a tab). An unusable value drops the
    // field, not the record: the record still joins by fingerprint.
    let message_id = object
        .get("message_id")
        .and_then(Value::as_str)
        .filter(|m| !m.is_empty() && m.len() <= MAX_OCP_MESSAGE_ID_BYTES)
        .map(str::to_string);
    let peer_auth = kind.is_custody().then(|| {
        // A key id this API would not echo safely is no proof either.
        match PeerAuthStatus::from_record(&value) {
            PeerAuthStatus::Authenticated { key_id }
                if key_id.len() > MAX_OCP_FIELD_BYTES || key_id.chars().any(char::is_control) =>
            {
                PeerAuthStatus::Unauthenticated
            }
            auth => auth,
        }
    });
    // Station #113: only custody-received records carry these. An unusable
    // value drops the field (no queue-id join), not the record.
    let (queue_id, enqueued_at_unix) = if kind == OcpKind::CustodyReceived {
        (
            object
                .get("queue_id")
                .and_then(Value::as_str)
                .filter(|q| {
                    (1..=MAX_QUEUE_ID_BYTES).contains(&q.len())
                        && q.bytes().all(|b| b.is_ascii_alphanumeric())
                })
                .map(str::to_string),
            object
                .get("enqueued_at_unix")
                .and_then(Value::as_u64)
                .and_then(|t| i64::try_from(t).ok()),
        )
    } else {
        (None, None)
    };
    Some(OcpRecord {
        kind,
        fp: fp.to_ascii_lowercase(),
        message_id,
        peer,
        status,
        peer_auth,
        queue_id,
        enqueued_at_unix,
        ts,
    })
}

// ---------------------------------------------------------------- OCP outbound queue

/// Why a count is `unknown`. Fixed texts only: no path or OS error detail.
const QUEUE_OUT_UNREADABLE: &str = "spool_out_unreadable";
const QUEUE_PEER_UNREADABLE: &str = "peer_queue_unreadable";

const OUTBOUND_QUEUE_NOTE: &str = "Evidence level: queued, not sent. An item is counted while it \
sits in the OCP spool's out/PEER directory, where oceanmail-ocp enqueue writes it and from which the \
OCP link moves it only after the next hop reports stored custody. A queued item has not crossed the \
link; a count that goes down is not proof of delivery (see the custody-received evidence). State \
unknown means the queue could not be read: its counts are null, never zero.";

/// What one read of a queue directory found. `Unknown` is never zero.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueCount {
    Known {
        items: u64,
        bytes: u64,
        /// Modification time of the oldest item, whole seconds.
        oldest_mtime_unix: Option<i64>,
    },
    Unknown(&'static str),
}

/// One peer directory under `SPOOL/out/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerQueue {
    pub peer: String,
    pub count: QueueCount,
}

/// One read-only pass over `SPOOL/out/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundQueueScan {
    /// `SPOOL/out/` could not be listed (missing, not a directory, no
    /// permission): no peer and no count is known.
    Unknown(&'static str),
    /// Peers sorted by name.
    Known(Vec<PeerQueue>),
}

/// The OCP spool root: the parent of the state directory, as the packaged
/// `oceanmail-ocp station --spool /var/spool/oceanmail/ocp` lays it out.
pub fn ocp_spool_root(state_dir: &Path) -> Option<&Path> {
    state_dir.parent()
}

/// Same rule as `valid_peer` in `oceanmail-ocp`: a directory with any other
/// name is not a peer the link calls, so its files are not queued for one.
fn valid_peer_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Same rule as `read_queue` in `oceanmail-ocp`: a queued item is a regular
/// file (not a symlink) whose name does not start with `.`. That leaves out
/// enqueue's `.NAME.tmp` files, written or left behind by a crash.
pub fn scan_outbound_queue(state_dir: &Path) -> OutboundQueueScan {
    let Some(root) = ocp_spool_root(state_dir) else {
        return OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE);
    };
    let out = root.join("out");
    let Ok(entries) = std::fs::read_dir(&out) else {
        return OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE);
    };
    let mut peers = Vec::new();
    for entry in entries {
        // A listing that fails part-way would undercount peers.
        let Ok(entry) = entry else {
            return OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE);
        };
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(peer) = entry.file_name().into_string() else {
            continue;
        };
        if !valid_peer_name(&peer) {
            continue;
        }
        let count = count_peer_queue(&entry.path());
        peers.push(PeerQueue { peer, count });
    }
    peers.sort_by(|a, b| a.peer.cmp(&b.peer));
    OutboundQueueScan::Known(peers)
}

fn count_peer_queue(dir: &Path) -> QueueCount {
    let unknown = QueueCount::Unknown(QUEUE_PEER_UNREADABLE);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return unknown;
    };
    let (mut items, mut bytes, mut oldest) = (0u64, 0u64, None::<i64>);
    for entry in entries {
        let Ok(entry) = entry else {
            return unknown;
        };
        if entry.file_name().as_encoded_bytes().first() == Some(&b'.') {
            continue;
        }
        // DirEntry::metadata does not follow symlinks.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            // Moved to sent/ (or removed) between listing and stat: it is no
            // longer queued.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return unknown,
        };
        if !meta.is_file() {
            continue;
        }
        items += 1;
        bytes = bytes.saturating_add(meta.len());
        if let Some(at) = meta
            .modified()
            .ok()
            .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_secs()).ok())
        {
            oldest = Some(oldest.map_or(at, |o| o.min(at)));
        }
    }
    QueueCount::Known {
        items,
        bytes,
        oldest_mtime_unix: oldest,
    }
}

impl QueueCount {
    fn json(&self, now: i64) -> Value {
        match self {
            Self::Known {
                items,
                bytes,
                oldest_mtime_unix,
            } => json!({
                "state": "known",
                "item_count": items,
                "total_bytes": bytes,
                "oldest_item_queued_at_unix": oldest_mtime_unix,
                "oldest_item_age_seconds": oldest_mtime_unix.map(|at| now.saturating_sub(at).max(0)),
            }),
            Self::Unknown(reason) => json!({
                "state": "unknown",
                "reason": reason,
                "item_count": null,
                "total_bytes": null,
                "oldest_item_queued_at_unix": null,
                "oldest_item_age_seconds": null,
            }),
        }
    }
}

impl OutboundQueueScan {
    /// Every peer's queue added up. Unknown when `out/` or any one peer's
    /// queue is unknown: a partial total would read as a smaller queue.
    pub fn total(&self) -> QueueCount {
        let peers = match self {
            Self::Unknown(reason) => return QueueCount::Unknown(reason),
            Self::Known(peers) => peers,
        };
        let (mut items, mut bytes, mut oldest) = (0u64, 0u64, None::<i64>);
        for peer in peers {
            match &peer.count {
                QueueCount::Unknown(_) => return QueueCount::Unknown(QUEUE_PEER_UNREADABLE),
                QueueCount::Known {
                    items: i,
                    bytes: b,
                    oldest_mtime_unix: o,
                } => {
                    items = items.saturating_add(*i);
                    bytes = bytes.saturating_add(*b);
                    if let Some(o) = o {
                        oldest = Some(oldest.map_or(*o, |x: i64| x.min(*o)));
                    }
                }
            }
        }
        QueueCount::Known {
            items,
            bytes,
            oldest_mtime_unix: oldest,
        }
    }

    fn peers_json(&self, now: i64) -> Value {
        match self {
            Self::Unknown(_) => Value::Null,
            Self::Known(peers) => Value::Array(
                peers
                    .iter()
                    .map(|p| {
                        let mut v = p.count.json(now);
                        v["peer"] = json!(p.peer);
                        v
                    })
                    .collect(),
            ),
        }
    }
}

/// Per-peer outbound queue depth (station #133).
async fn outbound_queue(
    State(state): State<StatusApiState>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let dir = state.ocp_state_dir.clone();
    let scan = blocking(move || Ok(scan_outbound_queue(&dir))).await?;
    let now = crate::now_unix();
    let mut body = json!({
        "source": "ocp-spool:out",
        "evidence_level": "queued",
        "observed_at_unix": now,
        "peers": scan.peers_json(now),
        "note": OUTBOUND_QUEUE_NOTE,
    });
    match &scan {
        OutboundQueueScan::Unknown(reason) => {
            body["state"] = json!("unknown");
            body["reason"] = json!(reason);
        }
        OutboundQueueScan::Known(_) => body["state"] = json!("known"),
    }
    Ok(private_response(body, StatusCode::OK))
}

/// Whole outbound queue in one line, for Desktop (station #133 AC 6). No
/// peer names.
async fn outbound_queue_summary(
    State(state): State<StatusApiState>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let dir = state.ocp_state_dir.clone();
    let scan = blocking(move || Ok(scan_outbound_queue(&dir))).await?;
    let now = crate::now_unix();
    let mut body = scan.total().json(now);
    body["source"] = json!("ocp-spool:out");
    body["evidence_level"] = json!("queued");
    body["observed_at_unix"] = json!(now);
    body["note"] = json!(OUTBOUND_QUEUE_NOTE);
    Ok(private_response(body, StatusCode::OK))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup key with only a Message-ID (the vessel-wide spool lookup).
    fn mid_key(message_id: &str) -> OcpKey<'_> {
        OcpKey {
            message_id,
            queue: None,
            account_scoped: false,
        }
    }
    use crate::radio_observer::RadioObservation;
    use crate::status_summary::QueueObserverStatus;
    use axum::http::{header, HeaderValue};
    use std::{fs, sync::Arc};
    use tokio::sync::RwLock;
    use uuid::Uuid;

    const OBS: &str = "station-a:postfix:ABC123:1700000000";

    fn temp_db() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("oceanmail-status-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        (root, db)
    }

    /// Mirrors the recorder schemas in lib.rs.
    fn full_schema(connection: &Connection) {
        connection
            .execute_batch(
                "CREATE TABLE observed_outbound_jobs (observation_id TEXT PRIMARY KEY, queue_id TEXT,\n\
                   arrival_time_unix INTEGER, first_seen_at_unix INTEGER, last_seen_at_unix INTEGER,\n\
                   last_queue_name TEXT, last_delivery_state TEXT, sender TEXT, message_size INTEGER,\n\
                   recipients_json TEXT, present_in_postfix INTEGER, left_postfix_at_unix INTEGER);\n\
                 CREATE TABLE observed_outbound_events (event_id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
                   observation_id TEXT, observed_at_unix INTEGER, event_type TEXT, queue_name TEXT,\n\
                   delivery_state TEXT);\n\
                 CREATE TABLE observed_message_identities (message_id TEXT PRIMARY KEY,\n\
                   observation_id TEXT UNIQUE, postfix_queue_id TEXT, observed_at_unix INTEGER);",
            )
            .unwrap();
    }

    fn insert_job(connection: &Connection, present: i64) {
        connection
            .execute(
                "INSERT INTO observed_outbound_jobs VALUES (?1, 'ABC123', 1700000000, 100, 110,\n\
                 'deferred', 'deferred', 'alice@a.test', 10, '[{\"address\":\"bob@b.test\"}]', ?2, NULL)",
                params![OBS, present],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO observed_outbound_events(observation_id, observed_at_unix, event_type,\n\
                 queue_name, delivery_state) VALUES (?1, 100, 'first_seen', 'deferred', 'deferred')",
                params![OBS],
            )
            .unwrap();
    }

    fn step<'a>(trail: &'a EvidenceTrail, name: &str) -> &'a TrailStep {
        trail.steps.iter().find(|s| s.step == name).unwrap()
    }

    #[test]
    fn step_order_is_fixed() {
        assert_eq!(
            SPECS.iter().map(|s| s.step).collect::<Vec<_>>(),
            TRAIL_STEPS
        );
    }

    #[test]
    fn unknown_observation_and_missing_tables_are_not_found() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        assert!(load_evidence_trail(&connection, OBS).unwrap().is_none());
        full_schema(&connection);
        assert!(load_evidence_trail(&connection, OBS).unwrap().is_none());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn postfix_only_job_records_only_the_first_step() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 1);
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert_eq!(
            trail.strongest_recorded_step,
            Some("accepted_into_station_postfix")
        );
        // Step order now starts with the inbound OCP steps; select by name.
        for s in trail
            .steps
            .iter()
            .filter(|s| s.step != "accepted_into_station_postfix")
        {
            assert!(!s.recorded, "{} must be empty", s.step);
            assert!(s.records.is_empty());
            assert_eq!(s.first_observed_at_unix, None);
        }
        assert!(trail.currently_present_in_postfix);
        let _ = fs::remove_dir_all(root);
    }

    /// Tables left behind by the removed UUCP-era laboratory recorders are
    /// never read: their rows fill no step, and no step is inferred.
    #[test]
    fn rows_in_removed_recorder_tables_are_ignored() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 1);
        connection
            .execute_batch(&format!(
                "CREATE TABLE observed_remote_receipts (observation_id TEXT, postfix_queue_id TEXT,\n\
                   remote_system TEXT, uucp_job_id TEXT, message_id TEXT, receipt_kind TEXT,\n\
                   evidence_source TEXT, observed_at_unix INTEGER);\n\
                 INSERT INTO observed_remote_receipts VALUES ('{OBS}', 'ABC123', 'stationb', 'J1',\n\
                   '<m@a.test>', 'mailbox_message_present', 'lab', 210);"
            ))
            .unwrap();
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert_eq!(
            trail.strongest_recorded_step,
            Some("accepted_into_station_postfix")
        );
        let s = step(&trail, "remote_mailbox_receipt_observed");
        assert!(!s.recorded && !s.recorder_exists && !s.recorder_table_present);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn steps_without_recorders_are_always_empty() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        connection
            .execute(
                "INSERT INTO observed_outbound_events(observation_id, observed_at_unix, event_type)\n\
                 VALUES (?1, 120, 'left_postfix_queue')",
                params![OBS],
            )
            .unwrap();
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        for name in [
            "sent_over_link",
            "remote_mailbox_receipt_observed",
            "returned_remote_receipt_observed",
            "read_by_recipient",
        ] {
            let s = step(&trail, name);
            assert!(!s.recorded && !s.recorder_exists && s.records.is_empty());
        }
        let left = step(&trail, "left_postfix_queue");
        assert!(left.recorded);
        assert_eq!(left.first_observed_at_unix, Some(120));
        assert_eq!(trail.strongest_recorded_step, Some("left_postfix_queue"));
        assert!(!trail.currently_present_in_postfix);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reappeared_without_departure_is_not_left_postfix_queue() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 1);
        connection
            .execute(
                "INSERT INTO observed_outbound_events(observation_id, observed_at_unix, event_type)\n\
                 VALUES (?1, 130, 'reappeared')",
                params![OBS],
            )
            .unwrap();
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        let left = step(&trail, "left_postfix_queue");
        assert!(!left.recorded);
        assert!(left.records.is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn postfix_only_database_has_both_postfix_recorders() {
        let (root, db) = temp_db();
        crate::initialize_station(&db, "status-test").unwrap();
        let connection = Connection::open(&db).unwrap();
        insert_job(&connection, 1);
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert!(step(&trail, "left_postfix_queue").recorder_table_present);
        assert!(step(&trail, "left_postfix_queue").recorder_exists);
        let _ = fs::remove_dir_all(root);
    }

    // ------------------------------------------------------------ HTTP auth

    fn state_with(permissions: &[&str], db_path: PathBuf) -> (StatusApiState, String, PathBuf) {
        state_with_grants(permissions, serde_json::json!([]), db_path)
    }

    fn state_with_grants(
        permissions: &[&str],
        grants: Value,
        db_path: PathBuf,
    ) -> (StatusApiState, String, PathBuf) {
        let token = "c".repeat(64);
        let dir = std::env::temp_dir().join(format!("oceanmail-status-auth-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("auth.json");
        let config = serde_json::json!({"laboratory_only": true, "credentials": [{
            "token": token, "user_id": "user-a", "role": "owner_captain",
            "permissions": permissions, "device_id": "device-a", "device_trusted": true,
            "account_grants": grants, "expires_at_unix": 9_999_999_999i64
        }]});
        fs::write(&file, config.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let auth = LabAuth::from_runtime_file("station-a".into(), Some(&file)).unwrap();
        (
            StatusApiState {
                db_path,
                ocp_state_dir: PathBuf::from("/nonexistent/oceanmail/ocp/state"),
                auth,
                radio: Arc::new(RwLock::new(RadioObservation::not_configured())),
                queue: Arc::new(RwLock::new(QueueObserverStatus::new(30))),
            },
            token,
            dir,
        )
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        headers
    }

    async fn body(response: Response) -> Value {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn status_of(result: Result<Response, StatusError>) -> StatusCode {
        match result {
            Ok(response) => response.status(),
            Err(err) => err.into_response().status(),
        }
    }

    #[tokio::test]
    async fn authentication_and_permission_are_checked_before_lookup() {
        // The DB path does not exist: an auth bypass would surface as 503/404.
        let missing = PathBuf::from("/nonexistent/oceanmail/station.db");
        let (state, token, dir) = state_with(&["station_status_read"], missing.clone());

        assert_eq!(
            status_of(link_summary(State(state.clone()), HeaderMap::new()).await),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(link_summary(State(state.clone()), bearer(&"d".repeat(64))).await),
            StatusCode::UNAUTHORIZED
        );
        // station_status_read does not grant the vessel-wide evidence trail.
        assert_eq!(
            status_of(
                evidence_by_observation_id(
                    State(state.clone()),
                    ApiPath(OBS.into()),
                    bearer(&token)
                )
                .await
            ),
            StatusCode::FORBIDDEN
        );
        let (state2, token2, dir2) = state_with(&["outbound_evidence_read"], missing);
        // Owner/captain role and device trust do not grant link status.
        assert_eq!(
            status_of(link_summary(State(state2.clone()), bearer(&token2)).await),
            StatusCode::FORBIDDEN
        );
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(dir2);
    }

    #[tokio::test]
    async fn authorized_requests_return_private_uncached_bodies() {
        let (root, db) = temp_db();
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 1);
            connection
                .execute(
                    "INSERT INTO observed_message_identities VALUES ('<m@a.test>', ?1, 'ABC123', 105)",
                    params![OBS],
                )
                .unwrap();
        }
        let (state, token, dir) = state_with(
            &["station_status_read", "outbound_evidence_read"],
            db.clone(),
        );

        let response = link_summary(State(state.clone()), bearer(&token))
            .await
            .unwrap();
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let value = body(response).await;
        assert_eq!(value["radio"]["observer"], "not_configured");
        assert_eq!(value["radio"]["last_snapshot_age_seconds"], Value::Null);
        assert_eq!(value["radio"]["stale"], false);
        assert_eq!(value["transport_recorder_present"], false);
        assert!(value["remote_systems"].as_array().unwrap().is_empty());

        let value = body(
            evidence_by_observation_id(State(state.clone()), ApiPath(OBS.into()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["message_id"], "<m@a.test>");
        assert_eq!(value["steps"].as_array().unwrap().len(), TRAIL_STEPS.len());

        let by_message = evidence_by_message_id(
            State(state.clone()),
            Query(MessageIdQuery {
                message_id: Some("<m@a.test>".into()),
            }),
            bearer(&token),
        )
        .await
        .unwrap();
        assert_eq!(body(by_message).await["observation_id"], OBS);

        assert_eq!(
            status_of(
                evidence_by_message_id(
                    State(state.clone()),
                    Query(MessageIdQuery {
                        message_id: Some("<other@a.test>".into())
                    }),
                    bearer(&token),
                )
                .await
            ),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status_of(
                link_attempts(
                    State(state.clone()),
                    Query(AttemptQuery {
                        remote_system: None,
                        limit: Some(0)
                    }),
                    bearer(&token),
                )
                .await
            ),
            StatusCode::BAD_REQUEST
        );
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn account_sent_evidence_needs_grant_and_submission_binding() {
        let (root, db) = temp_db();
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 1);
            connection
                .execute(
                    "INSERT INTO observed_message_identities VALUES ('<m@a.test>', ?1, 'ABC123', 105)",
                    params![OBS],
                )
                .unwrap();
        }
        let grants = serde_json::json!([
            {"account_id": "alice", "permissions": ["sent_evidence_read"]},
            {"account_id": "bob", "permissions": ["context_read"]},
            {"account_id": "carol", "permissions": ["sent_evidence_read"]}
        ]);
        // No vessel-wide permission at all: the account grant alone decides.
        let (state, token, dir) = state_with_grants(&[], grants, db.clone());
        let by_obs = |account: &str| {
            account_evidence_by_observation_id(
                State(state.clone()),
                ApiPath((account.to_string(), OBS.to_string())),
                bearer(&token),
            )
        };
        // Granted, but nothing bound yet: not found.
        assert_eq!(status_of(by_obs("alice").await), StatusCode::NOT_FOUND);
        // Grant without sent_evidence_read, and no grant at all: forbidden.
        assert_eq!(status_of(by_obs("bob").await), StatusCode::FORBIDDEN);
        assert_eq!(status_of(by_obs("dave").await), StatusCode::FORBIDDEN);

        crate::submission::store_record(
            &db,
            &crate::submission::SubmissionRecord {
                queue_id: "ABC123".into(),
                account_id: "alice".into(),
                sasl_method: Some("PLAIN".into()),
            },
            1_700_000_004,
        )
        .unwrap();
        let value = body(by_obs("alice").await.unwrap()).await;
        assert_eq!(value["observation_id"], OBS);
        assert_eq!(value["submission_account"]["account_id"], "alice");
        assert_eq!(
            value["submission_account"]["evidence_source"],
            "postfix-policy-end-of-message"
        );
        // Another granted account cannot see alice's message.
        assert_eq!(status_of(by_obs("carol").await), StatusCode::NOT_FOUND);

        let by_message = account_evidence_by_message_id(
            State(state.clone()),
            ApiPath("alice".into()),
            Query(MessageIdQuery {
                message_id: Some("<m@a.test>".into()),
            }),
            bearer(&token),
        )
        .await
        .unwrap();
        assert_eq!(body(by_message).await["observation_id"], OBS);

        let sent = |account: &str| {
            account_sent(
                State(state.clone()),
                ApiPath(account.to_string()),
                Query(SentQuery { limit: None }),
                bearer(&token),
            )
        };
        let list = body(sent("alice").await.unwrap()).await;
        assert_eq!(list["messages"][0]["observation_id"], OBS);
        assert_eq!(
            list["messages"][0]["strongest_recorded_step"],
            "accepted_into_station_postfix"
        );
        let other = body(sent("carol").await.unwrap()).await;
        assert!(other["messages"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #770: an account's dashboard shows that account only, and a
    /// grant for one account reads no other account's dashboard.
    #[tokio::test]
    async fn account_dashboard_shows_only_the_granted_account() {
        let (root, db) = temp_db();
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 1);
        }
        let grants = serde_json::json!([
            {"account_id": "alice", "permissions": ["sent_evidence_read"]},
            {"account_id": "bob", "permissions": ["context_read"]}
        ]);
        let (state, token, dir) = state_with_grants(&[], grants, db.clone());
        polled(&state).await;
        let dashboard = |account: &str| {
            account_dashboard(
                State(state.clone()),
                ApiPath(account.to_string()),
                bearer(&token),
            )
        };
        // Nothing bound yet: an empty dashboard, budget unknown.
        let empty = body(dashboard("alice").await.unwrap()).await;
        assert_eq!(empty["account_id"], "alice");
        assert_eq!(empty["sent"]["messages"], 0);
        assert_eq!(empty["queue"]["messages_in_postfix"], 0);
        assert_eq!(empty["budget"]["state"], "unknown");
        // Cross-account: bob's grant has no sent_evidence_read, and carol
        // has no grant at all.
        assert_eq!(status_of(dashboard("bob").await), StatusCode::FORBIDDEN);
        assert_eq!(status_of(dashboard("carol").await), StatusCode::FORBIDDEN);

        crate::submission::store_record(
            &db,
            &crate::submission::SubmissionRecord {
                queue_id: "ABC123".into(),
                account_id: "alice".into(),
                sasl_method: Some("PLAIN".into()),
            },
            1_700_000_004,
        )
        .unwrap();
        let value = body(dashboard("alice").await.unwrap()).await;
        assert_eq!(value["sent"]["messages"], 1);
        assert_eq!(value["sent"]["list"], "/api/v1/accounts/alice/sent");
        assert_eq!(value["queue"]["messages_in_postfix"], 1);
        // No other account's name or message in the body.
        let text = value.to_string();
        assert!(!text.contains("bob") && !text.contains(OBS), "{text}");
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(root);
    }

    /// The queue observer finished a poll just now.
    async fn polled(state: &StatusApiState) {
        let mut queue = state.queue.write().await;
        queue.last_success_at_unix = Some(crate::now_unix());
        queue.last_observed_entry_count = Some(1);
        queue.consecutive_failures = 0;
    }

    /// Station #770: the account's queue count is given only while the queue
    /// observer's reading is current. A failed, stuck or not yet finished
    /// poll leaves the flags in the database as they were, so a count from
    /// them would read as an empty or a full queue that nobody saw.
    #[tokio::test]
    async fn account_dashboard_queue_is_unknown_without_a_current_reading() {
        let (root, db) = temp_db();
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 1);
        }
        crate::submission::store_record(
            &db,
            &crate::submission::SubmissionRecord {
                queue_id: "ABC123".into(),
                account_id: "alice".into(),
                sasl_method: Some("PLAIN".into()),
            },
            1_700_000_004,
        )
        .unwrap();
        let grants = json!([{"account_id": "alice", "permissions": ["sent_evidence_read"]}]);
        let (state, token, dir) = state_with_grants(&[], grants, db);
        let queue = || async {
            let answer = account_dashboard(
                State(state.clone()),
                ApiPath("alice".to_string()),
                bearer(&token),
            );
            body(answer.await.unwrap()).await["queue"].clone()
        };
        let unknown = |value: Value, observer: &str| {
            assert_eq!(value["state"], "unknown", "{value}");
            assert_eq!(value["messages_in_postfix"], Value::Null, "{value}");
            assert_eq!(value["observer"], observer, "{value}");
            assert!(value["reason"].as_str().is_some_and(|r| !r.is_empty()));
        };

        let waiting = queue().await;
        assert_eq!(waiting["observed_at_unix"], Value::Null, "{waiting}");
        unknown(waiting, "no_record");

        polled(&state).await;
        let known = queue().await;
        assert_eq!(known["state"], "known", "{known}");
        assert_eq!(known["messages_in_postfix"], 1);
        let at = known["observed_at_unix"].as_i64().unwrap();
        assert!(crate::now_unix() - at < 60);

        state.queue.write().await.consecutive_failures = 1;
        let failing = queue().await;
        assert_eq!(failing["observed_at_unix"], at, "the last good reading");
        unknown(failing, "failing");

        polled(&state).await;
        state.queue.write().await.last_success_at_unix = Some(at - 91);
        unknown(queue().await, "stale");
        let _ = fs::remove_dir_all(dir);
        let _ = fs::remove_dir_all(root);
    }

    // ------------------------------------------------------------ OCP spool

    const MID: &str = "<m@a.test>";
    const FP_OUT: &str = "aa11";
    const FP_IN: &str = "bb22";

    fn spool_dir(root: &std::path::Path) -> PathBuf {
        let dir = root.join("ocp-state");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_lines(dir: &std::path::Path, file: &str, lines: &[String]) {
        let mut body = lines.join("\n");
        body.push('\n');
        fs::write(dir.join(file), body).unwrap();
    }

    /// A relayed message: pulled in (custody given, no message_id), handed to
    /// Postfix (with message_id), then sent on (custody received, with
    /// message_id). Plus one unrelated record and malformed lines.
    fn write_relay_fixture(dir: &std::path::Path) {
        write_lines(
            dir,
            "custody-given.jsonl",
            &[
                json!({"peer": "stationc", "fp": FP_IN, "status": 0, "repeat": false,
                       "direction": "pulled", "ts": 90.5})
                .to_string(),
                json!({"peer": "stationc", "fp": "cc33", "status": 0, "repeat": false,
                       "direction": "pulled", "ts": 91.0})
                .to_string(),
            ],
        );
        write_lines(
            dir,
            "handed-to-postfix.jsonl",
            &[
                json!({"fp": FP_IN, "sender": "alice@a.test", "rcpts": ["bob@b.test"],
                       "evidence": "handed_to_postfix", "message_id": MID, "ts": 95.0})
                .to_string(),
                "not json".to_string(),
                json!({"fp": "zz", "evidence": "handed_to_postfix", "ts": 96.0}).to_string(),
            ],
        );
        write_lines(
            dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "name": "q1", "fp": FP_OUT, "status": 2,
                       "message_id": MID, "ts": 140.0})
                .to_string(),
                json!({"peer": "stationb", "name": "q1", "fp": FP_OUT, "status": 0,
                       "message_id": MID, "ts": 150.25})
                .to_string(),
                json!({"peer": "stationb", "name": "q2", "fp": "dd44", "status": 0,
                       "ts": 151.0})
                .to_string(),
                json!({"peer": "stationb", "fp": FP_OUT, "status": "stored", "ts": 152.0})
                    .to_string(),
            ],
        );
    }

    fn insert_identity(connection: &Connection) {
        connection
            .execute(
                "INSERT INTO observed_message_identities VALUES (?1, ?2, 'ABC123', 105)",
                params![MID, OBS],
            )
            .unwrap();
    }

    #[test]
    fn unusual_message_id_values_keep_the_record() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        let long = "x".repeat(MAX_OCP_MESSAGE_ID_BYTES + 1);
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                // Unfolded header with a tab, as #95 records it.
                json!({"fp": "a1", "status": 0, "message_id": "<a\tb@x>", "ts": 1.0}).to_string(),
                json!({"fp": "a2", "status": 0, "message_id": long, "ts": 2.0}).to_string(),
                json!({"fp": "a3", "status": 0, "message_id": 7, "ts": 3.0}).to_string(),
            ],
        );
        let scan = scan_ocp_spool(&dir);
        let s = scan.summary(OcpKind::CustodyReceived);
        assert_eq!((s.records, s.malformed_lines), (3, 0));
        assert_eq!(scan.matches(&mid_key("<a\tb@x>")).len(), 1);
        assert_eq!(scan.matches(&mid_key(&long)).len(), 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn missing_spool_directory_is_no_recorder() {
        let (root, _db) = temp_db();
        let scan = scan_ocp_spool(&root.join("absent"));
        assert!(!scan.readable);
        let view = scan.link_view();
        assert!(!view.state_dir_readable);
        assert!(!view.custody_received.file_present);
        assert_eq!(view.custody_received.records, 0);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn empty_and_absent_spool_files_count_nothing() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        fs::write(dir.join("custody-received.jsonl"), "").unwrap();
        let scan = scan_ocp_spool(&dir);
        assert!(scan.readable);
        let received = scan.summary(OcpKind::CustodyReceived);
        assert!(received.file_present);
        assert_eq!(
            (
                received.records,
                received.custody_stored,
                received.malformed_lines
            ),
            (0, Some(0), 0)
        );
        assert_eq!(received.latest_record_at_unix, None);
        assert!(!scan.summary(OcpKind::CustodyGiven).file_present);
        assert!(!scan.summary(OcpKind::HandedToPostfix).file_present);
        assert_eq!(scan.summary(OcpKind::HandedToPostfix).custody_stored, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn valid_records_are_counted_and_malformed_lines_skipped() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        write_relay_fixture(&dir);
        let scan = scan_ocp_spool(&dir);
        let received = scan.summary(OcpKind::CustodyReceived);
        // status "stored" (a string) is malformed, not custody.
        assert_eq!(
            (
                received.records,
                received.custody_stored,
                received.malformed_lines
            ),
            (3, Some(2), 1)
        );
        assert_eq!(received.latest_record_at_unix, Some(151));
        let handed = scan.summary(OcpKind::HandedToPostfix);
        // "not json" and fp "zz" (not hex) are malformed.
        assert_eq!((handed.records, handed.malformed_lines), (1, 2));
        let given = scan.summary(OcpKind::CustodyGiven);
        assert_eq!((given.records, given.custody_stored), (2, Some(2)));
        assert!(!received.truncated && !handed.truncated && !given.truncated);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #218 item 4: an item handed to Postfix twice (an in-doubt
    /// hand-off, then the retry) counts once.
    #[test]
    fn handed_to_postfix_counts_distinct_items() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        let lines: Vec<String> = [("ab", 1), ("AB", 2), ("cd", 3)]
            .iter()
            .map(|(fp, ts)| {
                json!({"fp": fp, "evidence": "handed_to_postfix", "ts": ts}).to_string()
            })
            .collect();
        write_lines(&dir, "handed-to-postfix.jsonl", &lines);
        let handed = scan_ocp_spool(&dir)
            .summary(OcpKind::HandedToPostfix)
            .clone();
        assert_eq!((handed.records, handed.malformed_lines), (2, 0));
        assert_eq!(handed.latest_record_at_unix, Some(3));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn oversized_spool_file_is_read_only_up_to_the_caps() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        let lines: Vec<String> = (0..1000)
            .map(|i| {
                json!({"peer": "stationb", "fp": format!("{i:04x}"), "status": 0,
                       "ts": 1000 + i})
                .to_string()
            })
            .collect();
        write_lines(&dir, "custody-received.jsonl", &lines);
        let len = fs::metadata(dir.join("custody-received.jsonl"))
            .unwrap()
            .len();

        // Byte cap: the newest lines survive, the cut first line is dropped.
        let scan = scan_ocp_spool_bounded(&dir, 4096, MAX_OCP_LINES);
        let s = scan.summary(OcpKind::CustodyReceived);
        assert!(len > 4096);
        assert!(s.truncated);
        assert!(s.records > 0 && s.records < 1000);
        assert_eq!(s.malformed_lines, 0, "a cut partial line is not counted");
        assert_eq!(s.latest_record_at_unix, Some(1999));

        // Line cap.
        let scan = scan_ocp_spool_bounded(&dir, MAX_OCP_FILE_BYTES, 10);
        let s = scan.summary(OcpKind::CustodyReceived);
        assert!(s.truncated);
        assert_eq!((s.records, s.latest_record_at_unix), (10, Some(1999)));

        // Within both caps nothing is cut.
        let s = scan_ocp_spool(&dir);
        assert!(!s.summary(OcpKind::CustodyReceived).truncated);
        assert_eq!(s.summary(OcpKind::CustodyReceived).records, 1000);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #277 (ADR-026 §6): each OCP custody record says whether the
    /// peer proved its link key. A record from before #311, or one whose
    /// field does not parse, never reads as authenticated. Only a stored
    /// record (status 0) is worded as accepted custody, and the wording
    /// follows the direction: the next hop took our item, or we took the
    /// peer's.
    #[test]
    fn ocp_custody_records_show_peer_auth() {
        let rec = |kind: OcpKind, status: u8, extra: Value| {
            let mut v = json!({"peer": "WKRP", "fp": "aa11", "status": status, "ts": 10.0});
            if let Value::Object(m) = extra {
                v.as_object_mut().unwrap().extend(m);
            }
            let line = v.to_string();
            parse_ocp_line(line.as_bytes(), kind)
                .unwrap()
                .trail_json(&mid_key(MID))
        };
        let authed = || json!({"peer_auth": "authenticated(wkrp-2026)"});
        let plain = || json!({"peer_auth": "unauthenticated"});
        use OcpKind::{CustodyGiven as Given, CustodyReceived as Received};

        let r = rec(Received, 0, authed());
        assert_eq!(r["peer_auth"], "authenticated");
        assert_eq!(r["peer_key_id"], "wkrp-2026");
        assert_eq!(
            r["custody_text"],
            "custody accepted by WKRP (authenticated)"
        );

        let r = rec(Received, 0, plain());
        assert_eq!(r["peer_auth"], "unauthenticated");
        assert!(r.get("peer_key_id").is_none());
        assert_eq!(
            r["custody_text"],
            "custody accepted by a peer claiming WKRP (not authenticated)"
        );

        // Direction: in custody-given, WKRP sent and this Station took it.
        for (kind, status, extra, text) in [
            (
                Given,
                0,
                authed(),
                "custody accepted from WKRP (authenticated)",
            ),
            (
                Given,
                0,
                plain(),
                "custody accepted from a peer claiming WKRP (not authenticated)",
            ),
            // Not stored: never worded as accepted custody, auth kept.
            (
                Received,
                2,
                authed(),
                "WKRP refused custody (authenticated)",
            ),
            (
                Received,
                1,
                plain(),
                "a peer claiming WKRP reported a fingerprint mismatch: bytes discarded, \
                 no custody (not authenticated)",
            ),
            (
                Given,
                2,
                authed(),
                "this Station refused custody from WKRP (authenticated)",
            ),
            (
                Given,
                1,
                authed(),
                "fingerprint mismatch on the item from WKRP: bytes discarded, no custody \
                 (authenticated)",
            ),
        ] {
            let r = rec(kind, status, extra);
            assert_eq!(r["custody_text"], text, "{kind:?} {status}");
            assert!(r["peer_auth"].is_string(), "{kind:?} {status}");
        }

        // Legacy (no field), garbled, and an over-long key id.
        let long = format!("authenticated({})", "k".repeat(MAX_OCP_FIELD_BYTES + 1));
        for extra in [
            json!({}),
            json!({"peer_auth": "authenticated()"}),
            json!({"peer_auth": 7}),
            json!({"peer_auth": long}),
        ] {
            let r = rec(Received, 0, extra.clone());
            assert_eq!(r["peer_auth"], "unauthenticated", "{extra}");
            assert!(r.get("peer_key_id").is_none(), "{extra}");
        }

        // No peer name (lab `send` records): the text invents none.
        let line = json!({"fp": "aa11", "status": 0, "ts": 1.0,
                          "peer_auth": "authenticated(k1)"})
        .to_string();
        let r = parse_ocp_line(line.as_bytes(), Received)
            .unwrap()
            .trail_json(&mid_key(MID));
        assert_eq!(
            r["custody_text"],
            "custody accepted by the peer holding link key k1 (authenticated)"
        );

        // A hand-off record is not custody and carries no peer_auth.
        let line = json!({"fp": "aa11", "evidence": "handed_to_postfix", "ts": 1.0,
                          "peer_auth": "authenticated(k1)"})
        .to_string();
        let r = parse_ocp_line(line.as_bytes(), OcpKind::HandedToPostfix)
            .unwrap()
            .trail_json(&mid_key(MID));
        assert!(r.get("peer_auth").is_none());
        assert!(r.get("custody_text").is_none());
    }

    /// Station #113: with no Message-ID recorded, an observation joins its
    /// OCP item through the Postfix queue id `enqueue` recorded, inside the
    /// arrival window; a reused queue id outside it joins nothing; a record
    /// without a queue id (or without an enqueue time) joins nothing.
    #[test]
    fn trail_joins_ocp_records_by_queue_id_in_the_arrival_window() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        let at = 1_700_000_000_i64; // insert_job's arrival time, queue id ABC123
        let rec = |fp: &str, extra: Value| {
            let mut v = json!({"peer": "stationb", "name": "q", "fp": fp, "status": 0,
                               "ts": (at + 600) as f64});
            if let Value::Object(m) = extra {
                for (k, x) in m {
                    v[k] = x;
                }
            }
            v.to_string()
        };
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        let received = |lines: &[String]| {
            write_lines(&dir, "custody-received.jsonl", lines);
            let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan_ocp_spool(&dir))
                .unwrap()
                .unwrap();
            assert!(trail.message_id.is_none());
            let step = step(&trail, "ocp_custody_received_by_next_hop");
            (step.recorded, step.records.clone())
        };

        // Hit: same queue id, queued 10 s after arrival.
        let (recorded, records) = received(&[
            rec(
                "ee55",
                json!({"queue_id": "ABC123", "enqueued_at_unix": at + 10}),
            ),
            rec(
                "ff66",
                json!({"queue_id": "XYZ789", "enqueued_at_unix": at + 10}),
            ),
        ]);
        assert!(recorded);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["fp"], "ee55");
        assert_eq!(records[0]["joined_by"], "queue_id");
        // The window's edges are the submission binding's.
        for edge in [
            at - crate::submission::WINDOW_BEFORE_ARRIVAL,
            at + crate::submission::WINDOW_AFTER_ARRIVAL,
        ] {
            let (recorded, _) = received(&[rec(
                "ee55",
                json!({"queue_id": "ABC123", "enqueued_at_unix": edge}),
            )]);
            assert!(recorded, "{edge}");
        }

        // Postfix reused the queue id hours later: not this observation.
        for outside in [
            at - crate::submission::WINDOW_BEFORE_ARRIVAL - 1,
            at + crate::submission::WINDOW_AFTER_ARRIVAL + 1,
            at + 7 * 24 * 3600,
        ] {
            let (recorded, records) = received(&[rec(
                "ee55",
                json!({"queue_id": "ABC123", "enqueued_at_unix": outside}),
            )]);
            assert!(!recorded && records.is_empty(), "{outside}");
        }

        // No queue id, a malformed one, or no enqueue time: no OCP steps, no
        // guessing from the arrival time alone.
        for extra in [
            json!({}),
            json!({"queue_id": "ABC123"}),
            json!({"queue_id": "ABC-123", "enqueued_at_unix": at}),
            json!({"queue_id": 7, "enqueued_at_unix": at}),
        ] {
            let (recorded, records) = received(&[rec("ee55", extra.clone())]);
            assert!(!recorded && records.is_empty(), "{extra}");
        }
        let _ = fs::remove_dir_all(&root);
    }

    /// PR #891 (Cally's M1): a Message-ID learned from the message's own
    /// copies is shown, but joins nothing. The copy is joined by its queue
    /// id, and another message's record with the same Message-ID, but
    /// another queue id and fingerprint, stays out of this trail.
    #[test]
    fn a_carried_message_id_is_shown_but_joins_nothing() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        let at = 1_700_000_000_i64; // insert_job's arrival time, queue id ABC123
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        let rec = |fp: &str, queue_id: &str| {
            json!({"peer": "stationb", "name": "q", "fp": fp, "status": 0,
                   "ts": (at + 600) as f64, "queue_id": queue_id,
                   "enqueued_at_unix": at + 10, "message_id": "<m@x.test>"})
            .to_string()
        };
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[rec("ee55", "ABC123"), rec("ff66", "XYZ789")],
        );
        let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan_ocp_spool(&dir))
            .unwrap()
            .unwrap();
        assert_eq!(trail.message_id.as_deref(), Some("<m@x.test>"));
        let step = step(&trail, "ocp_custody_received_by_next_hop");
        assert!(step.recorded);
        assert_eq!(step.records.len(), 1, "{:?}", step.records);
        assert_eq!(step.records[0]["fp"], "ee55");
        assert_eq!(step.records[0]["joined_by"], "queue_id");
        let _ = fs::remove_dir_all(&root);
    }

    /// Per-account routes join spool records on the queue id, never on the
    /// Message-ID alone: alice and bob both send a message with the same
    /// Message-ID, and neither account's trail shows the other's records.
    /// The vessel-wide trail still joins on the Message-ID.
    #[test]
    fn accounts_sharing_a_message_id_see_none_of_each_others_records() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        let at = 1_700_000_000_i64;
        let bob_obs = "station-a:postfix:XYZ789:1700000000";
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        insert_identity(&connection);
        connection
            .execute(
                "INSERT INTO observed_outbound_jobs VALUES (?1, 'XYZ789', ?2, 100, 110,\n\
                 'deferred', 'deferred', 'bob@a.test', 10, '[{\"address\":\"dan@b.test\"}]', 0, NULL)",
                params![bob_obs, at],
            )
            .unwrap();
        for (queue_id, account) in [("ABC123", "alice"), ("XYZ789", "bob")] {
            crate::submission::store_record(
                &db,
                &crate::submission::SubmissionRecord {
                    queue_id: queue_id.into(),
                    account_id: account.into(),
                    sasl_method: Some("PLAIN".into()),
                },
                at + 4,
            )
            .unwrap();
        }
        // Each account's item, both carrying alice's Message-ID.
        let rec = |fp: &str, queue_id: &str| {
            json!({"peer": "stationb", "name": "q", "fp": fp, "status": 0, "ts": (at + 50) as f64,
                   "message_id": MID, "queue_id": queue_id, "enqueued_at_unix": at + 5})
            .to_string()
        };
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[rec("aa11", "ABC123"), rec("bb22", "XYZ789")],
        );
        let fps = |trail: &Value| -> Vec<String> {
            trail["steps"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|s| s["records"].as_array().unwrap().clone())
                .filter_map(|r| r["fp"].as_str().map(str::to_string))
                .collect()
        };
        let alice = account_trail(&connection, "alice", OBS, &dir)
            .unwrap()
            .unwrap();
        assert_eq!(fps(&alice), vec!["aa11"], "{alice}");
        let bob = account_trail(&connection, "bob", bob_obs, &dir)
            .unwrap()
            .unwrap();
        assert_eq!(fps(&bob), vec!["bb22"], "{bob}");
        // Both records carry the shared Message-ID, but the queue id joined
        // them, and the trail must say that.
        let joined = |trail: &Value| -> Vec<String> {
            trail["steps"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|s| s["records"].as_array().unwrap().clone())
                .filter(|r| r["fp"].is_string())
                .map(|r| r["joined_by"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(joined(&alice), vec!["queue_id"], "{alice}");
        assert_eq!(joined(&bob), vec!["queue_id"], "{bob}");
        // Neither account reaches the other's observation at all.
        assert!(account_trail(&connection, "bob", OBS, &dir)
            .unwrap()
            .is_none());
        assert!(account_trail(&connection, "alice", bob_obs, &dir)
            .unwrap()
            .is_none());

        // The vessel-wide trail (station_status_read) joins on the Message-ID.
        let vessel = load_evidence_trail_with_ocp(&connection, OBS, &scan_ocp_spool(&dir))
            .unwrap()
            .unwrap();
        let vessel = serde_json::to_value(vessel).unwrap();
        let mut got = fps(&vessel);
        got.sort();
        assert_eq!(got, vec!["aa11", "bb22"]);
        let _ = fs::remove_dir_all(&root);
    }

    /// Station #113 review (B1): Postfix reused queue id ABC123 for a second
    /// job 1000 s after the first. A record queued inside both arrival
    /// windows could belong to either job, so it joins neither; one inside
    /// only the second job's window joins that job alone.
    #[test]
    fn a_queue_id_record_two_jobs_could_own_joins_neither() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        let at = 1_700_000_000_i64;
        let obs2 = "station-a:postfix:ABC123:1700001000";
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        connection
            .execute(
                "INSERT INTO observed_outbound_jobs VALUES (?1, 'ABC123', ?2, 1100, 1110,\n\
                 'deferred', 'deferred', 'carol@a.test', 10, '[{\"address\":\"dan@b.test\"}]', 0, NULL)",
                params![obs2, at + 1000],
            )
            .unwrap();
        let rec = |fp: &str, enqueued: i64| {
            json!({"peer": "stationb", "name": "q", "fp": fp, "status": 0, "ts": (at + 5000) as f64,
                   "queue_id": "ABC123", "enqueued_at_unix": enqueued})
            .to_string()
        };
        let custody = |obs: &str, lines: &[String]| {
            write_lines(&dir, "custody-received.jsonl", lines);
            let trail = load_evidence_trail_with_ocp(&connection, obs, &scan_ocp_spool(&dir))
                .unwrap()
                .unwrap();
            let step = step(&trail, "ocp_custody_received_by_next_hop");
            (step.recorded, step.records.len())
        };
        // In both windows: ambiguous, so neither observation shows custody.
        let both = [rec("ee55", at + 1010)];
        assert_eq!(custody(OBS, &both), (false, 0));
        assert_eq!(custody(obs2, &both), (false, 0));
        // Inside only the second job's window (over an hour after the first).
        let second = [rec("ff66", at + 3700)];
        assert_eq!(custody(OBS, &second), (false, 0));
        assert_eq!(custody(obs2, &second), (true, 1));
        // Inside only the first job's window (before the second arrived).
        let first = [rec("aa77", at + 10)];
        assert_eq!(custody(OBS, &first), (true, 1));
        assert_eq!(custody(obs2, &first), (false, 0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn trail_joins_ocp_records_by_message_id_and_fingerprint() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        write_relay_fixture(&dir);
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        insert_identity(&connection);
        let scan = scan_ocp_spool(&dir);
        let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan)
            .unwrap()
            .unwrap();

        // custody-given has no message_id: joined through the fingerprint
        // of the handed_to_postfix record that has one. cc33 is not joined.
        let given = step(&trail, "ocp_custody_given");
        assert!(given.recorded && given.recorder_exists && given.recorder_table_present);
        assert_eq!(given.records.len(), 1);
        assert_eq!(given.records[0]["fp"], FP_IN);
        assert_eq!(given.records[0]["joined_by"], "fingerprint");
        assert_eq!(given.first_observed_at_unix, Some(90));

        let handed = step(&trail, "handed_to_postfix");
        assert!(handed.recorded);
        assert_eq!(handed.records[0]["joined_by"], "message_id");
        // No addresses copied from the spool into step records.
        assert!(handed.records[0].get("sender").is_none());
        assert!(handed.records[0].get("rcpts").is_none());

        // The refused attempt is listed, but the first custody is the stored one.
        let received = step(&trail, "ocp_custody_received_by_next_hop");
        assert!(received.recorded);
        assert_eq!(received.records.len(), 2);
        assert_eq!(received.first_observed_at_unix, Some(150));
        assert!(received.records.iter().all(|r| r["fp"] == FP_OUT));

        assert_eq!(
            trail.strongest_recorded_step,
            Some("ocp_custody_received_by_next_hop")
        );
        // Custody at the next hop does not fill any later or link step.
        for name in [
            "sent_over_link",
            "remote_mailbox_receipt_observed",
            "returned_remote_receipt_observed",
            "read_by_recipient",
        ] {
            assert!(!step(&trail, name).recorded, "{name}");
        }
        // The vessel-wide wrapper without a spool stays as before.
        let plain = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert!(!step(&plain, "ocp_custody_received_by_next_hop").recorded);
        assert_eq!(
            plain.strongest_recorded_step,
            Some("accepted_into_station_postfix")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn joined_by_names_the_key_that_matched_and_mismatch_is_not_custody() {
        let (root, _db) = temp_db();
        let dir = spool_dir(&root);
        write_lines(
            &dir,
            "handed-to-postfix.jsonl",
            &[
                json!({"fp": FP_IN, "evidence": "handed_to_postfix", "message_id": MID, "ts": 95.0})
                    .to_string(),
            ],
        );
        // Same fingerprint, but this record carries another Message-ID: it is
        // matched through the fingerprint, must say so, is flagged as a
        // conflict and does not fill its step (station #167).
        write_lines(
            &dir,
            "custody-given.jsonl",
            &[
                json!({"peer": "stationc", "fp": FP_IN, "status": 0, "message_id": "<x@c.test>",
                       "direction": "answered", "ts": 90.0})
                .to_string(),
            ],
        );
        // Mismatch (1) only: listed nowhere, and not custody.
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "fp": FP_OUT, "status": 1, "message_id": MID, "ts": 140.0})
                    .to_string(),
            ],
        );
        let scan = scan_ocp_spool(&dir);
        let trail = ocp_spool_only_trail(&scan, MID).unwrap();
        let step = |name: &str| {
            trail["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["step"] == name)
                .unwrap()
                .clone()
        };
        assert_eq!(
            step("handed_to_postfix")["records"][0]["joined_by"],
            "message_id"
        );
        assert!(step("handed_to_postfix")["records"][0]
            .get("message_id_conflict")
            .is_none());
        let given = step("ocp_custody_given");
        assert_eq!(given["recorded"], false);
        assert!(given["first_observed_at_unix"].is_null());
        assert_eq!(given["records"].as_array().unwrap().len(), 1);
        assert_eq!(given["records"][0]["joined_by"], "fingerprint");
        assert_eq!(given["records"][0]["message_id_conflict"], true);
        // The other message's own Message-ID is never echoed.
        assert!(!trail.to_string().contains("<x@c.test>"));
        let received = step("ocp_custody_received_by_next_hop");
        assert_eq!(received["recorded"], false);
        assert!(received["records"].as_array().unwrap().is_empty());
        assert_eq!(trail["strongest_recorded_step"], "handed_to_postfix");

        // A Message-ID whose only record is a mismatch has no recorded step.
        fs::remove_file(dir.join("handed-to-postfix.jsonl")).unwrap();
        assert!(ocp_spool_only_trail(&scan_ocp_spool(&dir), MID).is_none());
        let _ = fs::remove_dir_all(root);
    }

    /// Station #167: a fingerprint-joined record that names another
    /// Message-ID is listed and flagged but fills nothing; one without a
    /// Message-ID keeps the plain fingerprint join.
    #[test]
    fn conflicting_message_id_is_flagged_and_does_not_fill_a_step() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "fp": FP_OUT, "status": 0, "message_id": MID, "ts": 150.0})
                    .to_string(),
            ],
        );
        // Both share FP_OUT with the record above. The first names another
        // message and is the older one; the second carries no Message-ID.
        write_lines(
            &dir,
            "custody-given.jsonl",
            &[
                json!({"peer": "stationc", "fp": FP_OUT, "status": 0, "message_id": "<other@c.test>",
                       "direction": "answered", "ts": 80.0})
                .to_string(),
                json!({"peer": "stationc", "fp": FP_OUT, "status": 0, "direction": "pulled",
                       "ts": 90.0})
                .to_string(),
            ],
        );
        // A hand-off that names another message: the only record of its kind.
        write_lines(
            &dir,
            "handed-to-postfix.jsonl",
            &[json!({"fp": FP_OUT, "evidence": "handed_to_postfix",
                       "message_id": "<other@c.test>", "ts": 95.0})
            .to_string()],
        );
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        insert_identity(&connection);
        let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan_ocp_spool(&dir))
            .unwrap()
            .unwrap();

        // Filled by the record without a Message-ID alone; the conflicting
        // one is listed beside it and does not set the first-observed time.
        let given = step(&trail, "ocp_custody_given");
        assert!(given.recorded);
        assert_eq!(given.first_observed_at_unix, Some(90));
        assert_eq!(given.records.len(), 2);
        assert_eq!(given.records[0]["message_id_conflict"], true);
        assert_eq!(given.records[0]["joined_by"], "fingerprint");
        assert!(given.records[1].get("message_id_conflict").is_none());
        assert_eq!(given.records[1]["joined_by"], "fingerprint");

        // Not custody-specific: the conflicting hand-off is listed, flagged,
        // and its step stays unrecorded.
        let handed = step(&trail, "handed_to_postfix");
        assert!(!handed.recorded);
        assert_eq!(handed.first_observed_at_unix, None);
        assert_eq!(handed.records.len(), 1);
        assert_eq!(handed.records[0]["message_id_conflict"], true);

        let received = step(&trail, "ocp_custody_received_by_next_hop");
        assert!(received.recorded);
        assert!(received.records[0].get("message_id_conflict").is_none());
        assert_eq!(received.records[0]["joined_by"], "message_id");

        // Conflicts alone never make a spool-only answer.
        fs::remove_file(dir.join("custody-received.jsonl")).unwrap();
        assert!(ocp_spool_only_trail(&scan_ocp_spool(&dir), MID).is_none());
        let _ = fs::remove_dir_all(root);
    }

    /// Station #167: a pre-#112 spool may hold answered-call custody at the
    /// spool root. It is flagged by presence, never read or counted.
    #[tokio::test]
    async fn legacy_root_custody_file_is_flagged_and_not_read() {
        let (root, db) = temp_db();
        let dir = root.join("spool").join("state");
        fs::create_dir_all(&dir).unwrap();
        let (mut state, token, auth_dir) = state_with(&["station_status_read"], db.clone());
        state.ocp_state_dir = dir.clone();
        let link = |state: StatusApiState| {
            let headers = bearer(&token);
            async move { body(link_summary(State(state), headers).await.unwrap()).await }
        };

        let value = link(state.clone()).await;
        assert!(value["warnings"].as_array().unwrap().is_empty());

        // A directory of that name is not the legacy file.
        fs::create_dir(root.join("spool").join("custody-given.jsonl")).unwrap();
        assert!(!scan_ocp_spool(&dir).legacy_answered_custody_present);
        fs::remove_dir(root.join("spool").join("custody-given.jsonl")).unwrap();

        write_lines(
            &root.join("spool"),
            "custody-given.jsonl",
            &[
                json!({"peer": "stationc", "fp": FP_IN, "status": 0, "message_id": MID, "ts": 90.0})
                    .to_string(),
            ],
        );
        let scan = scan_ocp_spool(&dir);
        assert!(scan.legacy_answered_custody_present);
        // Not read: no count, no record, no step.
        assert!(!scan.summary(OcpKind::CustodyGiven).file_present);
        assert_eq!(scan.summary(OcpKind::CustodyGiven).records, 0);
        assert!(scan.matches(&mid_key(MID)).is_empty());
        assert!(ocp_spool_only_trail(&scan, MID).is_none());

        let value = link(state.clone()).await;
        let warnings = value["warnings"].as_array().unwrap();
        assert_eq!(warnings.len(), 1);
        let text = warnings[0].as_str().unwrap();
        assert!(text.starts_with("legacy_answered_call_custody:"));
        assert!(text.contains("not read"));
        assert_eq!(value["ocp_spool"]["custody_given"]["file_present"], false);
        let whole = value.to_string();
        for leak in [MID, FP_IN, "stationc", "spool/state"] {
            assert!(!whole.contains(leak), "link view leaks {leak}");
        }

        // No state directory: nothing is looked at, so nothing is flagged.
        state.ocp_state_dir = root.join("spool").join("absent");
        assert!(link(state).await["warnings"].as_array().unwrap().is_empty());
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn records_without_message_id_or_custody_do_not_fill_steps() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        // Pre-#95 records: no message_id anywhere; and a refused-only item.
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "fp": FP_OUT, "status": 0, "ts": 150.0}).to_string(),
                json!({"peer": "stationb", "fp": "ee55", "status": 2, "message_id": "<r@a.test>",
                       "ts": 151.0})
                .to_string(),
            ],
        );
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 1);
        let scan = scan_ocp_spool(&dir);

        // Observation without a recorded Message-ID: no key, nothing joined.
        let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan)
            .unwrap()
            .unwrap();
        let received = step(&trail, "ocp_custody_received_by_next_hop");
        assert!(!received.recorded && received.records.is_empty());
        assert!(received.recorder_exists && received.recorder_table_present);
        // No custody-given file: the recorder has not run here.
        assert!(!step(&trail, "ocp_custody_given").recorder_table_present);

        // A Message-ID whose only record is refused: not custody.
        connection
            .execute(
                "INSERT INTO observed_message_identities VALUES ('<r@a.test>', ?1, 'ABC123', 105)",
                params![OBS],
            )
            .unwrap();
        let trail = load_evidence_trail_with_ocp(&connection, OBS, &scan)
            .unwrap()
            .unwrap();
        let received = step(&trail, "ocp_custody_received_by_next_hop");
        assert!(!received.recorded && received.records.is_empty());
        assert_eq!(received.first_observed_at_unix, None);
        assert_eq!(
            trail.strongest_recorded_step,
            Some("accepted_into_station_postfix")
        );
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn link_view_reads_spool_without_message_detail() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        write_relay_fixture(&dir);
        let (mut state, token, auth_dir) = state_with(&["station_status_read"], db.clone());
        state.ocp_state_dir = dir.clone();
        let value = body(
            link_summary(State(state.clone()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["transport_recorder_present"], true);
        assert!(value["remote_systems"].as_array().unwrap().is_empty());
        assert_eq!(value["ocp_spool"]["custody_received"]["custody_stored"], 2);
        assert_eq!(value["ocp_spool"]["handed_to_postfix"]["records"], 1);
        let text = value.to_string();
        for leak in [
            "alice@a.test",
            "bob@b.test",
            MID,
            FP_OUT,
            FP_IN,
            "stationb",
            "stationc",
            "ocp-state",
        ] {
            assert!(!text.contains(leak), "link view leaks {leak}");
        }

        // Missing directory: no recorder.
        state.ocp_state_dir = root.join("absent");
        let value = body(link_summary(State(state), bearer(&token)).await.unwrap()).await;
        assert_eq!(value["transport_recorder_present"], false);
        assert_eq!(value["ocp_spool"]["state_dir_readable"], false);
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #810: the running session in the link view. No file is
    /// `null`; one no longer refreshed gives no figures; a damaged one is
    /// unknown, by a fixed text without a path.
    #[tokio::test]
    async fn link_view_shows_the_running_session() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        let (mut state, token, auth_dir) = state_with(&["station_status_read"], db);
        state.ocp_state_dir = dir.clone();
        let link = || async {
            body(
                link_summary(State(state.clone()), bearer(&token))
                    .await
                    .unwrap(),
            )
            .await
        };
        let value = link().await;
        assert_eq!(value["session"], Value::Null, "{value}");
        assert!(value.get("session_error").is_none(), "{value}");

        let live = crate::ocp_live_session::LiveDisplay::start(
            &dir,
            crate::ocp_session_usage::Side::Placed,
            crate::ocp::live::SessionWatch::new(),
            None,
        )
        .unwrap();
        let mut value = link().await;
        let session = &mut value["session"];
        assert!(session["started_unix"].is_i64() && session["updated_unix"].is_i64());
        session["started_unix"] = json!(1);
        session["updated_unix"] = json!(2);
        assert_eq!(
            *session,
            json!({
                "state": "running",
                "side": "placed",
                "started_unix": 1,
                "updated_unix": 2,
                "phase": "hello",
                "receiving": null,
                "sending": null,
                "modem_backlog_bytes": null,
            })
        );

        let file = dir.join(crate::ocp_live_session::FILE_NAME);
        let mut left: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        drop(live);
        left["updated_unix"] = json!(1_700_000_000);
        fs::write(&file, left.to_string()).unwrap();
        assert_eq!(
            link().await["session"],
            json!({"state": "stale", "updated_unix": 1_700_000_000})
        );

        fs::write(&file, "x").unwrap();
        let value = link().await;
        assert_eq!(value["session"], Value::Null, "{value}");
        assert_eq!(value["session_error"], "the live session file is not valid");
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #681: today's metered airtime in the link view. Absent and
    /// unreadable ledgers are `null`, never zeros; an unreadable one says
    /// so without any path or database detail.
    #[tokio::test]
    async fn link_view_shows_todays_airtime_from_the_ledger() {
        let (root, db) = temp_db();
        let (state, token, auth_dir) = state_with(&["station_status_read"], db.clone());
        let link = || async {
            body(
                link_summary(State(state.clone()), bearer(&token))
                    .await
                    .unwrap(),
            )
            .await
        };

        // No ledger in the Station database: not metered here.
        Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let value = link().await;
        assert_eq!(value["airtime"], Value::Null, "{value}");
        assert!(value.get("airtime_error").is_none(), "{value}");

        // The ledger, with today's totals (whole seconds, rounded down).
        let today = crate::ocp_airtime::utc_day(crate::now_unix());
        let ledger = crate::ocp_airtime::AirtimeLedger::open(&db).unwrap();
        ledger
            .add(
                today,
                crate::ocp_airtime::Airtime::Placed,
                std::time::Duration::from_millis(61_900),
            )
            .unwrap();
        ledger
            .add(
                today,
                crate::ocp_airtime::Airtime::Answered,
                std::time::Duration::from_secs(7),
            )
            .unwrap();
        drop(ledger);
        let value = link().await;
        assert_eq!(
            value["airtime"],
            json!({"utc_day": today, "placed_s": 61, "answered_s": 7}),
            "{value}"
        );
        assert!(value.get("airtime_error").is_none(), "{value}");

        // A ledger it can't read: unknown, not zero, and no path.
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "DROP TABLE ocp_airtime; CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY)",
            )
            .unwrap();
        let value = link().await;
        assert_eq!(value["airtime"], Value::Null, "{value}");
        let error = value["airtime_error"].as_str().unwrap();
        assert!(error.starts_with("unknown:"), "{error}");
        assert!(!value.to_string().contains(&root.display().to_string()));
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #750: the days bound follows the ledger's keep, and the
    /// fixed 400 text names it.
    #[test]
    fn airtime_days_bound_is_the_ledger_keep() {
        assert_eq!(i64::from(MAX_AIRTIME_DAYS), crate::ocp_airtime::KEEP_DAYS);
        assert_eq!(
            AIRTIME_DAYS_INVALID,
            format!("days must be a whole number 1..={MAX_AIRTIME_DAYS}")
        );
    }

    /// Station #750: airtime for the last N UTC days. Absent and
    /// unreadable ledgers are `null`, never zeros; days without a row are
    /// zeros; `days` outside 1..=400 or not a number is one fixed 400; the
    /// database is read, never written; and the route needs
    /// station_status_read.
    #[tokio::test]
    async fn link_airtime_gives_each_day_and_checks_days() {
        let (root, db) = temp_db();
        let (state, token, auth_dir) = state_with(&["station_status_read"], db.clone());
        let ask = |days: Option<&str>| {
            let state = state.clone();
            let headers = bearer(&token);
            let days = days.map(str::to_owned);
            async move { link_airtime(State(state), Query(AirtimeQuery { days }), headers).await }
        };
        let get = |days: Option<&'static str>| async move { body(ask(days).await.unwrap()).await };

        // No ledger: not metered here.
        Connection::open(&db)
            .unwrap()
            .execute_batch("CREATE TABLE other (x INTEGER)")
            .unwrap();
        let value = get(None).await;
        assert_eq!(value["days"], 7, "{value}");
        assert_eq!(value["airtime"], Value::Null, "{value}");
        assert!(value.get("airtime_error").is_none(), "{value}");

        // The ledger: today and two days ago have rows, yesterday is zero.
        let today = crate::ocp_airtime::utc_day(crate::now_unix());
        let ledger = crate::ocp_airtime::AirtimeLedger::open(&db).unwrap();
        let add = |day, kind, ms| {
            ledger
                .add(day, kind, std::time::Duration::from_millis(ms))
                .unwrap();
        };
        add(today, crate::ocp_airtime::Airtime::Placed, 61_900);
        add(today - 2, crate::ocp_airtime::Airtime::Answered, 7_000);
        add(today - 3, crate::ocp_airtime::Airtime::Placed, 9_000);
        drop(ledger);
        let before = fs::read(&db).unwrap();
        let value = get(Some("3")).await;
        assert_eq!(value["days"], 3, "{value}");
        assert_eq!(
            value["airtime"],
            json!([
                {"utc_day": today, "placed_s": 61, "answered_s": 0},
                {"utc_day": today - 1, "placed_s": 0, "answered_s": 0},
                {"utc_day": today - 2, "placed_s": 0, "answered_s": 7},
            ]),
            "{value}"
        );
        assert!(value.get("airtime_error").is_none(), "{value}");
        assert_eq!(get(None).await["airtime"].as_array().unwrap().len(), 7);
        assert_eq!(get(Some("1")).await["airtime"].as_array().unwrap().len(), 1);
        let most = get(Some("400")).await;
        let most = most["airtime"].as_array().unwrap();
        assert_eq!(most.len(), 400);
        assert_eq!(most[399]["utc_day"], today - 399);
        assert_eq!(fs::read(&db).unwrap(), before, "nothing written");

        // Out of range or not a number: one fixed text.
        for bad in [
            "0",
            "401",
            "4294967296",
            "-1",
            "+7",
            " 7",
            "7d",
            "",
            "seven",
        ] {
            let response = ask(Some(bad)).await.unwrap_err().into_response();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{bad:?}");
            assert_eq!(
                body(response).await,
                json!({"error": "bad_request", "message": AIRTIME_DAYS_INVALID}),
                "{bad:?}"
            );
        }

        // A ledger it can't read: unknown, not zero, and no path.
        Connection::open(&db)
            .unwrap()
            .execute_batch(
                "DROP TABLE ocp_airtime; CREATE TABLE ocp_airtime (utc_day INTEGER PRIMARY KEY)",
            )
            .unwrap();
        let value = get(None).await;
        assert_eq!(value["airtime"], Value::Null, "{value}");
        let error = value["airtime_error"].as_str().unwrap();
        assert!(error.starts_with("unknown:"), "{error}");
        assert!(!value.to_string().contains(&root.display().to_string()));

        // Another permission does not read it.
        let (other, other_token, other_dir) = state_with(&["outbound_evidence_read"], db.clone());
        let denied = link_airtime(
            State(other),
            Query(AirtimeQuery { days: None }),
            bearer(&other_token),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN);
        let _ = fs::remove_dir_all(other_dir);
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Station #96 option 2: with no recorded observation for a Message-ID,
    /// the vessel-wide route answers from the spool; per-account routes don't.
    #[tokio::test]
    async fn vessel_wide_message_id_lookup_falls_back_to_the_spool() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        write_relay_fixture(&dir);
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "fp": "ee55", "status": 2, "message_id": "<r@a.test>",
                       "ts": 10.0})
                .to_string(),
            ],
        );
        let (mut state, token, auth_dir) = state_with(&["outbound_evidence_read"], db.clone());
        state.ocp_state_dir = dir.clone();
        let query = |m: &str| {
            Query(MessageIdQuery {
                message_id: Some(m.into()),
            })
        };

        // Refused-only and unknown Message-IDs: nothing recorded, not found.
        for m in ["<r@a.test>", "<nobody@a.test>"] {
            assert_eq!(
                status_of(
                    evidence_by_message_id(State(state.clone()), query(m), bearer(&token)).await
                ),
                StatusCode::NOT_FOUND
            );
        }

        // The fixture was replaced above; write it again for the match.
        write_relay_fixture(&dir);
        let value = body(
            evidence_by_message_id(State(state.clone()), query(MID), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["source"], "ocp-spool-only");
        assert!(value["observation_id"].is_null());
        assert_eq!(value["postfix_observation_recorded"], false);
        assert_eq!(value["message_id"], MID);
        assert_eq!(
            value["strongest_recorded_step"],
            "ocp_custody_received_by_next_hop"
        );
        let steps = value["steps"].as_array().unwrap();
        let names: Vec<&str> = steps.iter().map(|s| s["step"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "ocp_custody_given",
                "handed_to_postfix",
                "ocp_custody_received_by_next_hop"
            ]
        );
        assert!(steps.iter().all(|s| s["recorded"] == true));
        assert_eq!(steps[0]["records"][0]["joined_by"], "fingerprint");
        assert_eq!(steps[2]["first_observed_at_unix"], 150);
        // Refused record listed next to the stored one; unrelated items absent.
        assert_eq!(steps[2]["records"].as_array().unwrap().len(), 2);
        let text = value.to_string();
        for leak in ["alice@a.test", "bob@b.test", "cc33", "dd44", "ocp-state"] {
            assert!(!text.contains(leak), "spool-only trail leaks {leak}");
        }

        // No spool directory: not found, same as an unknown Message-ID.
        state.ocp_state_dir = root.join("absent");
        assert_eq!(
            status_of(
                evidence_by_message_id(State(state.clone()), query(MID), bearer(&token)).await
            ),
            StatusCode::NOT_FOUND
        );

        // The permission is still required.
        state.ocp_state_dir = dir.clone();
        let (state2, token2, auth_dir2) = state_with(&["station_status_read"], db);
        let mut state2 = state2;
        state2.ocp_state_dir = dir;
        assert_eq!(
            status_of(evidence_by_message_id(State(state2), query(MID), bearer(&token2)).await),
            StatusCode::FORBIDDEN
        );
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(auth_dir2);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn ocp_steps_follow_the_account_grant_and_binding() {
        let (root, db) = temp_db();
        let dir = spool_dir(&root);
        write_relay_fixture(&dir);
        // Per-account routes join on the queue id that `enqueue` recorded,
        // never on the Message-ID alone.
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[
                json!({"peer": "stationb", "name": "q1", "fp": FP_OUT, "status": 0,
                     "message_id": MID, "queue_id": "ABC123",
                     "enqueued_at_unix": 1_700_000_005, "ts": 150.25})
                .to_string(),
            ],
        );
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 0);
            insert_identity(&connection);
        }
        crate::submission::store_record(
            &db,
            &crate::submission::SubmissionRecord {
                queue_id: "ABC123".into(),
                account_id: "alice".into(),
                sasl_method: Some("PLAIN".into()),
            },
            1_700_000_004,
        )
        .unwrap();
        let grants = serde_json::json!([
            {"account_id": "alice", "permissions": ["sent_evidence_read"]},
            {"account_id": "carol", "permissions": ["sent_evidence_read"]}
        ]);
        let (mut state, token, auth_dir) = state_with_grants(&[], grants, db.clone());
        state.ocp_state_dir = dir.clone();
        let by_obs = |account: &str| {
            account_evidence_by_observation_id(
                State(state.clone()),
                ApiPath((account.to_string(), OBS.to_string())),
                bearer(&token),
            )
        };
        let by_mid = |account: &str| {
            account_evidence_by_message_id(
                State(state.clone()),
                ApiPath(account.to_string()),
                Query(MessageIdQuery {
                    message_id: Some(MID.into()),
                }),
                bearer(&token),
            )
        };
        let value = body(by_obs("alice").await.unwrap()).await;
        let steps = value["steps"].as_array().unwrap();
        let received = steps
            .iter()
            .find(|s| s["step"] == "ocp_custody_received_by_next_hop")
            .unwrap();
        assert_eq!(received["recorded"], true);
        assert_eq!(
            value["strongest_recorded_step"],
            "ocp_custody_received_by_next_hop"
        );

        // Granted account that did not submit it, and an ungranted account:
        // no trail and no OCP steps, by observation id or by Message-ID.
        assert_eq!(status_of(by_obs("carol").await), StatusCode::NOT_FOUND);
        assert_eq!(status_of(by_mid("carol").await), StatusCode::NOT_FOUND);
        assert_eq!(status_of(by_obs("dave").await), StatusCode::FORBIDDEN);
        assert_eq!(status_of(by_mid("dave").await), StatusCode::FORBIDDEN);

        let list = body(
            account_sent(
                State(state.clone()),
                ApiPath("alice".into()),
                Query(SentQuery { limit: None }),
                bearer(&token),
            )
            .await
            .unwrap(),
        )
        .await;
        assert_eq!(
            list["messages"][0]["strongest_recorded_step"],
            "ocp_custody_received_by_next_hop"
        );

        // Without a recorded observation for the Message-ID, the per-account
        // route has no spool fallback, even for the submitting account: a
        // spool record carries no account binding.
        Connection::open(&db)
            .unwrap()
            .execute("DELETE FROM observed_message_identities", [])
            .unwrap();
        assert_eq!(status_of(by_mid("alice").await), StatusCode::NOT_FOUND);
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(root);
    }

    /// Without a recorded identity (no recorder writes one now), the Sent
    /// list takes the Message-ID from the message's own OCP copy, says while
    /// it waits for the link, and then what the next hop answered.
    #[tokio::test]
    async fn account_sent_follows_a_message_from_waiting_to_custody() {
        use crate::ocp::mail_item::mail_item;
        let (root, db) = temp_db();
        let (spool, dir) = queue_spool();
        {
            let connection = Connection::open(&db).unwrap();
            full_schema(&connection);
            insert_job(&connection, 0);
        }
        {
            crate::submission::store_record(
                &db,
                &crate::submission::SubmissionRecord {
                    queue_id: "ABC123".into(),
                    account_id: "alice".into(),
                    sasl_method: Some("PLAIN".into()),
                },
                1_700_000_004,
            )
            .unwrap();
        }
        let grants = serde_json::json!([
            {"account_id": "alice", "permissions": ["sent_evidence_read"]},
            {"account_id": "carol", "permissions": ["sent_evidence_read"]}
        ]);
        let (mut state, token, auth_dir) = state_with_grants(&[], grants, db.clone());
        state.ocp_state_dir = dir.clone();
        let sent = |account: &str| {
            let (state, token, account) = (state.clone(), token.clone(), account.to_string());
            async move {
                let list = account_sent(
                    State(state),
                    ApiPath(account),
                    Query(SentQuery { limit: None }),
                    bearer(&token),
                )
                .await
                .unwrap();
                body(list).await["messages"].clone()
            }
        };

        // Gone from Postfix, in no queue and no log: nothing more is said.
        let row = sent("alice").await[0].clone();
        assert_eq!(row["message_id"], Value::Null);
        assert_eq!(row["waiting_for_link"], false);
        assert_eq!(row["next_hop_answer"], Value::Null);
        assert_eq!(row["submitted_at_unix"], 1_700_000_000);

        let out = spool.join("out/stationb");
        fs::create_dir_all(&out).unwrap();
        let item = mail_item(
            "alice@a.test",
            &["bob@b.test".into()],
            format!("Message-ID: {MID}\n\nhi\n").as_bytes(),
        );
        let name = "1700000005000-aa";
        fs::write(out.join(format!(".{name}.qid")), "ABC123\n").unwrap();
        fs::write(out.join(name), &item).unwrap();
        // The same queue id, queued far outside this message's window: a
        // reused id, so another message's.
        let reused = "1700090000000-bb";
        fs::write(out.join(format!(".{reused}.qid")), "ABC123\n").unwrap();
        fs::write(out.join(reused), b"x").unwrap();
        let row = sent("alice").await[0].clone();
        assert_eq!(row["message_id"], MID);
        assert_eq!(row["waiting_for_link"], true);
        assert_eq!(row["next_hop_answer"], Value::Null);
        assert!(sent("carol").await.as_array().unwrap().is_empty());

        // The next hop refused it once: it still waits.
        let record = |status: u8, ts: f64| {
            json!({"peer": "stationb", "name": name, "fp": FP_OUT, "status": status,
                   "message_id": MID, "queue_id": "ABC123",
                   "enqueued_at_unix": 1_700_000_005, "ts": ts})
            .to_string()
        };
        write_lines(&dir, "custody-received.jsonl", &[record(2, 150.0)]);
        let row = sent("alice").await[0].clone();
        assert_eq!(row["waiting_for_link"], true);
        assert_eq!(row["next_hop_answer"]["status"], 2);
        assert_ne!(
            row["strongest_recorded_step"],
            "ocp_custody_received_by_next_hop"
        );

        // Then it took custody, and the item left the queue. A later line
        // that isn't custody does not take that back.
        write_lines(
            &dir,
            "custody-received.jsonl",
            &[record(2, 150.0), record(0, 160.5), record(2, 170.0)],
        );
        fs::remove_file(out.join(name)).unwrap();
        fs::remove_file(out.join(format!(".{name}.qid"))).unwrap();
        let row = sent("alice").await[0].clone();
        assert_eq!(row["message_id"], MID);
        assert_eq!(row["waiting_for_link"], false);
        assert_eq!(
            row["strongest_recorded_step"],
            "ocp_custody_received_by_next_hop"
        );
        let answer = &row["next_hop_answer"];
        assert_eq!(answer["status"], 0);
        assert_eq!(answer["observed_at_unix"], 160);
        assert_eq!(answer["peer_authenticated"], false);
        assert_eq!(
            answer["text"],
            "custody accepted by a peer claiming stationb (not authenticated)"
        );

        // A queue that can't be read is unknown, never "not waiting".
        fs::remove_dir_all(spool.join("out")).unwrap();
        assert_eq!(sent("alice").await[0]["waiting_for_link"], Value::Null);
        for dir in [auth_dir, root, spool] {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Two copies that name different Message-IDs give none.
    #[test]
    fn disagreeing_copies_give_no_message_id() {
        assert_eq!(carried_message_id([].into_iter()), None);
        assert_eq!(
            carried_message_id(["<a@x>", "<a@x>"].into_iter()).as_deref(),
            Some("<a@x>")
        );
        assert_eq!(carried_message_id(["<a@x>", "<b@x>"].into_iter()), None);
    }

    // ------------------------------------------------ OCP outbound queue (#133)

    /// A spool root with `state/` and `out/`; returns (root, state dir).
    fn queue_spool() -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("oceanmail-queue-{}", Uuid::new_v4()));
        let state = root.join("state");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(root.join("out")).unwrap();
        (root, state)
    }

    fn put(path: &Path, bytes: usize, mtime_unix: u64) {
        fs::write(path, vec![b'x'; bytes]).unwrap();
        let at = std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime_unix);
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn known(items: u64, bytes: u64, oldest: Option<i64>) -> QueueCount {
        QueueCount::Known {
            items,
            bytes,
            oldest_mtime_unix: oldest,
        }
    }

    #[test]
    fn outbound_queue_counts_items_and_bytes_per_peer_without_temp_files() {
        let (root, state) = queue_spool();
        let out = root.join("out");
        for peer in ["stationb", "stationc", "Bad_Name", "-dash"] {
            fs::create_dir(out.join(peer)).unwrap();
        }
        put(&out.join("stationb/1700000000000-aaaa"), 100, 1_700_000_000);
        put(&out.join("stationb/1700000100000-bbbb"), 250, 1_700_000_100);
        // enqueue's temp file (and any other dot file) is not queued.
        put(
            &out.join("stationb/.1700000200000-cccc.tmp"),
            999,
            1_600_000_000,
        );
        put(&out.join("stationb/.hidden"), 7, 1_600_000_000);
        // A subdirectory is not an item.
        fs::create_dir(out.join("stationb/sub")).unwrap();
        put(&out.join("stationb/sub/x"), 5, 1_600_000_000);
        // Directories the link ignores, and a stray file in out/.
        put(&out.join("Bad_Name/item"), 11, 1_600_000_000);
        put(&out.join("-dash/item"), 11, 1_600_000_000);
        put(&out.join("loose-file"), 11, 1_600_000_000);
        #[cfg(unix)]
        {
            // A symlink is not an item, even to a regular file.
            std::os::unix::fs::symlink(
                out.join("stationb/1700000000000-aaaa"),
                out.join("stationb/link"),
            )
            .unwrap();
        }

        let scan = scan_outbound_queue(&state);
        assert_eq!(
            scan,
            OutboundQueueScan::Known(vec![
                PeerQueue {
                    peer: "stationb".into(),
                    count: known(2, 350, Some(1_700_000_000)),
                },
                PeerQueue {
                    peer: "stationc".into(),
                    count: known(0, 0, None),
                },
            ])
        );
        assert_eq!(scan.total(), known(2, 350, Some(1_700_000_000)));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn outbound_queue_without_out_dir_is_unknown_not_zero() {
        let (root, state) = queue_spool();
        fs::remove_dir(root.join("out")).unwrap();
        let scan = scan_outbound_queue(&state);
        assert_eq!(scan, OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE));
        assert_eq!(scan.total(), QueueCount::Unknown(QUEUE_OUT_UNREADABLE));
        // out/ as a plain file is unreadable as a directory too.
        fs::write(root.join("out"), b"").unwrap();
        assert_eq!(
            scan_outbound_queue(&state),
            OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE)
        );
        // A state dir with no parent has no spool root.
        assert_eq!(
            scan_outbound_queue(Path::new("/")),
            OutboundQueueScan::Unknown(QUEUE_OUT_UNREADABLE)
        );
        let _ = fs::remove_dir_all(root);
    }

    /// One unreadable peer is unknown on its own, and makes the total
    /// unknown: a partial sum would read as a smaller queue.
    #[test]
    fn one_unknown_peer_makes_the_total_unknown() {
        let scan = OutboundQueueScan::Known(vec![
            PeerQueue {
                peer: "stationb".into(),
                count: known(3, 30, Some(10)),
            },
            PeerQueue {
                peer: "stationc".into(),
                count: QueueCount::Unknown(QUEUE_PEER_UNREADABLE),
            },
        ]);
        assert_eq!(scan.total(), QueueCount::Unknown(QUEUE_PEER_UNREADABLE));
        let peers = scan.peers_json(100);
        assert_eq!(peers[0]["item_count"], 3);
        assert_eq!(peers[1]["state"], "unknown");
        assert!(peers[1]["item_count"].is_null());
        assert!(peers[1]["total_bytes"].is_null());
    }

    /// The same through the filesystem, where permissions bite (not as root).
    #[cfg(unix)]
    #[test]
    fn unreadable_peer_directory_is_unknown() {
        use std::os::unix::fs::PermissionsExt;
        let (root, state) = queue_spool();
        let dir = root.join("out").join("stationc");
        fs::create_dir(&dir).unwrap();
        put(&dir.join("item"), 10, 1_700_000_000);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let readable_anyway = fs::read_dir(&dir).is_ok();
        let scan = scan_outbound_queue(&state);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        if !readable_anyway {
            assert_eq!(
                scan,
                OutboundQueueScan::Known(vec![PeerQueue {
                    peer: "stationc".into(),
                    count: QueueCount::Unknown(QUEUE_PEER_UNREADABLE),
                }])
            );
            assert_eq!(scan.total(), QueueCount::Unknown(QUEUE_PEER_UNREADABLE));
        }
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn outbound_queue_routes_check_permission_before_reading() {
        let (root, state_dir) = queue_spool();
        let missing = PathBuf::from("/nonexistent/oceanmail/station.db");
        let (mut state, token, auth_dir) = state_with(&["station_status_read"], missing.clone());
        state.ocp_state_dir = state_dir.clone();
        assert_eq!(
            status_of(outbound_queue(State(state.clone()), HeaderMap::new()).await),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status_of(outbound_queue_summary(State(state.clone()), HeaderMap::new()).await),
            StatusCode::UNAUTHORIZED
        );
        let (mut other, other_token, other_dir) = state_with(&["outbound_evidence_read"], missing);
        other.ocp_state_dir = state_dir;
        assert_eq!(
            status_of(outbound_queue(State(other.clone()), bearer(&other_token)).await),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(outbound_queue_summary(State(other), bearer(&other_token)).await),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_of(outbound_queue(State(state), bearer(&token)).await),
            StatusCode::OK
        );
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(other_dir);
        let _ = fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn outbound_queue_routes_report_queued_counts_and_unknown() {
        let (root, state_dir) = queue_spool();
        let out = root.join("out");
        fs::create_dir(out.join("stationb")).unwrap();
        fs::create_dir(out.join("stationc")).unwrap();
        put(&out.join("stationb/a"), 40, 1_700_000_050);
        put(&out.join("stationc/b"), 60, 1_700_000_000);
        put(&out.join("stationc/.b.tmp"), 1000, 1_000);
        let (db_root, db) = temp_db();
        let (mut state, token, auth_dir) = state_with(&["station_status_read"], db);
        state.ocp_state_dir = state_dir.clone();

        let value = body(
            outbound_queue(State(state.clone()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["state"], "known");
        assert_eq!(value["evidence_level"], "queued");
        assert_eq!(value["source"], "ocp-spool:out");
        assert!(value["note"].as_str().unwrap().contains("queued, not sent"));
        let peers = value["peers"].as_array().unwrap();
        assert_eq!(peers.len(), 2);
        assert_eq!(
            (
                &peers[0]["peer"],
                &peers[0]["item_count"],
                &peers[0]["total_bytes"]
            ),
            (&json!("stationb"), &json!(1), &json!(40))
        );
        assert_eq!(
            (
                &peers[1]["peer"],
                &peers[1]["item_count"],
                &peers[1]["total_bytes"]
            ),
            (&json!("stationc"), &json!(1), &json!(60))
        );
        assert_eq!(peers[1]["oldest_item_queued_at_unix"], 1_700_000_000);

        let summary = body(
            outbound_queue_summary(State(state.clone()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(summary["state"], "known");
        assert_eq!(summary["evidence_level"], "queued");
        assert_eq!(summary["item_count"], 2);
        assert_eq!(summary["total_bytes"], 100);
        assert_eq!(summary["oldest_item_queued_at_unix"], 1_700_000_000);
        let age = summary["oldest_item_age_seconds"].as_i64().unwrap();
        assert!(age >= crate::now_unix() - 1_700_000_000 - 5);
        // The summary names no peer and no item.
        let whole = summary.to_string();
        let root_text = root.display().to_string();
        for leak in ["stationb", "stationc", "\"a\"", root_text.as_str()] {
            assert!(!whole.contains(leak), "summary leaks {leak}");
        }

        // An empty queue is a known zero with no oldest item.
        fs::remove_file(out.join("stationb/a")).unwrap();
        fs::remove_file(out.join("stationc/b")).unwrap();
        let summary = body(
            outbound_queue_summary(State(state.clone()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(
            (
                &summary["state"],
                &summary["item_count"],
                &summary["total_bytes"]
            ),
            (&json!("known"), &json!(0), &json!(0))
        );
        assert!(summary["oldest_item_age_seconds"].is_null());

        // Spool unreadable: unknown with null counts on both routes, never 0.
        fs::remove_dir_all(&out).unwrap();
        let value = body(
            outbound_queue(State(state.clone()), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["state"], "unknown");
        assert_eq!(value["reason"], QUEUE_OUT_UNREADABLE);
        assert!(value["peers"].is_null());
        let summary = body(
            outbound_queue_summary(State(state), bearer(&token))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(summary["state"], "unknown");
        for field in [
            "item_count",
            "total_bytes",
            "oldest_item_queued_at_unix",
            "oldest_item_age_seconds",
        ] {
            assert!(summary[field].is_null(), "{field} must be null");
        }
        let _ = fs::remove_dir_all(auth_dir);
        let _ = fs::remove_dir_all(db_root);
        let _ = fs::remove_dir_all(root);
    }
}
