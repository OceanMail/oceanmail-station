//! ADR-013 §5: which mail account submitted each outbound message.
//!
//! Postfix tells the Station through its policy delegation protocol
//! (`check_policy_service` in `smtpd_end_of_data_restrictions`). At
//! END-OF-MESSAGE the request carries the queue id and, when the client
//! authenticated with SMTP AUTH, the `sasl_username`. The Station records that
//! pair and answers `action=DUNNO`. The one exception is ADR-015 §5: once an
//! account's departure time has passed, a request authenticated as that
//! account gets a permanent reject ([`DEPARTED_ACTION`]) and nothing is
//! recorded. Mail already queued is never touched. Configure Postfix with
//! `default_action=DUNNO` so mail still flows while the Station is down
//! (docs/STATION_STATUS_API.md); a departure that cannot be read is also
//! DUNNO.
//!
//! The same service decides sending beyond personal mail (station #770,
//! [`crate::sending_grants`]): called from the sender restrictions with
//! `policy_context=oceanmail-sender`, it answers `OK` for a sender the login
//! has a grant for and `DUNNO` otherwise, and Postfix's
//! `reject_sender_login_mismatch` then refuses any address that is not the
//! login's own.
//!
//! Only Postfix may write: the service listens on a Unix socket and accepts a
//! connection only when the kernel-reported peer uid is the Postfix user. A
//! loopback TCP port would let any local process forge bindings.
//!
//! Evidence rules: a binding is only what Postfix reported at end of data.
//! A message with no row, with rows naming more than one account, or whose
//! row could also belong to another observed queue file with the same queue
//! id, has no binding and never shows in an account view.
use crate::account_grants::{
    departed_among, read_departure, recipient_account, valid_account_id, AccountId,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::{BTreeSet, HashMap},
    ffi::CString,
    io,
    os::unix::fs::{FileTypeExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

pub const EVIDENCE_SOURCE: &str = "postfix-policy-end-of-message";
const MAX_LINE: usize = 8 * 1024;
const MAX_ATTRIBUTES: usize = 256;
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// A binding matches an observed job when Postfix reported end of data no
/// earlier than this before the queue file's arrival time...
pub(crate) const WINDOW_BEFORE_ARRIVAL: i64 = 300;
/// ...and no later than this after it (slow uploads over a thin link).
pub(crate) const WINDOW_AFTER_ARRIVAL: i64 = 3600;
/// ADR-015 §5 "At departure": the answer to new mail from an account whose
/// departure time has passed. 5xx, so the client gives up instead of
/// retrying, and the text says why.
pub const DEPARTED_ACTION: &str =
    "action=554 5.7.1 This account has left this Station and can no longer send mail from it";

/// Owner ruling Q75 (station #725): the answer to a recipient whose account
/// has left this Station. The ruling is that such mail goes to the
/// person's Server mailbox by way of the Wharf copy, which this Station
/// cannot send yet. Until it can, the recipient is refused so the sender
/// knows; mail is never dropped silently. The work that adds the Wharf copy
/// must remove this refusal (docs/DEVICE_PAIRING.md says the same).
pub const RECIPIENT_DEPARTED_ACTION: &str =
    "action=550 5.2.1 This person has left this Station and no longer gets mail here";

/// Station #725 AC 6: the answer to a recipient on this Station when the
/// departures cannot be read. A temporary failure: the client tries again,
/// and the mail is neither delivered nor lost.
pub const RECIPIENT_UNCHECKED_ACTION: &str =
    "action=451 4.3.0 Cannot check this recipient on this Station now; try again later";

/// The Station's own mail domain from `station.conf` text
/// (`mail_domain=`, as `oceanmail-station-setup` writes it), lowercased.
/// The recipient check knows which recipients are accounts here by it.
pub fn station_conf_mail_domain(text: &str) -> Option<String> {
    let value = text
        .lines()
        .filter_map(|l| l.trim().strip_prefix("mail_domain="))
        .next_back()?
        .trim()
        .trim_matches(['"', '\''])
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!value.is_empty()
        && value.len() <= 253
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-'))
    .then_some(value)
}

/// The domains whose recipients are accounts on this Station, for the
/// recipient check (station #725): Postfix's `mydestination` as
/// `oceanmail-station-setup` sets it, the mail domain and `localhost`
/// (Codex P2 on #773: `bob@localhost` reaches bob's mailbox too). Empty,
/// so the check is off, when `station.conf` names no mail domain.
pub fn submission_local_domains(station_conf: &str) -> BTreeSet<String> {
    station_conf_mail_domain(station_conf)
        .map(|domain| BTreeSet::from([domain, "localhost".to_string()]))
        .unwrap_or_default()
}

pub fn initialize_submission_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS observed_submission_accounts (\n\
             record_id INTEGER PRIMARY KEY AUTOINCREMENT,\n\
             queue_id TEXT NOT NULL,\n\
             account_id TEXT NOT NULL,\n\
             sasl_method TEXT,\n\
             observed_at_unix INTEGER NOT NULL\n\
         );\n\
         CREATE INDEX IF NOT EXISTS observed_submission_accounts_queue_idx\n\
             ON observed_submission_accounts(queue_id, observed_at_unix);",
    )
}

