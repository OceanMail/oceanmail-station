//! ADR-013 owner amendment D (station #770): sending beyond personal mail.
//!
//! A login sends as itself (`login@DOMAIN`, `login+tag@DOMAIN`): Postfix's
//! `reject_sender_login_mismatch` enforces that. Sending as the vessel or a
//! role address belongs to the **person's account on this Station**, not to
//! a device, so an admin grants it to the account here and the Station
//! checks it at submission, whichever device the mail comes from.
//!
//! The check is the submission policy service ([`crate::submission`]),
//! called from `smtpd_sender_restrictions` with
//! `policy_context=`[`SENDER_POLICY_CONTEXT`] ahead of
//! `reject_sender_login_mismatch`. It answers `OK` only for a sender the
//! authenticated login has a grant for; everything else is `DUNNO`, so
//! Postfix's own check refuses it. If the Station service is down, Postfix
//! uses `default_action=DUNNO` and only a login's own addresses go: the
//! check fails closed.
//!
//! A grant names its kind ([`SenderKind`]). A kind this Station does not
//! know authorizes nothing, and the admin API refuses it: a new kind of
//! traffic is refused until it is built and granted.
//!
//! A grant never names a Station account's own address (station #804): in
//! one of the Station's local domains, an address whose local part without
//! its `+tag` is an account login belongs to that login, and
//! `reject_sender_login_mismatch` already lets that login, and only it,
//! send as it. The admin API refuses such a grant, the account's own
//! address included, and [`sender_granted`] refuses a stored one.
use crate::account_grants::{recipient_account, valid_account_id, AccountId};
use crate::auth::{private_response, AuthError, LabAuth, StationPermission};
use axum::{
    extract::{Path as ApiPath, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::BTreeSet,
    ffi::CString,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// The `policy_context` Postfix sends with the sender check (setup writes
/// it into `smtpd_sender_restrictions`). Only a request carrying it can be
/// answered `OK`: the same service also runs in the recipient restrictions,
/// where an `OK` would skip the departed-recipient check.
pub const SENDER_POLICY_CONTEXT: &str = "oceanmail-sender";

/// Most sender grants one account may hold.
pub const MAX_SENDER_GRANTS: usize = 32;

/// What a sender grant lets an account send as.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SenderKind {
    /// The vessel's own address.
    Vessel,
    /// A role address, such as `captain@` or `galley@`.
    Role,
}

impl SenderKind {
    fn as_str(self) -> &'static str {
        match self {
            SenderKind::Vessel => "vessel",
            SenderKind::Role => "role",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "vessel" => Some(SenderKind::Vessel),
            "role" => Some(SenderKind::Role),
            _ => None,
        }
    }
}

/// One address an account may send as, beyond its own.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SenderGrant {
    pub kind: SenderKind,
    pub address: String,
}

pub fn initialize_sending_grant_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS account_sender_grants (\n\
             account_id TEXT NOT NULL,\n\
             address TEXT NOT NULL,\n\
             kind TEXT NOT NULL,\n\
             granted_by TEXT NOT NULL,\n\
             granted_at_unix INTEGER NOT NULL,\n\
             PRIMARY KEY (account_id, address)\n\
         );",
    )
}

/// An address as grants store and match it: lowercased, `local@domain`
/// with letters, digits and `. _ + -` in the local part and a dotted
/// domain. `None` for anything else.
pub fn normalize_address(value: &str) -> Option<String> {
    let value = value.trim().to_ascii_lowercase();
    let (local, domain) = value.split_once('@')?;
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && local
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._+-".contains(&c));
    let domain_ok = !domain.is_empty()
        && domain.len() <= 253
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && domain
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c));
    (local_ok && domain_ok).then_some(value)
}

/// Which addresses belong to a Station account (station #804).
#[derive(Clone, Copy)]
pub struct LocalAccounts<'a> {
    /// The Station's own mail domains ([`crate::submission::submission_local_domains`]).
    /// Empty (no `mail_domain` in `station.conf`): no address can be told
    /// from an account's, so no grant is stored or honoured.
    pub domains: &'a BTreeSet<String>,
    /// Whether a login is an account outside the Station database; in
    /// service [`system_account`], as Dovecot's passdb is the system
    /// accounts through PAM by default.
    pub system: fn(&str) -> bool,
}

/// Whether `login` is a system account (`getpwnam_r`). A lookup that fails
/// for any reason but "no such user" answers `true`: the address is then
/// taken for an account's, which refuses a grant rather than allows one.
/// glibc answers "no such user" with 0 and no entry, so on Debian only a
/// real NSS error takes that path; a test cannot produce one.
pub fn system_account(login: &str) -> bool {
    let Ok(name) = CString::new(login) else {
        return false;
    };
    let mut buffer: Vec<libc::c_char> = vec![0; 4096];
    loop {
        // SAFETY: zeroed `passwd` is a valid out-parameter; getpwnam_r
        // writes only into it and `buffer`, both live for the call.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                name.as_ptr(),
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        return rc != 0 || !result.is_null();
    }
}

