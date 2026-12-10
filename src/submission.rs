//! ADR-013 §5: which mail account submitted each outbound message.
//!
//! Postfix tells the Station through its policy delegation protocol
//! (`check_policy_service` in `smtpd_end_of_data_restrictions`). At
//! END-OF-MESSAGE the request carries the queue id and, when the client
//! authenticated with SMTP AUTH, the `sasl_username`. The Station records that
//! pair and answers `action=DUNNO`: the recorder itself never accepts,
//! rejects or delays mail. Configure Postfix with `default_action=DUNNO` so
//! mail still flows while the Station is down (docs/STATION_STATUS_API.md).
//!
//! ADR-015 §5 (station #140): the one refusal. Once an account's departure
//! time has passed, a request whose `sasl_username` is that account gets a
//! permanent `550 5.7.1` answer, so Postfix refuses the new message; nothing
//! is recorded for it. That holds during grace and after grace ends. Mail
//! already in the Postfix queue is not touched: this service only answers
//! policy requests for new submissions. When the departure record cannot be
//! read the answer stays DUNNO, like a stopped Station, and is logged.
//!
//! Only Postfix may write: the service listens on a Unix socket and accepts a
//! connection only when the kernel-reported peer uid is the Postfix user. A
//! loopback TCP port would let any local process forge bindings.
//!
//! Evidence rules: a binding is only what Postfix reported at end of data.
//! A message with no row, with rows naming more than one account, or whose
//! row could also belong to another observed queue file with the same queue
//! id, has no binding and never shows in an account view.
use crate::account_grants::{load_departure, valid_account_id};
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::HashMap,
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
const WINDOW_BEFORE_ARRIVAL: i64 = 300;
/// ...and no later than this after it (slow uploads over a thin link).
const WINDOW_AFTER_ARRIVAL: i64 = 3600;
/// Answer to a departed account's submission (ADR-015 §5). Permanent, so the
/// client does not retry; the text names the reason without account details.
pub const DEPARTED_ACTION: &str =
    "550 5.7.1 This account has left this Station and can no longer send mail from it";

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
    let account_id = get("sasl_username");
    if !valid_queue_id(queue_id) || !valid_account_id(account_id) {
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
        account_id: account_id.to_string(),
        sasl_method,
    })
}