/// The uid allowed to write: `OCEANMAIL_POSTFIX_UID` if set, else the
/// `postfix` account. Fails when neither resolves (fail closed).
pub fn postfix_uid() -> io::Result<u32> {
    if let Ok(value) = std::env::var("OCEANMAIL_POSTFIX_UID") {
        return value.parse().map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid OCEANMAIL_POSTFIX_UID")
        });
    }
    let name = CString::new("postfix").expect("static name");
    // SAFETY: getpwnam with a valid C string; the result is read immediately
    // at startup, before any other thread calls getpw*.
    let entry = unsafe { libc::getpwnam(name.as_ptr()) };
    if entry.is_null() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no postfix user for the submission policy service",
        ));
    }
    // SAFETY: non-null pointer returned by getpwnam above.
    Ok(unsafe { (*entry).pw_uid })
}

/// Bind `OCEANMAIL_SUBMISSION_POLICY_SOCKET`. The path must be absolute; a
/// stale socket from an earlier run is replaced, any other file is refused.
/// The socket is made group read/write (mode 0660) so Postfix can connect
/// through a directory whose group is `postfix`.
pub fn bind_policy_socket(path: &Path) -> io::Result<UnixListener> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "submission policy socket path must be absolute",
        ));
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(path)?,
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "submission policy socket path exists and is not a socket",
            ))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))?;
    Ok(listener)
}

fn valid_queue_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 32 && value.bytes().all(|c| c.is_ascii_alphanumeric())
}

#[derive(Debug, PartialEq, Eq)]
pub struct SubmissionRecord {
    pub queue_id: String,
    pub account_id: String,
    pub sasl_method: Option<String>,
}

/// The record a policy request yields, if any. Only end-of-message requests
/// from authenticated clients with a well-formed queue id and login count.
pub fn record_from_request(attributes: &HashMap<String, String>) -> Option<SubmissionRecord> {
    let get = |name: &str| attributes.get(name).map(String::as_str).unwrap_or("");
    if get("request") != "smtpd_access_policy" || get("protocol_state") != "END-OF-MESSAGE" {
        return None;
    }
    let queue_id = get("queue_id");
    let AccountId(account_id) = get("sasl_username").into();
    if !valid_queue_id(queue_id) || !valid_account_id(&account_id) {
        return None;
    }
    let method = get("sasl_method");
    let sasl_method = (!method.is_empty()
        && method.len() <= 32
        && method
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    .then(|| method.to_string());
    Some(SubmissionRecord {
        queue_id: queue_id.to_string(),
        account_id,
        sasl_method,
    })
}

/// What the policy service answers for a request (ADR-015 §5). A request
/// authenticated as an account whose departure time is at or before `now`
/// is refused, at any protocol state, departed-in-grace or past grace alike.
/// A departure that cannot be read is `DUNNO` there. Then, at `RCPT`, a
/// recipient whose account here (in `local_domains`) has left this Station
/// is refused (owner ruling Q75, station #725), and one that cannot be
/// checked is deferred. In the sender restrictions
/// ([`crate::sending_grants::SENDER_POLICY_CONTEXT`]), a sender the login
/// has a grant for is `OK` (station #770). Everything else is `DUNNO`.
#[derive(Debug, PartialEq, Eq)]
pub enum PolicyDecision {
    Dunno,
    PermitGrantedSender,
    RejectDeparted,
    RejectRecipientDeparted,
    DeferRecipientUnchecked,
}

impl PolicyDecision {
    /// The policy answer line, without the blank line that ends it.
    pub fn action(&self) -> &'static str {
        match self {
            PolicyDecision::Dunno => "action=DUNNO",
            PolicyDecision::PermitGrantedSender => "action=OK",
            PolicyDecision::RejectDeparted => DEPARTED_ACTION,
            PolicyDecision::RejectRecipientDeparted => RECIPIENT_DEPARTED_ACTION,
            PolicyDecision::DeferRecipientUnchecked => RECIPIENT_UNCHECKED_ACTION,
        }
    }
}

/// As [`decide_for`] with no local domain: the sender check only.
pub fn decide(db: &Path, attributes: &HashMap<String, String>, now: i64) -> PolicyDecision {
    decide_for(db, &BTreeSet::new(), attributes, now)
}