/// Tables of the Station database whose `account_id` names an account.
const ACCOUNT_TABLES: [&str; 4] = [
    "account_sender_grants",
    "device_account_grants",
    "account_departures",
    "observed_submission_accounts",
];

fn table_present(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        params![table],
        |row| row.get(0),
    )
}

/// The login part of an address as written: the local part up to the
/// first `+`, case kept.
fn written_login(address: &str) -> &str {
    let local = address
        .trim()
        .rsplit_once('@')
        .map_or("", |(local, _)| local);
    local.split_once('+').map_or(local, |(login, _)| login)
}

/// The account that owns `address`, if it is one. Only an address in one
/// of the local domains can be an account's: there it is `holder` itself,
/// a system account, or an account the Station database names. The
/// holder's login in another domain is not its account address, so it is
/// not refused here. Logins compare without case in the database; system
/// accounts are case-sensitive, so the login is looked up both lowercased
/// and as `written` (the address as the admin or the sender gave it).
fn owning_account(
    connection: &Connection,
    accounts: LocalAccounts<'_>,
    holder: &str,
    address: &str,
    written: &str,
) -> rusqlite::Result<Option<String>> {
    let Some(login) = recipient_account(address, accounts.domains) else {
        return Ok(None);
    };
    let as_written = written_login(written);
    if login.eq_ignore_ascii_case(holder)
        || (accounts.system)(&login)
        || (as_written != login && (accounts.system)(as_written))
    {
        return Ok(Some(login));
    }
    for table in ACCOUNT_TABLES {
        if !table_present(connection, table)? {
            continue;
        }
        let named: bool = connection.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE account_id = ?1 COLLATE NOCASE)"),
            params![login],
            |row| row.get(0),
        )?;
        if named {
            return Ok(Some(login));
        }
    }
    Ok(None)
}

fn open(db: &Path) -> rusqlite::Result<Connection> {
    let mut connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_sending_grant_schema(&connection)?;
    crate::account_grants::normalize_account_ids(&mut connection)?;
    Ok(connection)
}

/// The account's sender grants, by address. Rows of a kind this Station
/// does not know are left out: they grant nothing.
pub fn load_sender_grants(db: &Path, account_id: &str) -> rusqlite::Result<Vec<SenderGrant>> {
    let connection = open(db)?;
    read_grants(&connection, account_id)
}

fn read_grants(connection: &Connection, account_id: &str) -> rusqlite::Result<Vec<SenderGrant>> {
    let mut statement = connection.prepare(
        "SELECT kind, address FROM account_sender_grants WHERE account_id = ?1 ORDER BY address",
    )?;
    let rows = statement
        .query_map(params![account_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(kind, address)| {
            Some(SenderGrant {
                kind: SenderKind::parse(&kind)?,
                address,
            })
        })
        .collect())
}

#[derive(Debug, PartialEq, Eq)]
pub enum SenderGrantError {
    InvalidAccount,
    InvalidAddress,
    /// The address is a Station account's own (station #804).
    AccountAddress,
    /// The Station has no mail domain, so an account's address cannot be
    /// told apart: no grant is stored.
    NoMailDomain,
    TooMany,
    Storage,
}

impl From<rusqlite::Error> for SenderGrantError {
    fn from(_: rusqlite::Error) -> Self {
        SenderGrantError::Storage
    }
}

/// Replace the account's sender grants with `grants`. An empty list takes
/// them all away. Each address is normalized and may appear once, and none
/// may be a Station account's own address, this account's included.
pub fn set_sender_grants(
    db: &Path,
    accounts: LocalAccounts<'_>,
    account_id: &str,
    grants: &[SenderGrant],
    actor: &str,
    now: i64,
) -> Result<Vec<SenderGrant>, SenderGrantError> {
    if !valid_account_id(account_id) {
        return Err(SenderGrantError::InvalidAccount);
    }
    if grants.len() > MAX_SENDER_GRANTS {
        return Err(SenderGrantError::TooMany);
    }
    let mut normalized: Vec<(SenderGrant, &str)> = Vec::with_capacity(grants.len());
    for grant in grants {
        let address = normalize_address(&grant.address).ok_or(SenderGrantError::InvalidAddress)?;
        if normalized.iter().any(|(g, _)| g.address == address) {
            return Err(SenderGrantError::InvalidAddress);
        }
        normalized.push((
            SenderGrant {
                kind: grant.kind,
                address,
            },
            &grant.address,
        ));
    }
    // Taking grants away is always allowed; adding one needs the domains.
    if !normalized.is_empty() && accounts.domains.is_empty() {
        return Err(SenderGrantError::NoMailDomain);
    }
    let mut connection = open(db)?;
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (grant, written) in &normalized {
        if owning_account(&tx, accounts, account_id, &grant.address, written)?.is_some() {
            return Err(SenderGrantError::AccountAddress);
        }
    }
    tx.execute(
        "DELETE FROM account_sender_grants WHERE account_id = ?1",
        params![account_id],
    )?;
    for (grant, _) in &normalized {
        tx.execute(
            "INSERT INTO account_sender_grants(account_id, address, kind, granted_by, granted_at_unix)\n\
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![account_id, grant.address, grant.kind.as_str(), actor, now],
        )?;
    }
    let stored = read_grants(&tx, account_id)?;
    tx.commit()?;
    Ok(stored)
}

