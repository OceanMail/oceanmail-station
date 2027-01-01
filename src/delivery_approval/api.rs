//! Approve-before-transit API (#170, ADR-016 sections 4-5, #118).
//!
//! A user's own device lists the account's items, approves or rejects them,
//! reads an item's evidence trail, and reads and sets the account's
//! auto-approve rules. Routes, request and response JSON are documented in
//! `docs/DELIVERY_APPROVAL_API.md`.
//!
//! Authorization: every route authenticates, then requires an account grant
//! for `{account_id}` before any lookup: `retrieval_plan_read` for reads,
//! `retrieval_plan_write` for writes. A grant exists only after the device
//! presented that account's mail credential (ADR-013 section 4,
//! `account_grants.rs`). Station permissions (`station_status_read`,
//! `station_admin`) and roles (Captain, Admin) confer nothing here.
//!
//! Items are keyed by (account, fingerprint) in the store, so another
//! account's item is looked up under this account and is a plain
//! `not_found`, the same answer as an unknown fingerprint: a response never
//! shows that an item exists for someone else.
//!
//! Every decision goes through [`super::store`], one SQLite transaction per
//! call: a refused transition (409) writes nothing. Approvals and rejections
//! record the caller ([`crate::auth::RequestContext::actor`]) in the
//! evidence trail; a rule change records the caller on every item it newly
//! approves.

use super::store::{self, fingerprint_hex, parse_fingerprint, ApprovalError, EvidenceEntry};
use super::{AutoApproveRules, ItemRecord, ItemState, Notice, SizeLimits, WaitReason};
use crate::account_grants::AccountId;
use crate::auth::{private_response, AccountPermission, AuthError, LabAuth, RequestContext};
use axum::{
    body::Bytes,
    extract::{Path as ApiPath, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// Serializes every approval this API makes in this process: a user
/// approval (the "only a pending notice" check plus [`store::user_approve`])
/// and a rule change's re-evaluation ([`store::set_rules`]). The check and
/// the store's write are separate transactions (the store opens its own),
/// so without this a second approval, by the user or by a rule, could land
/// between them. One lock for the process, because the loopback and LAN
/// listeners each build their own [`ApprovalApiState`]. This API is the
/// only caller of [`store::user_approve`] and [`store::set_rules`].
static APPROVALS: Mutex<()> = Mutex::new(());

/// Take [`APPROVALS`]. A poisoned lock fails closed. In tests, first notes
/// that a request on `state`'s database reached the lock, so a test can
/// show a request waits there (station #795).
fn approvals_lock(state: &ApprovalApiState) -> Result<MutexGuard<'static, ()>, ApprovalApiError> {
    #[cfg(test)]
    tests::reached_approvals_lock(&state.db_path);
    #[cfg(not(test))]
    let _ = state;
    APPROVALS.lock().map_err(|_| ApprovalApiError::Unavailable)
}

/// Largest accepted `PUT approval-rules` body. The real body is four
/// booleans; anything near this is not a rules document.
const MAX_RULES_BODY: usize = 4 * 1024;

#[derive(Clone)]
pub struct ApprovalApiState {
    pub auth: LabAuth,
    /// The Station state database, where [`store`] keeps its tables.
    pub db_path: PathBuf,
    /// Network-wide size limits. Unset (the default) means the size rules
    /// never match: fail closed until the values are set from measurement.
    pub limits: SizeLimits,
    /// Wait reason recorded with a new approval. The approval itself does
    /// not know quota or link state; the scheduler records the real reason
    /// with [`store`]'s recorders once it runs.
    pub waiting: WaitReason,
    /// Set once [`store::initialize`] has succeeded on `db_path`, so the
    /// tables are created on the first request, not on every one.
    initialized: Arc<AtomicBool>,
}

impl ApprovalApiState {
    /// No size limits set and new approvals recorded as `queued`.
    pub fn new(auth: LabAuth, db_path: PathBuf) -> Self {
        Self {
            auth,
            db_path,
            limits: SizeLimits::default(),
            waiting: WaitReason::Queued,
            initialized: Arc::new(AtomicBool::new(false)),
        }
    }
}

pub fn build_approval_router(state: ApprovalApiState) -> Router {
    Router::new()
        .route("/api/v1/accounts/{account_id}/approvals", get(list_items))
        .route(
            "/api/v1/accounts/{account_id}/approvals/{fingerprint}/approve",
            post(approve),
        )
        .route(
            "/api/v1/accounts/{account_id}/approvals/{fingerprint}/reject",
            post(reject),
        )
        .route(
            "/api/v1/accounts/{account_id}/approvals/{fingerprint}/evidence",
            get(item_evidence),
        )
        .route(
            "/api/v1/accounts/{account_id}/approval-rules",
            get(get_rules).put(put_rules),
        )
        .with_state(state)
}

// ---------------------------------------------------------------- errors

#[derive(Debug)]
pub enum ApprovalApiError {
    Auth(AuthError),
    BadRequest(&'static str),
    NotFound,
    /// The item exists but cannot move to the requested state. Nothing was
    /// written.
    Conflict {
        state: &'static str,
        requested: &'static str,
    },
    Unavailable,
}

impl From<AuthError> for ApprovalApiError {
    fn from(value: AuthError) -> Self {
        Self::Auth(value)
    }
}

impl From<ApprovalError> for ApprovalApiError {
    fn from(value: ApprovalError) -> Self {
        match value {
            ApprovalError::UnknownItem => Self::NotFound,
            ApprovalError::Transition(t) => Self::Conflict {
                state: t.from,
                requested: t.to,
            },
            // A corrupt row or database failure: the state is unknown, so
            // never answer as if the item were absent or decided. Details
            // stay out of the response.
            ApprovalError::Corrupt(_)
            | ApprovalError::Sqlite(_)
            | ApprovalError::NoticeConflict => Self::Unavailable,
        }
    }
}

impl IntoResponse for ApprovalApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(err) => err.into_response(),
            Self::BadRequest(reason) => private_response(
                json!({"error": "bad_request", "message": reason}),
                StatusCode::BAD_REQUEST,
            ),
            Self::NotFound => {
                private_response(json!({"error": "not_found"}), StatusCode::NOT_FOUND)
            }
            Self::Conflict { state, requested } => private_response(
                json!({"error": "illegal_transition", "state": state, "requested": requested}),
                StatusCode::CONFLICT,
            ),
            Self::Unavailable => private_response(
                json!({"error": "service_unavailable"}),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        }
    }
}