pub fn decide_for(
    db: &Path,
    local_domains: &BTreeSet<String>,
    attributes: &HashMap<String, String>,
    now: i64,
) -> PolicyDecision {
    if attributes.get("request").map(String::as_str) != Some("smtpd_access_policy") {
        return PolicyDecision::Dunno;
    }
    let sender = decide_sender(db, attributes, now);
    if sender != PolicyDecision::Dunno {
        return sender;
    }
    let get = |name: &str| attributes.get(name).map(String::as_str).unwrap_or("");
    if get("policy_context") == crate::sending_grants::SENDER_POLICY_CONTEXT {
        // The sender restrictions only: never the recipient checks below,
        // and an `OK` nowhere else. A grant that cannot be read is DUNNO,
        // so Postfix's own login check decides (fails closed).
        let accounts = crate::sending_grants::LocalAccounts {
            domains: local_domains,
            system: crate::sending_grants::system_account,
        };
        return match crate::sending_grants::sender_granted(
            db,
            accounts,
            &AccountId::from(get("sasl_username")).0,
            get("sender"),
        ) {
            Ok(true) => PolicyDecision::PermitGrantedSender,
            _ => PolicyDecision::Dunno,
        };
    }
    if get("protocol_state") != "RCPT" {
        return PolicyDecision::Dunno;
    }
    let Some(account) = recipient_account(get("recipient"), local_domains) else {
        return PolicyDecision::Dunno;
    };
    match departed_among(db, &BTreeSet::from([account]), now) {
        Ok(departed) if departed.is_empty() => PolicyDecision::Dunno,
        Ok(_) => PolicyDecision::RejectRecipientDeparted,
        Err(_) => PolicyDecision::DeferRecipientUnchecked,
    }
}

fn decide_sender(db: &Path, attributes: &HashMap<String, String>, now: i64) -> PolicyDecision {
    let AccountId(account) = attributes
        .get("sasl_username")
        .map(String::as_str)
        .unwrap_or("")
        .into();
    if attributes.get("request").map(String::as_str) != Some("smtpd_access_policy")
        || !valid_account_id(&account)
    {
        return PolicyDecision::Dunno;
    }
    match read_departure_only(db, &account) {
        Ok(Some(departure)) if departure.departed(now) => PolicyDecision::RejectDeparted,
        _ => PolicyDecision::Dunno,
    }
}

/// Read an account's departure without creating anything: no write
/// transaction per submitted message. A database without the departure
/// table has no departures, and the error reads as `DUNNO`.
fn read_departure_only(
    db: &Path,
    account: &str,
) -> rusqlite::Result<Option<crate::account_grants::Departure>> {
    let connection = Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    read_departure(&connection, account)
}

pub fn store_record(db: &Path, record: &SubmissionRecord, now: i64) -> rusqlite::Result<()> {
    let mut connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_submission_schema(&connection)?;
    crate::account_grants::normalize_account_ids(&mut connection)?;
    connection.execute(
        "INSERT INTO observed_submission_accounts(queue_id, account_id, sasl_method, observed_at_unix)\n\
         VALUES (?1, ?2, ?3, ?4)",
        params![record.queue_id, record.account_id, record.sasl_method, now],
    )?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SubmissionBinding {
    pub account_id: String,
    pub sasl_method: Option<String>,
    pub observed_at_unix: i64,
    pub evidence_source: &'static str,
}

fn table_present(connection: &Connection, table: &str) -> rusqlite::Result<bool> {
    Ok(connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The account that submitted an observed outbound job, or None when Postfix
/// reported none, or reported more than one account for that queue id in the
/// window (queue ids can be reused; ambiguity binds nothing).
pub fn submission_binding(
    connection: &Connection,
    observation_id: &str,
) -> rusqlite::Result<Option<SubmissionBinding>> {
    if !table_present(connection, "observed_submission_accounts")?
        || !table_present(connection, "observed_outbound_jobs")?
    {
        return Ok(None);
    }
    let job: Option<(String, i64)> = connection
        .query_row(
            "SELECT queue_id, arrival_time_unix FROM observed_outbound_jobs WHERE observation_id = ?1",
            params![observation_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((queue_id, arrival)) = job else {
        return Ok(None);
    };
    let mut statement = connection.prepare(
        // `lower()`: a row stored before account ids were lowercased (#894)
        // binds in the spelling the account routes use.
        "SELECT lower(account_id), sasl_method, observed_at_unix FROM observed_submission_accounts\n\
         WHERE queue_id = ?1 AND observed_at_unix BETWEEN ?2 AND ?3\n\
         ORDER BY observed_at_unix, record_id",
    )?;
    let rows = statement
        .query_map(
            params![
                queue_id,
                arrival - WINDOW_BEFORE_ARRIVAL,
                arrival + WINDOW_AFTER_ARRIVAL
            ],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let Some(first) = rows.first() else {
        return Ok(None);
    };
    if rows.iter().any(|row| row.0 != first.0) {
        return Ok(None);
    }
    // Queue ids can be reused: a record that also falls inside another
    // observed queue file's window could belong to either job. Bind nothing.
    for row in &rows {
        let jobs: i64 = connection.query_row(
            "SELECT COUNT(*) FROM observed_outbound_jobs\n\
             WHERE queue_id = ?1 AND ?2 BETWEEN arrival_time_unix - ?3 AND arrival_time_unix + ?4",
            params![queue_id, row.2, WINDOW_BEFORE_ARRIVAL, WINDOW_AFTER_ARRIVAL],
            |r| r.get(0),
        )?;
        if jobs != 1 {
            return Ok(None);
        }
    }
    Ok(Some(SubmissionBinding {
        account_id: first.0.clone(),
        sasl_method: first.1.clone(),
        observed_at_unix: first.2,
        evidence_source: EVIDENCE_SOURCE,
    }))
}

/// Observation ids bound to `account_id`, newest first.
pub fn observations_for_account(
    connection: &Connection,
    account_id: &str,
    limit: usize,
) -> rusqlite::Result<Vec<String>> {
    if !table_present(connection, "observed_submission_accounts")?
        || !table_present(connection, "observed_outbound_jobs")?
    {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare(
        "SELECT DISTINCT j.observation_id, j.first_seen_at_unix\n\
         FROM observed_outbound_jobs j JOIN observed_submission_accounts s\n\
           ON s.queue_id = j.queue_id\n\
          AND s.observed_at_unix BETWEEN j.arrival_time_unix - ?2 AND j.arrival_time_unix + ?3\n\
         WHERE lower(s.account_id) = ?1\n\
         ORDER BY j.first_seen_at_unix DESC, j.observation_id DESC",
    )?;
    let candidates = statement
        .query_map(
            params![account_id, WINDOW_BEFORE_ARRIVAL, WINDOW_AFTER_ARRIVAL],
            |row| row.get::<_, String>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    let mut bound = Vec::new();
    for observation_id in candidates {
        if bound.len() >= limit {
            break;
        }
        // Drop ambiguous jobs: the binding must name exactly this account.
        if submission_binding(connection, &observation_id)?
            .is_some_and(|b| b.account_id == account_id)
        {
            bound.push(observation_id);
        }
    }
    Ok(bound)
}

// ---------------------------------------------------------------- policy server

/// Read one policy request (attributes up to an empty line). `Ok(None)` at a
/// clean end of stream.
async fn read_request<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> io::Result<Option<HashMap<String, String>>> {
    let mut attributes = HashMap::new();
    let mut seen_any = false;
    loop {
        let mut line = Vec::new();
        let read = tokio::time::timeout(IDLE_TIMEOUT, async {
            let mut limited = (&mut *reader).take(MAX_LINE as u64 + 1);
            limited.read_until(b'\n', &mut line).await
        })
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "policy client idle"))??;
        if read == 0 {
            return if seen_any {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated request",
                ))
            } else {
                Ok(None)
            };
        }
        if line.len() > MAX_LINE || !line.ends_with(b"\n") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "policy line too long",
            ));
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.trim_end_matches(['\r', '\n']);
        if text.is_empty() {
            if seen_any {
                return Ok(Some(attributes));
            }
            continue;
        }
        seen_any = true;
        if attributes.len() >= MAX_ATTRIBUTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "too many attributes",
            ));
        }
        if let Some((name, value)) = text.split_once('=') {
            attributes.insert(name.to_string(), value.to_string());
        }
    }
}