/// Whether `login` may send as `sender` by a grant here. Read-only: no
/// write transaction per submitted message, and a database without the
/// table has no grants. A sender that does not parse, or a grant of a kind
/// this Station does not know, is never granted; nor is a Station
/// account's own address, should such a row be stored (station #804).
/// With no local domain nothing is granted: Postfix's login check decides.
pub fn sender_granted(
    db: &Path,
    accounts: LocalAccounts<'_>,
    login: &str,
    sender: &str,
) -> rusqlite::Result<bool> {
    let Some(address) = normalize_address(sender) else {
        return Ok(false);
    };
    if !valid_account_id(login) || accounts.domains.is_empty() {
        return Ok(false);
    }
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    if !table_present(&connection, "account_sender_grants")? {
        return Ok(false);
    }
    let kind: Option<String> = connection
        .query_row(
            // `lower()`: a row stored before account ids were lowercased
            // (#894) still matches on a read-only open, before any write
            // has respelled it.
            "SELECT kind FROM account_sender_grants WHERE lower(account_id) = ?1 AND address = ?2",
            params![login, address],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            e => Err(e),
        })?;
    if kind.as_deref().and_then(SenderKind::parse).is_none() {
        return Ok(false);
    }
    Ok(owning_account(&connection, accounts, login, &address, sender)?.is_none())
}

#[derive(Clone)]
pub struct SendingGrantState {
    pub auth: LabAuth,
    pub db_path: PathBuf,
    /// The Station's own mail domains, for refusing an account's address.
    pub local_domains: Arc<BTreeSet<String>>,
    /// [`system_account`] in service.
    pub system_account: fn(&str) -> bool,
}

/// `GET` and `PUT /api/v1/accounts/{account_id}/senders`, for a
/// `station_admin` principal only.
pub fn build_sending_grant_router(state: SendingGrantState) -> Router {
    Router::new()
        .route(
            "/api/v1/accounts/{account_id}/senders",
            get(list).put(replace),
        )
        .with_state(state)
}

fn error(status: StatusCode, code: &'static str) -> Response {
    private_response(json!({ "error": code }), status)
}

fn admin(state: &SendingGrantState, headers: &HeaderMap) -> Result<String, AuthError> {
    let context = state.auth.authenticate(headers, crate::now_unix())?;
    context.require_station(StationPermission::StationAdmin)?;
    Ok(context.actor())
}

async fn list(
    State(state): State<SendingGrantState>,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    headers: HeaderMap,
) -> Response {
    if let Err(err) = admin(&state, &headers) {
        return err.into_response();
    }
    if !valid_account_id(&account_id) {
        return error(StatusCode::BAD_REQUEST, "invalid_account");
    }
    let db = state.db_path.clone();
    let id = account_id.clone();
    match tokio::task::spawn_blocking(move || load_sender_grants(&db, &id)).await {
        Ok(Ok(senders)) => private_response(
            json!({ "account_id": account_id, "senders": senders }),
            StatusCode::OK,
        ),
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendersBody {
    senders: Vec<SenderGrant>,
}

async fn replace(
    State(state): State<SendingGrantState>,
    ApiPath(AccountId(account_id)): ApiPath<AccountId>,
    headers: HeaderMap,
    body: Result<Json<SendersBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let actor = match admin(&state, &headers) {
        Ok(actor) => actor,
        Err(err) => return err.into_response(),
    };
    // A kind this Station does not know fails to parse here: refused.
    let Ok(Json(body)) = body else {
        return error(StatusCode::BAD_REQUEST, "invalid_senders");
    };
    let db = state.db_path.clone();
    let id = account_id.clone();
    let result = tokio::task::spawn_blocking(move || {
        let accounts = LocalAccounts {
            domains: &state.local_domains,
            system: state.system_account,
        };
        set_sender_grants(&db, accounts, &id, &body.senders, &actor, crate::now_unix())
    })
    .await;
    match result {
        Ok(Ok(senders)) => private_response(
            json!({ "account_id": account_id, "senders": senders }),
            StatusCode::OK,
        ),
        Ok(Err(SenderGrantError::InvalidAccount)) => {
            error(StatusCode::BAD_REQUEST, "invalid_account")
        }
        Ok(Err(
            SenderGrantError::InvalidAddress
            | SenderGrantError::AccountAddress
            | SenderGrantError::TooMany,
        )) => error(StatusCode::BAD_REQUEST, "invalid_senders"),
        Ok(Err(SenderGrantError::NoMailDomain)) => {
            error(StatusCode::SERVICE_UNAVAILABLE, "no_mail_domain")
        }
        _ => error(StatusCode::SERVICE_UNAVAILABLE, "unavailable"),
    }
}

#[cfg(test)]
mod tests;