type ApiResult = Result<Response, ApprovalApiError>;

// ---------------------------------------------------------------- helpers

/// Authenticate and check the account grant BEFORE any lookup or input
/// parsing, then validate the account id (the same order as
/// `status_api::authorize_account`).
fn authorize(
    state: &ApprovalApiState,
    headers: &HeaderMap,
    account_id: &str,
    permission: AccountPermission,
) -> Result<RequestContext, ApprovalApiError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context.require_account(account_id, permission)?;
    if !crate::account_grants::valid_account_id(account_id) {
        return Err(ApprovalApiError::BadRequest("invalid account_id"));
    }
    Ok(context)
}

fn fingerprint(text: &str) -> Result<crate::ocp::wire::Fingerprint, ApprovalApiError> {
    parse_fingerprint(text).ok_or(ApprovalApiError::BadRequest("invalid fingerprint"))
}

fn open(state: &ApprovalApiState) -> Result<Connection, ApprovalApiError> {
    let mut connection =
        Connection::open(&state.db_path).map_err(|_| ApprovalApiError::Unavailable)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|_| ApprovalApiError::Unavailable)?;
    if !state.initialized.load(Ordering::Acquire) {
        store::initialize(&connection)?;
        // Rows saved under another spelling of the account (before #894)
        // are found under the lowercase one the routes now take.
        crate::account_grants::normalize_account_ids(&mut connection)
            .map_err(|_| ApprovalApiError::Unavailable)?;
        state.initialized.store(true, Ordering::Release);
    }
    Ok(connection)
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, ApprovalApiError> + Send + 'static,
) -> Result<T, ApprovalApiError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ApprovalApiError::Unavailable)?
}

#[derive(Serialize)]
struct ItemView {
    fingerprint: String,
    notice: Notice,
    #[serde(flatten)]
    state: ItemState,
}

fn view(fp: &crate::ocp::wire::Fingerprint, record: &ItemRecord) -> ItemView {
    ItemView {
        fingerprint: fingerprint_hex(fp),
        notice: record.notice.clone(),
        state: record.state(),
    }
}

// ---------------------------------------------------------------- routes

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    state: Option<String>,
}

/// Which items a list asks for. `pending` is a notice that waits for the
/// user (`notice_received`).
fn state_filter(name: &str) -> Option<Option<&'static str>> {
    Some(Some(match name {
        "pending" | "notice_received" => "notice_received",
        "approved" => "approved",
        "download_in_progress" => "download_in_progress",
        "downloaded" => "downloaded",
        "declined" => "declined",
        "all" => return Some(None),
        _ => return None,
    }))
}