pub fn store_record(db: &Path, record: &SubmissionRecord, now: i64) -> rusqlite::Result<()> {
    let connection = Connection::open(db)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    initialize_submission_schema(&connection)?;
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
        "SELECT account_id, sasl_method, observed_at_unix FROM observed_submission_accounts\n\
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
         WHERE s.account_id = ?1\n\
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

// ---------------------------------------------------------------- departure

/// The policy answer to a request, as Postfix reads it after `action=`.
#[derive(Debug, PartialEq, Eq)]
pub enum PolicyAnswer {
    /// No opinion: Postfix goes on with its other restrictions.
    Dunno,
    /// The authenticated account has departed (ADR-015 §5): refuse the mail.
    Departed,
}

impl PolicyAnswer {
    fn line(&self) -> String {
        match self {
            Self::Dunno => "action=DUNNO\n\n".to_string(),
            Self::Departed => format!("action={DEPARTED_ACTION}\n\n"),
        }
    }
}

/// True when `attributes` name an SMTP AUTH account whose departure time has
/// passed at `now`. Any protocol state counts, so an operator may also call
/// the service from `smtpd_recipient_restrictions` to refuse earlier.
/// Unauthenticated or malformed logins are not checked here.
pub fn submitter_departed(
    db: &Path,
    attributes: &HashMap<String, String>,
    now: i64,
) -> rusqlite::Result<bool> {
    let get = |name: &str| attributes.get(name).map(String::as_str).unwrap_or("");
    if get("request") != "smtpd_access_policy" {
        return Ok(false);
    }
    let account_id = get("sasl_username");
    if !valid_account_id(account_id) {
        return Ok(false);
    }
    Ok(load_departure(db, account_id)?.is_some_and(|d| d.departed(now)))
}

/// Decide one request at `now` and record it when it is a binding: a
/// departed account is refused and leaves no record; anything else is
/// recorded if it yields a record and answered DUNNO. Storage errors never
/// refuse mail.
pub fn answer_request(db: &Path, attributes: &HashMap<String, String>, now: i64) -> PolicyAnswer {
    match submitter_departed(db, attributes, now) {
        Ok(true) => return PolicyAnswer::Departed,
        Ok(false) => {}
        Err(_) => eprintln!("submission policy: could not read account departure"),
    }
    if let Some(record) = record_from_request(attributes) {
        if store_record(db, &record, now).is_err() {
            // Mail flow must not depend on the Station: still DUNNO.
            eprintln!("submission policy: could not record a submission account");
        }
    }
    PolicyAnswer::Dunno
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

async fn serve_connection(stream: UnixStream, db_path: PathBuf) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(attributes) = read_request(&mut reader).await? {
        let db = db_path.clone();
        let answer = tokio::task::spawn_blocking(move || {
            answer_request(&db, &attributes, crate::now_unix())
        })
        .await
        // A panicked worker must not refuse mail either.
        .unwrap_or(PolicyAnswer::Dunno);
        reader.get_mut().write_all(answer.line().as_bytes()).await?;
    }
    Ok(())
}

/// Accept loop for the Postfix policy service. Connections whose peer uid
/// is not `allowed_uid` are closed unanswered.
pub async fn serve_policy(listener: UnixListener, allowed_uid: u32, db_path: PathBuf) {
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
                tokio::spawn(async move {
                    let _ = serve_connection(stream, db).await;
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

    // ADR-015 §5 (#140). Clock injected: departure at T, grace 30 days.
    const T: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;

    fn depart(db: &Path, account: &str) {
        crate::account_grants::set_departure(db, account, T, Some(30), "admin-device", T - DAY)
            .unwrap();
    }

    fn records(db: &Path) -> Vec<(String, String)> {
        let connection = Connection::open(db).unwrap();
        initialize_submission_schema(&connection).unwrap();
        let rows = connection
            .prepare(
                "SELECT queue_id, account_id FROM observed_submission_accounts ORDER BY record_id",
            )
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn active_account_is_recorded_and_answered_dunno() {
        let db = temp_db();
        assert_eq!(
            answer_request(&db, &eom("4A1", "alice"), T),
            PolicyAnswer::Dunno
        );
        // A departure set for later does not refuse yet.
        depart(&db, "bob");
        assert_eq!(
            answer_request(&db, &eom("4A2", "bob"), T - 1),
            PolicyAnswer::Dunno
        );
        assert_eq!(
            records(&db),
            vec![("4A1".into(), "alice".into()), ("4A2".into(), "bob".into())]
        );
    }

    #[test]
    fn departed_account_in_grace_is_refused_permanently_and_not_recorded() {
        let db = temp_db();
        depart(&db, "alice");
        // From the departure second on, at end of data and at RCPT alike.
        for now in [T, T + DAY, T + 30 * DAY - 1] {
            assert_eq!(
                answer_request(&db, &eom("4B1", "alice"), now),
                PolicyAnswer::Departed
            );
        }
        let mut rcpt = eom("", "alice");
        rcpt.insert("protocol_state".into(), "RCPT".into());
        assert_eq!(answer_request(&db, &rcpt, T), PolicyAnswer::Departed);
        assert!(records(&db).is_empty());
        // Another account on the same Station is unaffected.
        assert_eq!(
            answer_request(&db, &eom("4B2", "bob"), T),
            PolicyAnswer::Dunno
        );
        let line = PolicyAnswer::Departed.line();
        assert!(line.starts_with("action=550 5.7.1 "), "{line}");
        assert!(line.ends_with("\n\n") && !line[..line.len() - 2].contains('\n'));
        assert!(!line.contains("alice"));
    }

    #[test]
    fn account_past_grace_is_still_refused() {
        // Grace over (the point where #138 purges): still refused. Purge
        // must keep this refusal when it removes the account's rows.
        let db = temp_db();
        depart(&db, "alice");
        let grace_end = crate::account_grants::load_departure(&db, "alice")
            .unwrap()
            .unwrap()
            .grace_ends_at_unix();
        for now in [grace_end, grace_end + 365 * DAY] {
            assert_eq!(
                answer_request(&db, &eom("4C1", "alice"), now),
                PolicyAnswer::Departed
            );
        }
        assert!(records(&db).is_empty());
    }

    #[test]
    fn mail_queued_before_departure_keeps_its_binding() {
        let (db, connection) = job_db("Q9", T - 60);
        assert_eq!(
            answer_request(&db, &eom("Q9", "alice"), T - 50),
            PolicyAnswer::Dunno
        );
        depart(&db, "alice");
        // A refused new submission after departure leaves the queued job,
        // its record and its binding as they were.
        assert_eq!(
            answer_request(&db, &eom("Q10", "alice"), T + 10),
            PolicyAnswer::Departed
        );
        assert_eq!(records(&db), vec![("Q9".into(), "alice".into())]);
        let binding = submission_binding(&connection, &format!("st:postfix:Q9:{}", T - 60))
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

    #[test]
    fn unauthenticated_and_malformed_requests_are_not_checked() {
        let db = temp_db();
        depart(&db, "alice");
        let mut no_auth = eom("4D1", "alice");
        no_auth.remove("sasl_username");
        assert_eq!(answer_request(&db, &no_auth, T), PolicyAnswer::Dunno);
        let mut other = eom("4D2", "alice");
        other.insert("request".into(), "something_else".into());
        assert_eq!(answer_request(&db, &other, T), PolicyAnswer::Dunno);
        assert!(records(&db).is_empty());
    }

    #[tokio::test]
    async fn policy_server_refuses_a_departed_account() {
        let db = temp_db();
        let sock = db.parent().unwrap().join("policy.sock");
        let me = unsafe { libc::geteuid() };
        tokio::spawn(serve_policy(
            bind_policy_socket(&sock).unwrap(),
            me,
            db.clone(),
        ));
        // The server reads the real clock: Carol departs at this second.
        let now = crate::now_unix();
        crate::account_grants::set_departure(&db, "carol", now, Some(30), "admin-device", now)
            .unwrap();
        let mut client = UnixStream::connect(&sock).await.unwrap();
        client
            .write_all(
                b"request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4E1\nsasl_method=PLAIN\nsasl_username=carol\n\n\
                  request=smtpd_access_policy\nprotocol_state=END-OF-MESSAGE\nqueue_id=4E2\nsasl_method=PLAIN\nsasl_username=dave\n\n",
            )
            .await
            .unwrap();
        let expected = format!("action={DEPARTED_ACTION}\n\naction=DUNNO\n\n");
        let mut got = Vec::new();
        let mut buf = vec![0u8; 256];
        while got.len() < expected.len() {
            let n = client.read(&mut buf).await.unwrap();
            assert!(n > 0);
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(String::from_utf8(got).unwrap(), expected);
        drop(client);
        assert_eq!(records(&db), vec![("4E2".into(), "dave".into())]);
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