async fn serve_connection(
    stream: UnixStream,
    db_path: PathBuf,
    local_domains: std::sync::Arc<BTreeSet<String>>,
) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(attributes) = read_request(&mut reader).await? {
        let db = db_path.clone();
        let decision = {
            let attributes = attributes.clone();
            let local = local_domains.clone();
            tokio::task::spawn_blocking(move || {
                decide_for(&db, &local, &attributes, crate::now_unix())
            })
            .await
            .unwrap_or(PolicyDecision::Dunno)
        };
        if decision != PolicyDecision::Dunno {
            // Refused or deferred mail is not queued (a refused recipient
            // is not queued for that recipient), so there is nothing to
            // bind. A granted sender is answered in the sender
            // restrictions, never at end of data, so its binding is still
            // recorded there.
            reader
                .get_mut()
                .write_all(format!("{}\n\n", decision.action()).as_bytes())
                .await?;
            continue;
        }
        if let Some(record) = record_from_request(&attributes) {
            let db = db_path.clone();
            let stored =
                tokio::task::spawn_blocking(move || store_record(&db, &record, crate::now_unix()))
                    .await;
            if !matches!(stored, Ok(Ok(()))) {
                // Mail flow must not depend on the Station: still DUNNO.
                eprintln!("submission policy: could not record a submission account");
            }
        }
        reader.get_mut().write_all(b"action=DUNNO\n\n").await?;
    }
    Ok(())
}