async fn list_items(
    State(state): State<ApprovalApiState>,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> ApiResult {
    authorize(
        &state,
        &headers,
        &account_id,
        AccountPermission::RetrievalPlanRead,
    )?;
    let requested = query.state.unwrap_or_else(|| "pending".to_string());
    let filter = state_filter(&requested).ok_or(ApprovalApiError::BadRequest("invalid state"))?;
    let account = account_id.clone();
    let items = blocking(move || {
        let connection = open(&state)?;
        Ok(store::items(&connection, &account)?
            .iter()
            .filter(|(_, r)| filter.is_none_or(|name| r.state().name() == name))
            .map(|(fp, r)| view(fp, r))
            .collect::<Vec<_>>())
    })
    .await?;
    Ok(private_response(
        json!({"account_id": account_id, "state": requested, "items": items}),
        StatusCode::OK,
    ))
}

#[derive(Clone, Copy)]
enum Decision {
    Approve,
    Reject,
}

async fn decide(
    state: ApprovalApiState,
    account_id: String,
    fingerprint_text: String,
    headers: HeaderMap,
    decision: Decision,
) -> ApiResult {
    let context = authorize(
        &state,
        &headers,
        &account_id,
        AccountPermission::RetrievalPlanWrite,
    )?;
    let fp = fingerprint(&fingerprint_text)?;
    let actor = context.actor();
    let account = account_id.clone();
    let item = blocking(move || {
        let mut connection = open(&state)?;
        let now = crate::now_unix();
        match decision {
            Decision::Approve => {
                // The engine also accepts user approval of an item the user
                // already approved, as a wait-reason change; from the API
                // that would overwrite the scheduler's reason with ours and
                // add a second user approval to the trail. Only a pending
                // notice can be approved here. A poisoned lock fails closed.
                let _serial = approvals_lock(&state)?;
                let current = store::item(&connection, &account, &fp)?.state();
                if current != ItemState::NoticeReceived {
                    return Err(ApprovalApiError::Conflict {
                        state: current.name(),
                        requested: "approved",
                    });
                }
                store::user_approve(&mut connection, &account, &fp, state.waiting, &actor, now)?
            }
            Decision::Reject => store::user_decline(&mut connection, &account, &fp, &actor, now)?,
        };
        Ok(view(&fp, &store::item(&connection, &account, &fp)?))
    })
    .await?;
    Ok(private_response(
        json!({"account_id": account_id, "item": item}),
        StatusCode::OK,
    ))
}

async fn approve(
    State(state): State<ApprovalApiState>,
    ApiPath((AccountId(account_id), fingerprint)): ApiPath<(AccountId, String)>,
    headers: HeaderMap,
) -> ApiResult {
    decide(state, account_id, fingerprint, headers, Decision::Approve).await
}

async fn reject(
    State(state): State<ApprovalApiState>,
    ApiPath((AccountId(account_id), fingerprint)): ApiPath<(AccountId, String)>,
    headers: HeaderMap,
) -> ApiResult {
    decide(state, account_id, fingerprint, headers, Decision::Reject).await
}

async fn item_evidence(
    State(state): State<ApprovalApiState>,
    ApiPath((AccountId(account_id), fingerprint_text)): ApiPath<(AccountId, String)>,
    headers: HeaderMap,
) -> ApiResult {
    authorize(
        &state,
        &headers,
        &account_id,
        AccountPermission::RetrievalPlanRead,
    )?;
    let fp = fingerprint(&fingerprint_text)?;
    let account = account_id.clone();
    let (item, evidence): (ItemView, Vec<EvidenceEntry>) = blocking(move || {
        let connection = open(&state)?;
        // The item lookup decides not_found; the trail is read only after it.
        let record = store::item(&connection, &account, &fp)?;
        Ok((
            view(&fp, &record),
            store::evidence(&connection, &account, &fp)?,
        ))
    })
    .await?;
    Ok(private_response(
        json!({"account_id": account_id, "item": item, "evidence": evidence}),
        StatusCode::OK,
    ))
}

async fn get_rules(
    State(state): State<ApprovalApiState>,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    headers: HeaderMap,
) -> ApiResult {
    authorize(
        &state,
        &headers,
        &account_id,
        AccountPermission::RetrievalPlanRead,
    )?;
    let limits = state.limits;
    let account = account_id.clone();
    let rules = blocking(move || {
        let connection = open(&state)?;
        Ok(store::rules(&connection, &account)?)
    })
    .await?;
    Ok(private_response(
        json!({"account_id": account_id, "rules": rules, "size_limits": limits}),
        StatusCode::OK,
    ))
}

/// All four checkboxes, each required, nothing else: a missing or misspelled
/// field is refused rather than read as "off".
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesBody {
    sender_in_address_book: bool,
    sender_in_auto_approve_group: bool,
    message_under_size_limit: bool,
    attachments_under_size_limit: bool,
}

async fn put_rules(
    State(state): State<ApprovalApiState>,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    headers: HeaderMap,
    body: Bytes,
) -> ApiResult {
    // The body is parsed only after the grant check, so an unauthorized
    // caller learns nothing from how its body is judged.
    let context = authorize(
        &state,
        &headers,
        &account_id,
        AccountPermission::RetrievalPlanWrite,
    )?;
    if body.len() > MAX_RULES_BODY {
        return Err(ApprovalApiError::BadRequest("invalid rules"));
    }
    let parsed: RulesBody =
        serde_json::from_slice(&body).map_err(|_| ApprovalApiError::BadRequest("invalid rules"))?;
    let rules = AutoApproveRules {
        sender_in_address_book: parsed.sender_in_address_book,
        sender_in_auto_approve_group: parsed.sender_in_auto_approve_group,
        message_under_size_limit: parsed.message_under_size_limit,
        attachments_under_size_limit: parsed.attachments_under_size_limit,
    };
    let actor = context.actor();
    let account = account_id.clone();
    let newly_approved = blocking(move || {
        let mut connection = open(&state)?;
        // Re-evaluation approves items, so it takes the same lock as a user
        // approval: a rule cannot approve an item between a user's pending
        // check and the user's write. A poisoned lock fails closed.
        let _serial = approvals_lock(&state)?;
        let approved = store::set_rules(
            &mut connection,
            &account,
            &rules,
            &state.limits,
            state.waiting,
            &actor,
            crate::now_unix(),
        )?;
        approved
            .iter()
            .map(|fp| Ok(view(fp, &store::item(&connection, &account, fp)?)))
            .collect::<Result<Vec<_>, ApprovalApiError>>()
    })
    .await?;
    Ok(private_response(
        json!({"account_id": account_id, "rules": rules, "newly_approved": newly_approved}),
        StatusCode::OK,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use uuid::Uuid;

    const TOKEN_ALICE: char = 'a';
    const TOKEN_CAPTAIN: char = 'c';
    const TOKEN_STATUS: char = 'e';
    const TOKEN_READONLY: char = 'b';

    /// Station #795: the databases of requests that reached
    /// [`APPROVALS`], noted by [`approvals_lock`]. Keyed by database so
    /// tests running at once in this process don't see each other's.
    static AT_APPROVALS_LOCK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    pub(super) fn reached_approvals_lock(db: &std::path::Path) {
        AT_APPROVALS_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(db.to_path_buf());
    }

    /// Wait, up to 10 s, until a request on `db` reaches [`APPROVALS`].
    async fn until_at_approvals_lock(db: &std::path::Path) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let reached = AT_APPROVALS_LOCK
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .iter()
                .any(|d| d == db);
            if reached {
                return;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no request reached the approvals lock"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    const FP1: [u8; 16] = [0x11; 16];
    const FP2: [u8; 16] = [0x22; 16];
    const FP_BOB: [u8; 16] = [0x33; 16];

    struct Lab {
        root: PathBuf,
        db: PathBuf,
        addr: std::net::SocketAddr,
        limits: SizeLimits,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn credential(
        token: char,
        user: &str,
        role: &str,
        permissions: &[&str],
        grants: serde_json::Value,
    ) -> serde_json::Value {
        json!({
            "token": token.to_string().repeat(64), "user_id": user, "role": role,
            "permissions": permissions, "device_id": format!("dev-{user}"),
            "device_trusted": true, "account_grants": grants,
            "expires_at_unix": 9_999_999_999i64
        })
    }

    /// A Station API on a loopback port with four credentials:
    /// alice (read+write on alice), a Captain with every Station permission
    /// and only `context_read`/`sent_evidence_read` on alice, a status
    /// reader with no grant, and a read-only alice device.
    async fn lab() -> Lab {
        let root = std::env::temp_dir().join(format!("oceanmail-approval-api-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let db = root.join("station.db");
        let auth_file = root.join("auth.json");
        let config = json!({"laboratory_only": true, "credentials": [
            credential(TOKEN_ALICE, "alice", "user", &[], json!([
                {"account_id": "alice", "permissions": ["retrieval_plan_read", "retrieval_plan_write"]}
            ])),
            credential(TOKEN_CAPTAIN, "captain", "owner_captain",
                &["auth_context_read", "station_status_read", "outbound_evidence_read", "station_admin"],
                json!([{"account_id": "alice", "permissions": ["context_read", "sent_evidence_read"]}])),
            credential(TOKEN_STATUS, "status", "operator", &["station_status_read"], json!([])),
            credential(TOKEN_READONLY, "alice-ro", "user", &[], json!([
                {"account_id": "alice", "permissions": ["retrieval_plan_read"]}
            ])),
        ]});
        fs::write(&auth_file, config.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let auth = LabAuth::from_runtime_file("station-a".into(), Some(&auth_file)).unwrap();
        let limits = SizeLimits {
            message_bytes: Some(10_000),
            attachment_bytes: None,
        };
        let state = ApprovalApiState {
            limits,
            ..ApprovalApiState::new(auth, db.clone())
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, build_approval_router(state))
                .await
                .unwrap()
        });
        Lab {
            root,
            db,
            addr,
            limits,
        }
    }

    impl Lab {
        fn connection(&self) -> Connection {
            let c = Connection::open(&self.db).unwrap();
            store::initialize(&c).unwrap();
            c
        }

        fn register(&self, account: &str, fp: [u8; 16], sender: &str, bytes: u64) {
            store::register(
                &mut self.connection(),
                account,
                &fp,
                &Notice {
                    sender: sender.into(),
                    message_bytes: bytes,
                    attachment_bytes: vec![],
                },
                &self.limits,
                WaitReason::Queued,
                1_700_000_000,
            )
            .unwrap();
        }

        fn state_of(&self, account: &str, fp: [u8; 16]) -> &'static str {
            store::item(&self.connection(), account, &fp)
                .unwrap()
                .state()
                .name()
        }

        fn evidence_rows(&self) -> i64 {
            self.connection()
                .query_row("SELECT count(*) FROM delivery_approval_evidence", [], |r| {
                    r.get(0)
                })
                .unwrap()
        }

        /// One HTTP/1.1 request through the real router.
        async fn call(
            &self,
            method: &str,
            path: &str,
            token: Option<char>,
            body: Option<&str>,
        ) -> (u16, serde_json::Value) {
            let mut stream = tokio::net::TcpStream::connect(self.addr).await.unwrap();
            let auth = token
                .map(|t| format!("Authorization: Bearer {}\r\n", t.to_string().repeat(64)))
                .unwrap_or_default();
            let body = body.unwrap_or("");
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8(raw).unwrap();
            let status: u16 = text[9..12].parse().unwrap();
            let (head, payload) = text.split_once("\r\n\r\n").unwrap();
            let payload = if head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
            {
                dechunk(payload)
            } else {
                payload.to_string()
            };
            let value = if payload.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::from_str(&payload).unwrap_or(serde_json::Value::Null)
            };
            (status, value)
        }
    }

    fn dechunk(mut s: &str) -> String {
        let mut out = String::new();
        while let Some((size, rest)) = s.split_once("\r\n") {
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            if n == 0 {
                break;
            }
            out.push_str(&rest[..n]);
            s = &rest[n + 2..];
        }
        out
    }

    fn hex(fp: [u8; 16]) -> String {
        fingerprint_hex(&fp)
    }

    const RULES_OFF: &str = r#"{"sender_in_address_book":false,"sender_in_auto_approve_group":false,"message_under_size_limit":false,"attachments_under_size_limit":false}"#;
    const RULES_SIZE: &str = r#"{"sender_in_address_book":false,"sender_in_auto_approve_group":false,"message_under_size_limit":true,"attachments_under_size_limit":false}"#;

    /// Every route with each refused credential: no token, a bad token, a
    /// Captain with every Station permission, a status reader, and (for
    /// writes) a read-only grant. Nothing is written by any of them.
    #[tokio::test]
    async fn every_route_needs_the_account_grant() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500);
        let fp = hex(FP1);
        let reads = [
            (
                "GET",
                "/api/v1/accounts/alice/approvals?state=pending".to_string(),
            ),
            (
                "GET",
                format!("/api/v1/accounts/alice/approvals/{fp}/evidence"),
            ),
            ("GET", "/api/v1/accounts/alice/approval-rules".to_string()),
        ];
        let writes = [
            (
                "POST",
                format!("/api/v1/accounts/alice/approvals/{fp}/approve"),
            ),
            (
                "POST",
                format!("/api/v1/accounts/alice/approvals/{fp}/reject"),
            ),
            ("PUT", "/api/v1/accounts/alice/approval-rules".to_string()),
        ];
        let before = lab.evidence_rows();
        for (method, path) in reads.iter().chain(writes.iter()) {
            let body = (*method == "PUT").then_some(RULES_SIZE);
            assert_eq!(lab.call(method, path, None, body).await.0, 401, "{path}");
            assert_eq!(
                lab.call(method, path, Some('d'), body).await.0,
                401,
                "{path}"
            );
            assert_eq!(
                lab.call(method, path, Some(TOKEN_CAPTAIN), body).await.0,
                403,
                "captain {path}"
            );
            assert_eq!(
                lab.call(method, path, Some(TOKEN_STATUS), body).await.0,
                403,
                "status {path}"
            );
        }
        for (method, path) in &writes {
            let body = (*method == "PUT").then_some(RULES_SIZE);
            assert_eq!(
                lab.call(method, path, Some(TOKEN_READONLY), body).await.0,
                403,
                "read-only {path}"
            );
        }
        for (method, path) in &reads {
            assert_eq!(
                lab.call(method, path, Some(TOKEN_READONLY), None).await.0,
                200,
                "read-only {path}"
            );
        }
        // A grant for alice is not a grant for bob.
        assert_eq!(
            lab.call(
                "GET",
                "/api/v1/accounts/bob/approvals",
                Some(TOKEN_ALICE),
                None
            )
            .await
            .0,
            403
        );
        assert_eq!(lab.state_of("alice", FP1), "notice_received");
        assert_eq!(lab.evidence_rows(), before);
        assert_eq!(
            store::rules(&lab.connection(), "alice").unwrap(),
            AutoApproveRules::default()
        );
    }

    #[tokio::test]
    async fn list_shows_pending_items_and_filters_by_state() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500);
        lab.register("alice", FP2, "z@y.test", 700);
        lab.register("bob", FP_BOB, "x@y.test", 900);
        store::user_decline(&mut lab.connection(), "alice", &FP2, "t", 1).unwrap();

        let (status, v) = lab
            .call(
                "GET",
                "/api/v1/accounts/alice/approvals?state=pending",
                Some(TOKEN_ALICE),
                None,
            )
            .await;
        assert_eq!(status, 200);
        let items = v["items"].as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["fingerprint"], hex(FP1));
        assert_eq!(items[0]["state"], "notice_received");
        assert_eq!(items[0]["notice"]["sender"], "x@y.test");
        assert_eq!(items[0]["notice"]["message_bytes"], 500);

        // Default is pending.
        let (_, v) = lab
            .call(
                "GET",
                "/api/v1/accounts/alice/approvals",
                Some(TOKEN_ALICE),
                None,
            )
            .await;
        assert_eq!(v["state"], "pending");
        assert_eq!(v["items"].as_array().unwrap().len(), 1);

        let (_, v) = lab
            .call(
                "GET",
                "/api/v1/accounts/alice/approvals?state=declined",
                Some(TOKEN_ALICE),
                None,
            )
            .await;
        assert_eq!(v["items"][0]["fingerprint"], hex(FP2));

        // `all` lists alice's two items and never bob's.
        let (_, v) = lab
            .call(
                "GET",
                "/api/v1/accounts/alice/approvals?state=all",
                Some(TOKEN_ALICE),
                None,
            )
            .await;
        let fps: Vec<_> = v["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["fingerprint"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(fps, [hex(FP1), hex(FP2)]);

        assert_eq!(
            lab.call(
                "GET",
                "/api/v1/accounts/alice/approvals?state=bogus",
                Some(TOKEN_ALICE),
                None
            )
            .await
            .0,
            400
        );
    }

    #[tokio::test]
    async fn approve_records_the_caller_and_refuses_illegal_transitions() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500);
        lab.register("alice", FP2, "z@y.test", 700);
        let approve =
            |fp: [u8; 16]| format!("/api/v1/accounts/alice/approvals/{}/approve", hex(fp));
        let reject = |fp: [u8; 16]| format!("/api/v1/accounts/alice/approvals/{}/reject", hex(fp));

        let (status, v) = lab
            .call("POST", &approve(FP1), Some(TOKEN_ALICE), None)
            .await;
        assert_eq!(status, 200);
        assert_eq!(v["item"]["state"], "approved");
        assert_eq!(v["item"]["by"], json!({"by": "user"}));
        assert_eq!(v["item"]["waiting"], "queued");

        let (status, v) = lab
            .call("POST", &reject(FP2), Some(TOKEN_ALICE), None)
            .await;
        assert_eq!(status, 200);
        assert_eq!(v["item"]["state"], "declined");

        // Approving a declined item: 409, nothing written.
        let before = lab.evidence_rows();
        let (status, v) = lab
            .call("POST", &approve(FP2), Some(TOKEN_ALICE), None)
            .await;
        assert_eq!(status, 409);
        assert_eq!(v["error"], "illegal_transition");
        assert_eq!(v["state"], "declined");
        // Approving twice is also a refused transition.
        assert_eq!(
            lab.call("POST", &approve(FP1), Some(TOKEN_ALICE), None)
                .await
                .0,
            409
        );
        assert_eq!(lab.evidence_rows(), before);
        assert_eq!(lab.state_of("alice", FP2), "declined");

        // A withdrawn approval (before any bytes moved) is allowed.
        assert_eq!(
            lab.call("POST", &reject(FP1), Some(TOKEN_ALICE), None)
                .await
                .0,
            200
        );

        let (status, v) = lab
            .call(
                "GET",
                &format!("/api/v1/accounts/alice/approvals/{}/evidence", hex(FP1)),
                Some(TOKEN_ALICE),
                None,
            )
            .await;
        assert_eq!(status, 200);
        let trail = v["evidence"].as_array().unwrap();
        let states: Vec<_> = trail
            .iter()
            .map(|e| e["to_state"].as_str().unwrap())
            .collect();
        assert_eq!(states, ["notice_received", "approved", "declined"]);
        assert_eq!(trail[0]["actor"], serde_json::Value::Null);
        assert_eq!(
            trail[1]["actor"],
            "laboratory_runtime_bearer:alice@dev-alice"
        );
        assert_eq!(trail[1]["approved_by"], "user");
        assert_eq!(trail[2]["actor"], trail[1]["actor"]);
        assert_eq!(v["item"]["state"], "declined");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_approvals_record_one_approval() {
        let lab = std::sync::Arc::new(lab().await);
        lab.register("alice", FP1, "x@y.test", 500);
        let path = format!("/api/v1/accounts/alice/approvals/{}/approve", hex(FP1));
        let calls: Vec<_> = (0..8)
            .map(|_| {
                let lab = lab.clone();
                let path = path.clone();
                tokio::spawn(
                    async move { lab.call("POST", &path, Some(TOKEN_ALICE), None).await.0 },
                )
            })
            .collect();
        let mut statuses = Vec::new();
        for call in calls {
            statuses.push(call.await.unwrap());
        }
        statuses.sort();
        assert_eq!(statuses, [200, 409, 409, 409, 409, 409, 409, 409]);
        let trail = store::evidence(&lab.connection(), "alice", &FP1).unwrap();
        let states: Vec<_> = trail.iter().map(|e| e.to_state.as_str()).collect();
        assert_eq!(states, ["notice_received", "approved"]);
    }

    /// A user approval of an item a rule already approved is refused with
    /// 409 and writes nothing: the engine allows approved -> approved only
    /// for the same approver, so the trail keeps the one rule approval.
    #[tokio::test]
    async fn approving_a_rule_approved_item_is_409_and_writes_nothing() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500);
        let (status, _) = lab
            .call(
                "PUT",
                "/api/v1/accounts/alice/approval-rules",
                Some(TOKEN_ALICE),
                Some(RULES_SIZE),
            )
            .await;
        assert_eq!(status, 200);
        let rows = lab.evidence_rows();
        let path = format!("/api/v1/accounts/alice/approvals/{}/approve", hex(FP1));
        let (status, v) = lab.call("POST", &path, Some(TOKEN_ALICE), None).await;
        assert_eq!(status, 409);
        assert_eq!(
            v,
            json!({"error": "illegal_transition", "state": "approved", "requested": "approved"})
        );
        assert_eq!(lab.evidence_rows(), rows);
        let trail = store::evidence(&lab.connection(), "alice", &FP1).unwrap();
        let steps: Vec<_> = trail
            .iter()
            .map(|e| (e.to_state.as_str(), e.approved_by.as_deref()))
            .collect();
        assert_eq!(
            steps,
            [("notice_received", None), ("approved", Some("rule"))]
        );
    }

    /// `PUT approval-rules` waits for the approvals lock: while another
    /// approval holds it, the rule change reaches the lock and there
    /// neither answers nor approves (station #795: shown, not slept on).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rule_change_waits_for_the_approvals_lock() {
        let lab = std::sync::Arc::new(lab().await);
        lab.register("alice", FP1, "x@y.test", 500);
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _held = APPROVALS.lock().unwrap();
            locked_tx.send(()).unwrap();
            let _ = release_rx.recv();
        });
        locked_rx.recv().unwrap();
        let put = {
            let lab = lab.clone();
            tokio::spawn(async move {
                lab.call(
                    "PUT",
                    "/api/v1/accounts/alice/approval-rules",
                    Some(TOKEN_ALICE),
                    Some(RULES_SIZE),
                )
                .await
            })
        };
        until_at_approvals_lock(&lab.db).await;
        assert!(!put.is_finished());
        assert_eq!(lab.state_of("alice", FP1), "notice_received");
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        let (status, v) = put.await.unwrap();
        assert_eq!(status, 200);
        assert_eq!(v["newly_approved"][0]["fingerprint"], hex(FP1));
        assert_eq!(lab.state_of("alice", FP1), "approved");
    }

    /// Rule changes racing user approvals: exactly one approval lands, by
    /// the user or by the rule, and the trail holds it once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn rule_changes_racing_approvals_record_one_approval() {
        let lab = std::sync::Arc::new(lab().await);
        lab.register("alice", FP1, "x@y.test", 500);
        let approve = format!("/api/v1/accounts/alice/approvals/{}/approve", hex(FP1));
        let calls: Vec<_> = (0..8)
            .map(|i| {
                let lab = lab.clone();
                let approve = approve.clone();
                tokio::spawn(async move {
                    if i % 2 == 0 {
                        let (status, _) = lab.call("POST", &approve, Some(TOKEN_ALICE), None).await;
                        (status, usize::from(status == 200))
                    } else {
                        let (status, v) = lab
                            .call(
                                "PUT",
                                "/api/v1/accounts/alice/approval-rules",
                                Some(TOKEN_ALICE),
                                Some(RULES_SIZE),
                            )
                            .await;
                        (status, v["newly_approved"].as_array().map_or(0, Vec::len))
                    }
                })
            })
            .collect();
        let mut approvals = 0;
        for call in calls {
            let (status, approved) = call.await.unwrap();
            assert!(status == 200 || status == 409, "status {status}");
            approvals += approved;
        }
        assert_eq!(approvals, 1);
        let trail = store::evidence(&lab.connection(), "alice", &FP1).unwrap();
        let states: Vec<_> = trail.iter().map(|e| e.to_state.as_str()).collect();
        assert_eq!(states, ["notice_received", "approved"]);
    }

    #[tokio::test]
    async fn bad_ids_are_400_and_unknown_or_foreign_items_are_404() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500);
        lab.register("bob", FP_BOB, "x@y.test", 500);
        for bad in ["zz", "1111", &"g".repeat(32), &"1".repeat(33)] {
            for (method, tail) in [("POST", "approve"), ("POST", "reject"), ("GET", "evidence")] {
                let path = format!("/api/v1/accounts/alice/approvals/{bad}/{tail}");
                assert_eq!(
                    lab.call(method, &path, Some(TOKEN_ALICE), None).await.0,
                    400,
                    "{path}"
                );
            }
        }
        // Unknown fingerprint and bob's item look the same to alice.
        for fp in [FP2, FP_BOB] {
            for (method, tail) in [("POST", "approve"), ("POST", "reject"), ("GET", "evidence")] {
                let path = format!("/api/v1/accounts/alice/approvals/{}/{tail}", hex(fp));
                let (status, v) = lab.call(method, &path, Some(TOKEN_ALICE), None).await;
                assert_eq!(status, 404, "{path}");
                assert_eq!(v, json!({"error": "not_found"}));
            }
        }
        assert_eq!(lab.state_of("bob", FP_BOB), "notice_received");
        // Upper-case hex names the same item.
        let upper = hex(FP1).to_uppercase();
        assert_eq!(
            lab.call(
                "GET",
                &format!("/api/v1/accounts/alice/approvals/{upper}/evidence"),
                Some(TOKEN_ALICE),
                None
            )
            .await
            .0,
            200
        );
    }

    #[tokio::test]
    async fn put_rules_replaces_unreadable_stored_rules() {
        // Station #578: bad stored rules made GET and PUT answer 503; a
        // valid PUT now replaces them, and GET works again.
        let lab = lab().await;
        lab.connection()
            .execute(
                "INSERT INTO delivery_approval_rules (account_id, rules_json) \
                 VALUES ('alice', 'not json')",
                [],
            )
            .unwrap();
        let path = "/api/v1/accounts/alice/approval-rules";
        let (status, _) = lab.call("GET", path, Some(TOKEN_ALICE), None).await;
        assert_eq!(status, 503);
        let (status, _) = lab
            .call("PUT", path, Some(TOKEN_ALICE), Some(RULES_SIZE))
            .await;
        assert_eq!(status, 200);
        let (status, v) = lab.call("GET", path, Some(TOKEN_ALICE), None).await;
        assert_eq!(status, 200);
        assert_eq!(v["rules"]["message_under_size_limit"], true);
        let changes = store::policy_changes(&lab.connection(), "alice").unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].old["bytes"], 8);
    }

    #[tokio::test]
    async fn rules_round_trip_and_put_lists_newly_approved_items() {
        let lab = lab().await;
        lab.register("alice", FP1, "x@y.test", 500); // under the 10 000 limit
        lab.register("alice", FP2, "z@y.test", 50_000); // over it
        lab.register("bob", FP_BOB, "x@y.test", 500);
        let path = "/api/v1/accounts/alice/approval-rules";

        let (status, v) = lab.call("GET", path, Some(TOKEN_ALICE), None).await;
        assert_eq!(status, 200);
        assert_eq!(
            v["rules"],
            serde_json::from_str::<serde_json::Value>(RULES_OFF).unwrap()
        );
        assert_eq!(
            v["size_limits"],
            json!({"message_bytes": 10_000, "attachment_bytes": null})
        );

        let (status, v) = lab
            .call("PUT", path, Some(TOKEN_ALICE), Some(RULES_SIZE))
            .await;
        assert_eq!(status, 200);
        let newly = v["newly_approved"].as_array().unwrap();
        assert_eq!(newly.len(), 1);
        assert_eq!(newly[0]["fingerprint"], hex(FP1));
        assert_eq!(newly[0]["state"], "approved");
        assert_eq!(
            newly[0]["by"],
            json!({"by": "rule", "rule": "message_under_size_limit"})
        );
        assert_eq!(lab.state_of("alice", FP2), "notice_received");
        // Bob's rules and items are untouched.
        assert_eq!(lab.state_of("bob", FP_BOB), "notice_received");

        let (_, v) = lab.call("GET", path, Some(TOKEN_ALICE), None).await;
        assert_eq!(v["rules"]["message_under_size_limit"], true);

        // The rule approval names the caller in the item's trail.
        let trail = store::evidence(&lab.connection(), "alice", &FP1).unwrap();
        assert_eq!(
            trail.last().unwrap().rule.as_deref(),
            Some("message_under_size_limit")
        );
        assert!(trail
            .last()
            .unwrap()
            .actor
            .as_deref()
            .unwrap()
            .contains("alice@dev-alice"));

        // Putting the same rules again approves nothing new.
        let (_, v) = lab
            .call("PUT", path, Some(TOKEN_ALICE), Some(RULES_SIZE))
            .await;
        assert!(v["newly_approved"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn put_rules_refuses_partial_or_unknown_fields() {
        let lab = lab().await;
        let path = "/api/v1/accounts/alice/approval-rules";
        let big = format!("{{\"x\":\"{}\"}}", "a".repeat(MAX_RULES_BODY));
        for body in [
            "",
            "{}",
            "not json",
            r#"{"message_under_size_limit":true}"#,
            r#"{"sender_in_address_book":false,"sender_in_auto_approve_group":false,"message_under_size_limit":true,"attachments_under_size_limit":false,"extra":true}"#,
            r#"{"sender_in_address_book":"yes","sender_in_auto_approve_group":false,"message_under_size_limit":true,"attachments_under_size_limit":false}"#,
            &big,
        ] {
            assert_eq!(
                lab.call("PUT", path, Some(TOKEN_ALICE), Some(body)).await.0,
                400,
                "{body:.40}"
            );
        }
        assert_eq!(
            store::rules(&lab.connection(), "alice").unwrap(),
            AutoApproveRules::default()
        );
    }

    #[tokio::test]
    async fn invalid_account_id_with_a_grant_is_400() {
        // Lab credentials accept `:` in ids, which account_grants refuses; a
        // grant for such an id still gets 400 rather than a lookup.
        let root = std::env::temp_dir().join(format!("oceanmail-approval-api-{}", Uuid::new_v4()));
        fs::create_dir_all(&root).unwrap();
        let auth_file = root.join("auth.json");
        let config = json!({"laboratory_only": true, "credentials": [
            credential(TOKEN_ALICE, "alice", "user", &[], json!([
                {"account_id": "bad:id", "permissions": ["retrieval_plan_read"]}
            ])),
        ]});
        fs::write(&auth_file, config.to_string()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let auth = LabAuth::from_runtime_file("station-a".into(), Some(&auth_file)).unwrap();
        let state = ApprovalApiState::new(auth, root.join("station.db"));
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {}", "a".repeat(64)).parse().unwrap(),
        );
        let result = get_rules(State(state), ApiPath("bad:id".into()), headers).await;
        assert!(matches!(result, Err(ApprovalApiError::BadRequest(_))));
        let _ = fs::remove_dir_all(&root);
    }
}
