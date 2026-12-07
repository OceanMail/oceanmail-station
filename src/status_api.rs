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
//! - Steps with no recorder at all (`sent_over_link`, `read_by_recipient`)
//!   are always empty and say so.

use crate::auth::{private_response, AccountPermission, AuthError, LabAuth, StationPermission};
use crate::radio_observer::SharedRadioObservation;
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
use std::path::PathBuf;

pub const DEFAULT_ATTEMPT_LIMIT: usize = 50;
pub const MAX_ATTEMPT_LIMIT: usize = 500;
const MAX_ID_LEN: usize = 512;

#[derive(Clone)]
pub struct StatusApiState {
    pub db_path: PathBuf,
    pub auth: LabAuth,
    pub radio: SharedRadioObservation,
}

pub fn build_status_router(state: StatusApiState) -> Router {
    Router::new()
        .route("/api/v1/link", get(link_summary))
        .route("/api/v1/link/attempts", get(link_attempts))
        .route("/api/v1/messages/evidence", get(evidence_by_message_id))
        .route(
            "/api/v1/messages/{observation_id}/evidence",
            get(evidence_by_observation_id),
        )
        .route("/api/v1/accounts/{account_id}/sent", get(account_sent))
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

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct AttemptEvent {
    pub event_id: i64,
    pub observed_at_unix: i64,
    pub event_type: String,
    pub evidence_source: Option<String>,
    pub metric_name: Option<String>,
    pub metric_value: Option<i64>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct TransportAttempt {
    pub attempt_id: String,
    pub remote_system: String,
    pub adapter: String,
    pub started_at_unix: i64,
    pub finished_at_unix: Option<i64>,
    pub process_exit_code: Option<i64>,
    /// `no_finish_recorded` | `process_exit_success` | `process_exit_failure`.
    /// `no_finish_recorded` is not "connected": a crashed caller never records
    /// a finish. Process success is not remote receipt.
    pub recorded_state: String,
    pub mapped_jobs_queued_at_start: i64,
    pub events: Vec<AttemptEvent>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct RemoteSystemLink {
    pub remote_system: String,
    pub attempts_recorded: i64,
    pub attempts_without_finish: i64,
    pub last_started_at_unix: i64,
    pub last_finished_at_unix: Option<i64>,
    pub last_process_success_at_unix: Option<i64>,
    pub last_process_failure_at_unix: Option<i64>,
    pub last_progress_at_unix: Option<i64>,
}

#[derive(Debug, Serialize)]
pub struct LinkSummary {
    pub source: &'static str,
    pub observed_at_unix: i64,
    pub transport_recorder_present: bool,
    pub remote_systems: Vec<RemoteSystemLink>,
    pub radio: Value,
    pub not_available: Vec<&'static str>,
    pub note: &'static str,
}

const LINK_NOTE: &str = "Transport attempts are Taylor UUCP caller (uucico) process records. \
Process success is not remote receipt; an attempt without a recorded finish is not proof of a live link.";

const LINK_GAPS: &[&str] = &[
    "mercury_modem_state: HERMES owns the Mercury control port; Station has no read path yet",
    "per_message_rf_transmission: no recorder proves a given message crossed the link",
    "grid_peer_state: GRID/CONTROL peer observations are not implemented",
];

pub fn load_link_systems(connection: &Connection) -> Result<Vec<RemoteSystemLink>, StatusError> {
    if !table_present(connection, "observed_uucp_transport_attempts")? {
        return Ok(Vec::new());
    }
    let events = table_present(connection, "observed_uucp_transport_attempt_events")?;
    let progress = if events {
        "(SELECT MAX(e.observed_at_unix) FROM observed_uucp_transport_attempt_events e\n\
           JOIN observed_uucp_transport_attempts a2 ON a2.attempt_id = e.attempt_id\n\
          WHERE a2.remote_system = a.remote_system\n\
            AND e.event_type = 'transport_progress_observed')"
    } else {
        "NULL"
    };
    let sql = format!(
        "SELECT a.remote_system, COUNT(*),\n\
                SUM(CASE WHEN a.finished_at_unix IS NULL THEN 1 ELSE 0 END),\n\
                MAX(a.started_at_unix), MAX(a.finished_at_unix),\n\
                MAX(CASE WHEN a.process_outcome = 'process_exit_success' THEN a.finished_at_unix END),\n\
                MAX(CASE WHEN a.process_outcome = 'process_exit_failure' THEN a.finished_at_unix END),\n\
                {progress}\n\
         FROM observed_uucp_transport_attempts a\n\
         GROUP BY a.remote_system ORDER BY a.remote_system"
    );
    let mut statement = db(connection.prepare(&sql))?;
    let rows = db(statement.query_map([], |row| {
        Ok(RemoteSystemLink {
            remote_system: row.get(0)?,
            attempts_recorded: row.get(1)?,
            attempts_without_finish: row.get(2)?,
            last_started_at_unix: row.get(3)?,
            last_finished_at_unix: row.get(4)?,
            last_process_success_at_unix: row.get(5)?,
            last_process_failure_at_unix: row.get(6)?,
            last_progress_at_unix: row.get(7)?,
        })
    }))?;
    db(rows.collect())
}

fn recorded_state(outcome: Option<&str>) -> String {
    match outcome {
        None => "no_finish_recorded",
        Some("process_exit_success") => "process_exit_success",
        // Anything else recorded as an outcome is a failure or unknown; never success.
        Some(_) => "process_exit_failure",
    }
    .to_string()
}

pub fn load_attempts(
    connection: &Connection,
    remote_system: Option<&str>,
    limit: usize,
) -> Result<Vec<TransportAttempt>, StatusError> {
    if !table_present(connection, "observed_uucp_transport_attempts")? {
        return Ok(Vec::new());
    }
    let jobs = table_present(connection, "observed_uucp_attempt_jobs")?;
    let job_count = if jobs {
        "(SELECT COUNT(*) FROM observed_uucp_attempt_jobs j WHERE j.attempt_id = a.attempt_id)"
    } else {
        "0"
    };
    let sql = format!(
        "SELECT a.attempt_id, a.remote_system, a.adapter, a.started_at_unix,\n\
                a.finished_at_unix, a.process_exit_code, a.process_outcome, {job_count}\n\
         FROM observed_uucp_transport_attempts a\n\
         WHERE (?1 IS NULL OR a.remote_system = ?1)\n\
         ORDER BY a.started_at_unix DESC, a.attempt_id DESC LIMIT ?2"
    );
    let mut statement = db(connection.prepare(&sql))?;
    let rows = db(
        statement.query_map(params![remote_system, limit as i64], |row| {
            let outcome: Option<String> = row.get(6)?;
            Ok(TransportAttempt {
                attempt_id: row.get(0)?,
                remote_system: row.get(1)?,
                adapter: row.get(2)?,
                started_at_unix: row.get(3)?,
                finished_at_unix: row.get(4)?,
                process_exit_code: row.get(5)?,
                recorded_state: recorded_state(outcome.as_deref()),
                mapped_jobs_queued_at_start: row.get(7)?,
                events: Vec::new(),
            })
        }),
    )?;
    let mut attempts: Vec<TransportAttempt> = db(rows.collect())?;
    if table_present(connection, "observed_uucp_transport_attempt_events")? {
        let mut statement = db(connection.prepare(
            "SELECT event_id, observed_at_unix, event_type, evidence_source,\n\
                    metric_name, metric_value, detail\n\
             FROM observed_uucp_transport_attempt_events\n\
             WHERE attempt_id = ?1 ORDER BY event_id",
        ))?;
        for attempt in &mut attempts {
            let rows = db(statement.query_map(params![attempt.attempt_id], |row| {
                Ok(AttemptEvent {
                    event_id: row.get(0)?,
                    observed_at_unix: row.get(1)?,
                    event_type: row.get(2)?,
                    evidence_source: row.get(3)?,
                    metric_name: row.get(4)?,
                    metric_value: row.get(5)?,
                    detail: row.get(6)?,
                })
            }))?;
            attempt.events = db(rows.collect())?;
        }
    }
    Ok(attempts)
}

async fn link_summary(
    State(state): State<StatusApiState>,
    headers: HeaderMap,
) -> Result<Response, StatusError> {
    authorize(&state, &headers, StationPermission::StationStatusRead)?;
    let db_path = state.db_path.clone();
    let (present, systems) = blocking(move || {
        let connection = open(&db_path)?;
        let present = table_present(&connection, "observed_uucp_transport_attempts")?;
        Ok((present, load_link_systems(&connection)?))
    })
    .await?;
    let now = crate::now_unix();
    let radio = state.radio.read().await.clone();
    let mut radio = serde_json::to_value(&radio).map_err(|_| StatusError::Unavailable)?;
    let age = radio["last_snapshot"]["observed_at_unix"]
        .as_i64()
        .map(|at| now.saturating_sub(at));
    radio["last_snapshot_age_seconds"] = json!(age);
    Ok(private_response(
        LinkSummary {
            source: "station-sqlite-transport-evidence",
            observed_at_unix: now,
            transport_recorder_present: present,
            remote_systems: systems,
            radio,
            not_available: LINK_GAPS.to_vec(),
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
    let db_path = state.db_path.clone();
    let attempts = blocking(move || {
        let connection = open(&db_path)?;
        load_attempts(&connection, query.remote_system.as_deref(), limit)
    })
    .await?;
    Ok(private_response(
        json!({
            "source": "station-sqlite-transport-evidence",
            "limit": limit,
            "attempts": attempts,
            "note": LINK_NOTE,
        }),
        StatusCode::OK,
    ))
}

// ---------------------------------------------------------------- evidence

/// The fixed step order. Order is presentation only: it never fills a step.
pub const TRAIL_STEPS: &[&str] = &[
    "accepted_into_station_postfix",
    "left_postfix_queue",
    "uucp_job_created",
    "queued_at_transport_attempt_start",
    "sent_over_link",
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
    /// The recorder's table exists in this Station's state database.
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
receipt; far-side mailbox receipt is not human reading.";

struct StepSpec {
    step: &'static str,
    table: Option<&'static str>,
    proves: &'static str,
    does_not_prove: &'static str,
}

const SPECS: &[StepSpec] = &[
    StepSpec {
        step: "accepted_into_station_postfix",
        table: Some("observed_outbound_jobs"),
        proves: "The Station queue observer saw this job in the local Postfix queue.",
        does_not_prove: "Any transmission, transfer or delivery.",
    },
    StepSpec {
        step: "left_postfix_queue",
        table: Some("observed_outbound_events"),
        proves: "The job disappeared from the local Postfix queue between two observations.",
        does_not_prove: "Why it left: not handoff, transmission, delivery or success.",
    },
    StepSpec {
        step: "uucp_job_created",
        table: Some("observed_uucp_jobs"),
        proves: "An exact Taylor UUCP job was queued for this message and remote system.",
        does_not_prove: "Any transfer over the link.",
    },
    StepSpec {
        step: "queued_at_transport_attempt_start",
        table: Some("observed_uucp_attempt_jobs"),
        proves: "The mapped UUCP job was queued when a system-level uucico attempt began.",
        does_not_prove:
            "That this job was transmitted in that attempt; attempt process success is not receipt.",
    },
    StepSpec {
        step: "sent_over_link",
        table: None,
        proves: "Nothing: Station has no per-message transmission recorder.",
        does_not_prove: "Always empty until a per-message link recorder exists.",
    },
    StepSpec {
        step: "remote_mailbox_receipt_observed",
        table: Some("observed_remote_receipts"),
        proves: "The exact message was observed in the far-side mailbox (laboratory recorder).",
        does_not_prove: "That a person read it.",
    },
    StepSpec {
        step: "returned_remote_receipt_observed",
        table: Some("observed_returned_receipts"),
        proves:
            "A returned receipt arrived, validated structurally and correlated to this message.",
        does_not_prove:
            "Production cryptographic peer authentication (see trust_state) or human reading.",
    },
    StepSpec {
        step: "read_by_recipient",
        table: None,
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
        "uucp_job_created" => rows_as_json(
            connection,
            "SELECT observed_at_unix, remote_system, uucp_job_id, queued_bytes\n\
             FROM observed_uucp_jobs WHERE observation_id = ?1\n\
             ORDER BY observed_at_unix, remote_system, uucp_job_id",
            observation_id,
            &[
                "observed_at_unix",
                "remote_system",
                "uucp_job_id",
                "queued_bytes",
            ],
        )?,
        "queued_at_transport_attempt_start" => rows_as_json(
            connection,
            "SELECT a.started_at_unix, j.attempt_id, j.remote_system, j.uucp_job_id,\n\
                    j.relationship, a.finished_at_unix, a.process_outcome\n\
             FROM observed_uucp_attempt_jobs j\n\
             JOIN observed_uucp_transport_attempts a ON a.attempt_id = j.attempt_id\n\
             WHERE j.observation_id = ?1 ORDER BY a.started_at_unix, j.attempt_id",
            observation_id,
            &[
                "observed_at_unix",
                "attempt_id",
                "remote_system",
                "uucp_job_id",
                "relationship",
                "attempt_finished_at_unix",
                "attempt_process_outcome",
            ],
        )?,
        "remote_mailbox_receipt_observed" => rows_as_json(
            connection,
            "SELECT observed_at_unix, remote_system, uucp_job_id, receipt_kind, evidence_source\n\
             FROM observed_remote_receipts WHERE observation_id = ?1\n\
             ORDER BY observed_at_unix, remote_system",
            observation_id,
            &[
                "observed_at_unix",
                "remote_system",
                "uucp_job_id",
                "receipt_kind",
                "evidence_source",
            ],
        )?,
        "returned_remote_receipt_observed" => rows_as_json(
            connection,
            "SELECT observed_at_unix, remote_system, uucp_job_id, receipt_kind,\n\
                    evidence_source, trust_state\n\
             FROM observed_returned_receipts WHERE observation_id = ?1\n\
             ORDER BY observed_at_unix, remote_system",
            observation_id,
            &[
                "observed_at_unix",
                "remote_system",
                "uucp_job_id",
                "receipt_kind",
                "evidence_source",
                "trust_state",
            ],
        )?,
        _ => Vec::new(),
    })
}

/// `None` when the observation is unknown.
pub fn load_evidence_trail(
    connection: &Connection,
    observation_id: &str,
) -> Result<Option<EvidenceTrail>, StatusError> {
    if !table_present(connection, "observed_outbound_jobs")? {
        return Ok(None);
    }
    let job: Option<(String, i64, String, String, i64)> = db(connection
        .query_row(
            "SELECT queue_id, first_seen_at_unix, sender, recipients_json, present_in_postfix\n\
             FROM observed_outbound_jobs WHERE observation_id = ?1",
            params![observation_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional())?;
    let Some((queue_id, first_seen, sender, recipients_json, present)) = job else {
        return Ok(None);
    };
    let message_id = if table_present(connection, "observed_message_identities")? {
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

    let mut steps = Vec::with_capacity(SPECS.len());
    for spec in SPECS {
        let table_present_now = match spec.table {
            Some(table) => table_present(connection, table)?,
            None => false,
        };
        // Join-based steps need their partner tables too.
        let partners_present = match spec.step {
            "queued_at_transport_attempt_start" => {
                table_present(connection, "observed_uucp_transport_attempts")?
            }
            _ => true,
        };
        let mut records = if table_present_now && partners_present {
            step_records(connection, spec.step, observation_id, first_seen)?
        } else {
            Vec::new()
        };
        // left_postfix_queue: a 'reappeared' row alone is not a departure.
        let recorded = match spec.step {
            "left_postfix_queue" => records
                .iter()
                .any(|r| r["event_type"] == "left_postfix_queue"),
            _ => !records.is_empty(),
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
            recorder_exists: spec.table.is_some(),
            recorder_table_present: table_present_now,
            proves: spec.proves,
            does_not_prove: spec.does_not_prove,
            records,
        });
    }
    let strongest = steps.iter().rev().find(|s| s.recorded).map(|s| s.step);
    let recipients: Value =
        serde_json::from_str(&recipients_json).map_err(|_| StatusError::Unavailable)?;
    Ok(Some(EvidenceTrail {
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
    }))
}

fn valid_lookup_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_ID_LEN && !value.chars().any(char::is_control)
}

async fn trail_response(
    state: StatusApiState,
    observation_id: String,
) -> Result<Response, StatusError> {
    let db_path = state.db_path.clone();
    let trail = blocking(move || {
        let connection = open(&db_path)?;
        load_evidence_trail(&connection, &observation_id)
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
    trail_response(state, observation_id).await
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
) -> Result<Option<Value>, StatusError> {
    let binding = db(crate::submission::submission_binding(
        connection,
        observation_id,
    ))?;
    let Some(binding) = binding.filter(|b| b.account_id == account_id) else {
        return Ok(None);
    };
    let Some(trail) = load_evidence_trail(connection, observation_id)? else {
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
    let trail = blocking(move || {
        let connection = open(&db_path)?;
        account_trail(&connection, &account_id, &observation_id)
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
    let body = blocking(move || {
        let connection = open(&db_path)?;
        let ids = db(crate::submission::observations_for_account(
            &connection,
            &account_id,
            limit,
        ))?;
        let mut messages = Vec::with_capacity(ids.len());
        for observation_id in ids {
            if let Some(trail) = load_evidence_trail(&connection, &observation_id)? {
                messages.push(json!({
                    "observation_id": trail.observation_id,
                    "message_id": trail.message_id,
                    "strongest_recorded_step": trail.strongest_recorded_step,
                    "currently_present_in_postfix": trail.currently_present_in_postfix,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio_observer::RadioObservation;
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

    /// Mirrors the recorder schemas (lib.rs and src/bin/*-evidence.rs).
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
                 CREATE TABLE observed_uucp_jobs (remote_system TEXT, uucp_job_id TEXT,\n\
                   observation_id TEXT, postfix_queue_id TEXT, uucp_command TEXT,\n\
                   queued_bytes INTEGER, observed_at_unix INTEGER);\n\
                 CREATE TABLE observed_uucp_transport_attempts (attempt_id TEXT PRIMARY KEY,\n\
                   remote_system TEXT, adapter TEXT, started_at_unix INTEGER,\n\
                   finished_at_unix INTEGER, process_exit_code INTEGER, process_outcome TEXT);\n\
                 CREATE TABLE observed_uucp_attempt_jobs (attempt_id TEXT, remote_system TEXT,\n\
                   uucp_job_id TEXT, observation_id TEXT, relationship TEXT);\n\
                 CREATE TABLE observed_uucp_transport_attempt_events (event_id INTEGER PRIMARY KEY\n\
                   AUTOINCREMENT, attempt_id TEXT, observed_at_unix INTEGER, event_type TEXT,\n\
                   evidence_source TEXT, metric_name TEXT, metric_value INTEGER, detail TEXT);\n\
                 CREATE TABLE observed_remote_receipts (observation_id TEXT, postfix_queue_id TEXT,\n\
                   remote_system TEXT, uucp_job_id TEXT, message_id TEXT, receipt_kind TEXT,\n\
                   evidence_source TEXT, observed_at_unix INTEGER);\n\
                 CREATE TABLE observed_message_identities (message_id TEXT PRIMARY KEY,\n\
                   observation_id TEXT UNIQUE, postfix_queue_id TEXT, observed_at_unix INTEGER);\n\
                 CREATE TABLE observed_returned_receipts (message_id TEXT, observation_id TEXT,\n\
                   postfix_queue_id TEXT, remote_system TEXT, uucp_job_id TEXT, receipt_kind TEXT,\n\
                   evidence_source TEXT, trust_state TEXT, artifact_json TEXT,\n\
                   observed_at_unix INTEGER);",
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
        for s in &trail.steps[1..] {
            assert!(!s.recorded, "{} must be empty", s.step);
            assert!(s.records.is_empty());
            assert_eq!(s.first_observed_at_unix, None);
        }
        assert!(trail.currently_present_in_postfix);
        let _ = fs::remove_dir_all(root);
    }

    /// The core rule: a later recorded step never fills an earlier empty one.
    #[test]
    fn later_evidence_never_fills_earlier_empty_steps() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 1);
        connection
            .execute(
                "INSERT INTO observed_returned_receipts VALUES ('<m@a.test>', ?1, 'ABC123', 'stationb',\n\
                 'J1', 'mailbox_message_present', 'lab', 'lab_peer_transport_unverified', '{}', 300)",
                params![OBS],
            )
            .unwrap();
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert_eq!(
            trail.strongest_recorded_step,
            Some("returned_remote_receipt_observed")
        );
        for name in [
            "left_postfix_queue",
            "uucp_job_created",
            "queued_at_transport_attempt_start",
            "sent_over_link",
            "remote_mailbox_receipt_observed",
            "read_by_recipient",
        ] {
            assert!(!step(&trail, name).recorded, "{name} was inferred");
        }
        let returned = step(&trail, "returned_remote_receipt_observed");
        assert_eq!(
            returned.records[0]["trust_state"],
            "lab_peer_transport_unverified"
        );
        assert_eq!(returned.first_observed_at_unix, Some(300));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn steps_without_recorders_are_always_empty() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        insert_job(&connection, 0);
        connection
            .execute_batch(&format!(
                "INSERT INTO observed_outbound_events(observation_id, observed_at_unix, event_type)\n\
                   VALUES ('{OBS}', 120, 'left_postfix_queue');\n\
                 INSERT INTO observed_uucp_jobs VALUES ('stationb', 'J1', '{OBS}', 'ABC123', 'rmail', 900, 115);\n\
                 INSERT INTO observed_uucp_transport_attempts VALUES ('A1', 'stationb', 'hermes', 130, 200, 0, 'process_exit_success');\n\
                 INSERT INTO observed_uucp_attempt_jobs VALUES ('A1', 'stationb', 'J1', '{OBS}', 'queued_at_attempt_start');\n\
                 INSERT INTO observed_remote_receipts VALUES ('{OBS}', 'ABC123', 'stationb', 'J1', '<m@a.test>', 'mailbox_message_present', 'lab', 210);"
            ))
            .unwrap();
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        for name in ["sent_over_link", "read_by_recipient"] {
            let s = step(&trail, name);
            assert!(!s.recorded && !s.recorder_exists && s.records.is_empty());
        }
        assert!(step(&trail, "left_postfix_queue").recorded);
        assert_eq!(
            step(&trail, "left_postfix_queue").first_observed_at_unix,
            Some(120)
        );
        assert!(step(&trail, "uucp_job_created").recorded);
        let attempt = step(&trail, "queued_at_transport_attempt_start");
        assert!(attempt.recorded);
        assert_eq!(
            attempt.records[0]["attempt_process_outcome"],
            "process_exit_success"
        );
        assert!(step(&trail, "remote_mailbox_receipt_observed").recorded);
        assert!(!step(&trail, "returned_remote_receipt_observed").recorded);
        assert_eq!(
            trail.strongest_recorded_step,
            Some("remote_mailbox_receipt_observed")
        );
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
    fn postfix_only_database_reports_absent_recorders() {
        let (root, db) = temp_db();
        crate::initialize_station(&db, "status-test").unwrap();
        let connection = Connection::open(&db).unwrap();
        insert_job(&connection, 1);
        let trail = load_evidence_trail(&connection, OBS).unwrap().unwrap();
        assert!(!step(&trail, "uucp_job_created").recorder_table_present);
        assert!(step(&trail, "uucp_job_created").recorder_exists);
        assert!(load_attempts(&connection, None, 10).unwrap().is_empty());
        assert!(load_link_systems(&connection).unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn link_summary_and_attempt_states() {
        let (root, db) = temp_db();
        let connection = Connection::open(&db).unwrap();
        full_schema(&connection);
        connection
            .execute_batch(
                "INSERT INTO observed_uucp_transport_attempts VALUES ('A1','stationb','hermes',100,150,0,'process_exit_success');\n\
                 INSERT INTO observed_uucp_transport_attempts VALUES ('A2','stationb','hermes',200,260,1,'process_exit_failure');\n\
                 INSERT INTO observed_uucp_transport_attempts VALUES ('A3','stationb','hermes',300,NULL,NULL,NULL);\n\
                 INSERT INTO observed_uucp_transport_attempts VALUES ('A4','stationc','hermes',50,NULL,NULL,'weird');\n\
                 INSERT INTO observed_uucp_transport_attempt_events(attempt_id, observed_at_unix, event_type, metric_name, metric_value)\n\
                   VALUES ('A1', 120, 'transport_progress_observed', 'bytes', 512);",
            )
            .unwrap();
        let systems = load_link_systems(&connection).unwrap();
        assert_eq!(systems.len(), 2);
        let b = &systems[0];
        assert_eq!(b.remote_system, "stationb");
        assert_eq!(b.attempts_recorded, 3);
        assert_eq!(b.attempts_without_finish, 1);
        assert_eq!(b.last_started_at_unix, 300);
        assert_eq!(b.last_process_success_at_unix, Some(150));
        assert_eq!(b.last_process_failure_at_unix, Some(260));
        assert_eq!(b.last_progress_at_unix, Some(120));
        assert_eq!(systems[1].last_progress_at_unix, None);

        let attempts = load_attempts(&connection, None, 10).unwrap();
        assert_eq!(
            attempts
                .iter()
                .map(|a| a.attempt_id.as_str())
                .collect::<Vec<_>>(),
            ["A3", "A2", "A1", "A4"]
        );
        assert_eq!(attempts[0].recorded_state, "no_finish_recorded");
        assert_eq!(attempts[1].recorded_state, "process_exit_failure");
        assert_eq!(attempts[2].recorded_state, "process_exit_success");
        assert_eq!(attempts[2].events.len(), 1);
        assert_eq!(
            attempts[3].recorded_state, "process_exit_failure",
            "unknown outcome is never success"
        );
        assert_eq!(
            load_attempts(&connection, Some("stationc"), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(load_attempts(&connection, None, 2).unwrap().len(), 2);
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
                auth,
                radio: Arc::new(RwLock::new(RadioObservation::not_configured())),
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
        assert_eq!(value["transport_recorder_present"], true);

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
}