/// Accept loop for the Postfix policy service. Connections whose peer uid
/// is not `allowed_uid` are closed unanswered.
/// `local_domains`: this Station's own mail domains, for the recipient
/// check (station #725); empty turns that check off.
pub async fn serve_policy(
    listener: UnixListener,
    allowed_uid: u32,
    db_path: PathBuf,
    local_domains: BTreeSet<String>,
) {
    let local_domains = std::sync::Arc::new(local_domains);
    loop {
        match listener.accept().await {
            Ok((stream, _)) => {
                if !stream
                    .peer_cred()
                    .is_ok_and(|cred| cred.uid() == allowed_uid)
                {
                    eprintln!("submission policy: refused a connection from a non-Postfix uid");
                    continue;
                }
                let db = db_path.clone();
                let local = local_domains.clone();
                tokio::spawn(async move {
                    let _ = serve_connection(stream, db, local).await;
                });
            }
            Err(err) => {
                eprintln!("submission policy listener: {err}");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_db() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("om-submission-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.sqlite3")
    }

    fn attrs(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn eom(queue_id: &str, user: &str) -> HashMap<String, String> {
        attrs(&[
            ("request", "smtpd_access_policy"),
            ("protocol_state", "END-OF-MESSAGE"),
            ("queue_id", queue_id),
            ("sasl_method", "PLAIN"),
            ("sasl_username", user),
        ])
    }

    fn job_db(queue_id: &str, arrival: i64) -> (PathBuf, Connection) {
        let db = temp_db();
        let connection = Connection::open(&db).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE observed_outbound_jobs (observation_id TEXT PRIMARY KEY, queue_id TEXT,\n\
                   arrival_time_unix INTEGER, first_seen_at_unix INTEGER);",
            )
            .unwrap();
        initialize_submission_schema(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO observed_outbound_jobs VALUES (?1, ?2, ?3, ?3)",
                params![
                    format!("st:postfix:{queue_id}:{arrival}"),
                    queue_id,
                    arrival
                ],
            )
            .unwrap();
        (db, connection)
    }

    #[test]
    fn only_authenticated_end_of_message_requests_record() {
        assert_eq!(
            record_from_request(&eom("4ABCDEF", "alice@boat.example")),
            Some(SubmissionRecord {
                queue_id: "4ABCDEF".into(),
                account_id: "alice@boat.example".into(),
                sasl_method: Some("PLAIN".into()),
            })
        );
        // The login is recorded in the spelling the account routes read.
        let mixed = record_from_request(&eom("4ABCDEF", "Alice")).unwrap();
        assert_eq!(mixed.account_id, "alice");
        let mut rcpt = eom("4ABCDEF", "alice");
        rcpt.insert("protocol_state".into(), "RCPT".into());
        assert_eq!(record_from_request(&rcpt), None);
        assert_eq!(record_from_request(&eom("4ABCDEF", "")), None);
        assert_eq!(record_from_request(&eom("", "alice")), None);
        assert_eq!(record_from_request(&eom("4AB/../x", "alice")), None);
        assert_eq!(record_from_request(&eom("4ABCDEF", "a b")), None);
        let mut other = eom("4ABCDEF", "alice");
        other.insert("request".into(), "something_else".into());
        assert_eq!(record_from_request(&other), None);
    }

    #[test]
    fn binding_needs_a_matching_row_inside_the_window() {
        let (db, connection) = job_db("Q1", 1_000_000);
        let obs = "st:postfix:Q1:1000000";
        assert_eq!(submission_binding(&connection, obs).unwrap(), None);
        // Too old to belong to this queue file.
        let rec = |user: &str| SubmissionRecord {
            queue_id: "Q1".into(),
            account_id: user.into(),
            sasl_method: None,
        };
        store_record(&db, &rec("old"), 1_000_000 - 301).unwrap();
        assert_eq!(submission_binding(&connection, obs).unwrap(), None);
        store_record(&db, &rec("alice"), 1_000_010).unwrap();
        let binding = submission_binding(&connection, obs).unwrap().unwrap();
        assert_eq!(binding.account_id, "alice");
        assert_eq!(binding.evidence_source, EVIDENCE_SOURCE);
        assert_eq!(
            observations_for_account(&connection, "alice", 10).unwrap(),
            vec![obs.to_string()]
        );
        assert!(observations_for_account(&connection, "old", 10)
            .unwrap()
            .is_empty());
    }

    /// #894 review (Codex, Adama): a row stored as `Alice` before account
    /// ids were lowercased still binds as `alice`, on a read-only open
    /// before any migration, and is respelled, not dropped, at the next
    /// write.
    #[test]
    fn a_row_stored_in_another_case_still_binds_as_lowercase() {
        let (db, connection) = job_db("Q9", 1_000_000);
        let obs = "st:postfix:Q9:1000000";
        initialize_submission_schema(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO observed_submission_accounts(queue_id, account_id, sasl_method, observed_at_unix) \
                 VALUES ('Q9', 'Alice', 'PLAIN', 1000010)",
                [],
            )
            .unwrap();
        let read_only =
            Connection::open_with_flags(&db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let bound = |c: &Connection| submission_binding(c, obs).unwrap().unwrap().account_id;
        assert_eq!(bound(&read_only), "alice");
        assert_eq!(
            observations_for_account(&read_only, "alice", 10).unwrap(),
            vec![obs.to_string()]
        );
        // The next write respells it; the evidence row stays.
        let other = SubmissionRecord {
            queue_id: "Q8".into(),
            account_id: "bob".into(),
            sasl_method: None,
        };
        store_record(&db, &other, 5).unwrap();
        let stored: Vec<String> = connection
            .prepare("SELECT account_id FROM observed_submission_accounts ORDER BY record_id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(stored, ["alice", "bob"]);
        assert_eq!(bound(&connection), "alice");
    }

    #[test]
    fn two_accounts_for_one_queue_file_bind_nothing() {
        let (db, connection) = job_db("Q2", 2_000_000);
        let obs = "st:postfix:Q2:2000000";
        for user in ["alice", "bob"] {
            store_record(
                &db,
                &SubmissionRecord {
                    queue_id: "Q2".into(),
                    account_id: user.into(),
                    sasl_method: None,
                },
                2_000_005,
            )
            .unwrap();
        }
        assert_eq!(submission_binding(&connection, obs).unwrap(), None);
        assert!(observations_for_account(&connection, "alice", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_record_that_fits_two_queue_files_binds_neither() {
        // Queue id reuse: an unauthenticated job and Alice's job share Q3.
        let (db, connection) = job_db("Q3", 1_000_000);
        connection
            .execute(
                "INSERT INTO observed_outbound_jobs VALUES ('st:postfix:Q3:1000060', 'Q3', 1000060, 1000060)",
                [],
            )
            .unwrap();
        store_record(
            &db,
            &SubmissionRecord {
                queue_id: "Q3".into(),
                account_id: "alice".into(),
                sasl_method: None,
            },
            1_000_061,
        )
        .unwrap();
        assert_eq!(
            submission_binding(&connection, "st:postfix:Q3:1000000").unwrap(),
            None
        );
        assert_eq!(
            submission_binding(&connection, "st:postfix:Q3:1000060").unwrap(),
            None
        );
        assert!(observations_for_account(&connection, "alice", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn policy_socket_must_be_absolute_and_never_replaces_a_regular_file() {
        let dir = temp_db().parent().unwrap().to_path_buf();
        assert!(bind_policy_socket(Path::new("relative.sock")).is_err());
        let file = dir.join("not-a-socket");
        std::fs::write(&file, b"x").unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            assert!(bind_policy_socket(&file).is_err());
            let sock = dir.join("policy.sock");
            drop(bind_policy_socket(&sock).unwrap());
            // A stale socket from an earlier run is replaced.
            let _listener = bind_policy_socket(&sock).unwrap();
            let mode = std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o660);
        });
        assert_eq!(std::fs::read(&file).unwrap(), b"x");
    }

    #[tokio::test]
    async fn policy_server_records_and_always_answers_dunno() {
        let db = temp_db();
        let sock = db.parent().unwrap().join("policy.sock");
        let me = unsafe { libc::geteuid() };
        tokio::spawn(serve_policy(
            bind_policy_socket(&sock).unwrap(),
            me,
            db.clone(),
            BTreeSet::new(),
        ));
        let mut client = UnixStream::connect(&sock).await.unwrap();
        // Two requests on one connection, as Postfix reuses connections.
        let requests = "request=smtpd_access_policy\nprotocol_state=RCPT\nqueue_id=\nsasl_username=alice\n\n\
                        request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4XYZ\nsasl_method=PLAIN\nsasl_username=alice\nsize=1234\n\n";
        client.write_all(requests.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 64];
        let mut got = Vec::new();
        while got.len() < 28 {
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, b"action=DUNNO\n\naction=DUNNO\n\n");
        drop(client);
        let connection = Connection::open(&db).unwrap();
        let rows: Vec<(String, String)> = connection
            .prepare("SELECT queue_id, account_id FROM observed_submission_accounts")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![("4XYZ".to_string(), "alice".to_string())]);
    }

    const DAY: i64 = 86_400;

    /// A departure row for `account` at `at`, with `grace_days` of grace.
    fn depart(db: &Path, account: &str, at: i64, grace_days: i64) {
        let connection = Connection::open(db).unwrap();
        crate::account_grants::initialize_account_grant_schema(&connection).unwrap();
        connection
            .execute(
                "INSERT INTO account_departures(account_id, departure_at_unix, grace_days,\n\
                   short_grace_confirmed_at_unix, set_by, set_at_unix) VALUES (?1, ?2, ?3, NULL, 'admin', 0)",
                params![account, at, grace_days],
            )
            .unwrap();
    }

    #[test]
    fn departed_accounts_are_refused_in_grace_and_after_it() {
        let db = temp_db();
        let now = 1_800_000_000;
        depart(&db, "leaving", now + DAY, 30); // not yet departed
        depart(&db, "ingrace", now - DAY, 30); // departed, grace runs
        depart(&db, "purged", now - 40 * DAY, 30); // past grace (purge due)
        depart(&db, "justnow", now, 30); // departure time is now
        let decide_for = |user: &str| decide(&db, &eom("4XYZ", user), now);
        assert_eq!(decide_for("active"), PolicyDecision::Dunno);
        assert_eq!(decide_for("leaving"), PolicyDecision::Dunno);
        assert_eq!(decide_for("ingrace"), PolicyDecision::RejectDeparted);
        assert_eq!(decide_for("purged"), PolicyDecision::RejectDeparted);
        assert_eq!(decide_for("justnow"), PolicyDecision::RejectDeparted);
        // Also refused if Postfix asks at another protocol state (e.g. RCPT).
        let rcpt = attrs(&[
            ("request", "smtpd_access_policy"),
            ("protocol_state", "RCPT"),
            ("sasl_username", "ingrace"),
        ]);
        assert_eq!(decide(&db, &rcpt, now), PolicyDecision::RejectDeparted);
        // Unauthenticated or malformed requests are never refused here.
        let anon = attrs(&[
            ("request", "smtpd_access_policy"),
            ("protocol_state", "END-OF-MESSAGE"),
            ("queue_id", "4XYZ"),
        ]);
        assert_eq!(decide(&db, &anon, now), PolicyDecision::Dunno);
        let mut other = eom("4XYZ", "ingrace");
        other.insert("request".into(), "something_else".into());
        assert_eq!(decide(&db, &other, now), PolicyDecision::Dunno);
    }

    #[test]
    fn an_unreadable_departure_is_dunno() {
        let dir = temp_db().parent().unwrap().join("not-a-db");
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            decide(&dir, &eom("4XYZ", "ingrace"), 1_800_000_000),
            PolicyDecision::Dunno
        );
    }

    #[test]
    fn departure_leaves_earlier_bindings_in_place() {
        // AC 2: mail queued before departure keeps its binding and stays in
        // the queue; departure only refuses new submissions.
        let (db, connection) = job_db("5ABC", 1_000);
        store_record(
            &db,
            &record_from_request(&eom("5ABC", "alice")).unwrap(),
            1_010,
        )
        .unwrap();
        depart(&db, "alice", 1_100, 30);
        assert_eq!(
            decide(&db, &eom("6DEF", "alice"), 1_200),
            PolicyDecision::RejectDeparted
        );
        let binding = submission_binding(&connection, "st:postfix:5ABC:1000")
            .unwrap()
            .unwrap();
        assert_eq!(binding.account_id, "alice");
        let jobs: i64 = connection
            .query_row("SELECT COUNT(*) FROM observed_outbound_jobs", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(jobs, 1);
    }

    #[tokio::test]
    async fn policy_server_refuses_a_departed_account_and_records_nothing() {
        let db = temp_db();
        depart(&db, "gone", crate::now_unix() - DAY, 30);
        let sock = db.parent().unwrap().join("policy.sock");
        let me = unsafe { libc::geteuid() };
        tokio::spawn(serve_policy(
            bind_policy_socket(&sock).unwrap(),
            me,
            db.clone(),
            BTreeSet::new(),
        ));
        let mut client = UnixStream::connect(&sock).await.unwrap();
        let requests = "request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4AAA\nsasl_method=PLAIN\nsasl_username=gone\n\n\
                        request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4BBB\nsasl_method=PLAIN\nsasl_username=alice\n\n";
        client.write_all(requests.as_bytes()).await.unwrap();
        let expected = format!("{DEPARTED_ACTION}\n\naction=DUNNO\n\n");
        let mut buf = vec![0u8; 256];
        let mut got = Vec::new();
        while got.len() < expected.len() {
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(String::from_utf8(got).unwrap(), expected);
        drop(client);
        let connection = Connection::open(&db).unwrap();
        let rows: Vec<(String, String)> = connection
            .prepare("SELECT queue_id, account_id FROM observed_submission_accounts")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(rows, vec![("4BBB".to_string(), "alice".to_string())]);
    }

    /// Owner ruling Q75 (station #725) AC 2, 5, 6 and 7: same-Station mail
    /// to a person who has left. At RCPT, a recipient whose account here
    /// has passed its departure time is refused with a text that says so,
    /// to the second; others in the same message are not; another domain
    /// is relay traffic and is not checked; a restore lifts the refusal;
    /// a departure that cannot be read defers the recipient.
    #[test]
    fn recipient_who_has_left_is_refused_at_rcpt() {
        use PolicyDecision::*;
        let db = temp_db();
        depart(&db, "bob", 1_000, 7);
        let local = BTreeSet::from(["b.test".to_string()]);
        let rcpt = |user: &str, to: &str| {
            HashMap::from([
                ("request".to_string(), "smtpd_access_policy".to_string()),
                ("protocol_state".to_string(), "RCPT".to_string()),
                ("sasl_username".to_string(), user.to_string()),
                ("recipient".to_string(), to.to_string()),
            ])
        };
        let at = |to: &str, now| decide_for(&db, &local, &rcpt("alice", to), now);
        assert_eq!(at("bob@b.test", 999), Dunno, "one second before");
        assert_eq!(at("bob@b.test", 1_000), RejectRecipientDeparted);
        assert_eq!(at("Bob+news@B.test", 1_001), RejectRecipientDeparted);
        assert_eq!(at("carol@b.test", 1_001), Dunno);
        assert_eq!(at("bob@c.test", 1_001), Dunno, "relay: not checked");
        assert_eq!(
            RejectRecipientDeparted.action(),
            "action=550 5.2.1 This person has left this Station and no longer gets mail here"
        );
        // Without a local domain the recipient check is off.
        assert_eq!(
            decide_for(&db, &BTreeSet::new(), &rcpt("alice", "bob@b.test"), 1_001),
            Dunno
        );
        // A sender who has left is refused first, whoever the recipient.
        depart(&db, "erin", 1_000, 7);
        assert_eq!(
            decide_for(&db, &local, &rcpt("erin", "carol@b.test"), 1_001),
            RejectDeparted
        );
        // End of data carries no recipient check.
        let mut eom = rcpt("alice", "bob@b.test");
        eom.insert("protocol_state".into(), "END-OF-MESSAGE".into());
        assert_eq!(decide_for(&db, &local, &eom, 1_001), Dunno);
        // A restore removes the departure: bob gets mail again.
        crate::account_grants::restore_departure(&db, "bob", "admin", 2_000).unwrap();
        assert_eq!(at("bob@b.test", 2_001), Dunno);
        // Departures that cannot be read: a local recipient is deferred,
        // never delivered unchecked; relay traffic is not held up.
        let dir = db.parent().unwrap().join("not-a-db");
        std::fs::create_dir(&dir).unwrap();
        let unreadable = |to: &str| decide_for(&dir, &local, &rcpt("alice", to), 1_001);
        assert_eq!(unreadable("bob@b.test"), DeferRecipientUnchecked);
        assert_eq!(
            DeferRecipientUnchecked.action(),
            "action=451 4.3.0 Cannot check this recipient on this Station now; try again later"
        );
        assert_eq!(unreadable("bob@c.test"), Dunno);
    }

    #[test]
    fn station_conf_gives_the_mail_domain() {
        let conf = |t: &str| station_conf_mail_domain(t);
        assert_eq!(
            conf("grid_name=x\nmail_domain=B.Test\n").as_deref(),
            Some("b.test")
        );
        assert_eq!(conf("mail_domain=\"b.test.\"").as_deref(), Some("b.test"));
        assert_eq!(
            conf("mail_domain=a.test\nmail_domain=b.test").as_deref(),
            Some("b.test"),
            "the last line wins"
        );
        assert_eq!(conf("grid_name=x\n"), None);
        assert_eq!(conf("mail_domain=\n"), None);
        assert_eq!(conf("mail_domain=b test"), None);
        // Codex P2 on #773: localhost is a local delivery domain too.
        assert_eq!(
            submission_local_domains("mail_domain=b.test\n"),
            BTreeSet::from(["b.test".to_string(), "localhost".to_string()])
        );
        assert!(submission_local_domains("grid_name=x\n").is_empty());
        let local = submission_local_domains("mail_domain=b.test\n");
        assert_eq!(
            recipient_account("Bob@LocalHost", &local).as_deref(),
            Some("bob")
        );
    }

    /// Station #725 over the socket: a refused recipient gets the text, and
    /// nothing is recorded for it.
    #[tokio::test]
    async fn policy_server_refuses_a_recipient_who_has_left() {
        let db = temp_db();
        depart(&db, "bob", crate::now_unix() - 1, 7);
        let sock = db.parent().unwrap().join("policy.sock");
        let me = unsafe { libc::geteuid() };
        tokio::spawn(serve_policy(
            bind_policy_socket(&sock).unwrap(),
            me,
            db.clone(),
            BTreeSet::from(["b.test".to_string()]),
        ));
        let mut client = UnixStream::connect(&sock).await.unwrap();
        let requests = "request=smtpd_access_policy\nprotocol_state=RCPT\nqueue_id=\nsasl_username=alice\nrecipient=bob@b.test\n\n\
                        request=smtpd_access_policy\nprotocol_state=RCPT\nqueue_id=\nsasl_username=alice\nrecipient=carol@b.test\n\n";
        client.write_all(requests.as_bytes()).await.unwrap();
        let want = format!("{RECIPIENT_DEPARTED_ACTION}\n\naction=DUNNO\n\n");
        let mut buf = vec![0u8; 256];
        let mut got = Vec::new();
        while got.len() < want.len() {
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(String::from_utf8(got).unwrap(), want);
    }

    #[tokio::test]
    async fn policy_server_refuses_other_uids_unanswered() {
        let db = temp_db();
        let sock = db.parent().unwrap().join("policy.sock");
        let other = unsafe { libc::geteuid() }.wrapping_add(1);
        tokio::spawn(serve_policy(
            bind_policy_socket(&sock).unwrap(),
            other,
            db.clone(),
            BTreeSet::new(),
        ));
        let mut client = UnixStream::connect(&sock).await.unwrap();
        let _ = client
            .write_all(b"request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4XYZ\nsasl_username=mallory\n\n")
            .await;
        let mut buf = Vec::new();
        let _ = client.read_to_end(&mut buf).await;
        assert!(buf.is_empty());
        let connection = Connection::open(&db).unwrap();
        initialize_submission_schema(&connection).unwrap();
        let count: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM observed_submission_accounts",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }
}
