//! ADR-013 §5: which mail account submitted each outbound message.
//!
//! Postfix tells the Station through its policy delegation protocol
//! (`check_policy_service` in `smtpd_end_of_data_restrictions`). At
//! END-OF-MESSAGE the request carries the queue id and, when the client
//! authenticated with SMTP AUTH, the `sasl_username`. The Station records that
//! pair and always answers `action=DUNNO`: this recorder never accepts,
//! rejects or delays mail. Configure Postfix with `default_action=DUNNO` so
//! mail still flows while the Station is down (docs/STATION_STATUS_API.md).
//!
//! Evidence rules: a binding is only what Postfix reported at end of data.
//! A message with no row, or with rows naming more than one account inside
//! the matching window, has no binding and never shows in an account view.
use crate::account_grants::valid_account_id;
use rusqlite::{params, Connection, OptionalExtension};
use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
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

/// `OCEANMAIL_SUBMISSION_POLICY_ADDR`, e.g. `127.0.0.1:10041`. Loopback only.
pub fn parse_policy_addr(value: &str) -> io::Result<SocketAddr> {
    let addr: SocketAddr = value.parse().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid submission policy address",
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "submission policy address must be loopback",
        ));
    }
    Ok(addr)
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

// ---------------------------------------------------------------- policy server

/// Read one policy request (attributes up to an empty line). `Ok(None)` at a
/// clean end of stream.
async fn read_request(
    reader: &mut BufReader<TcpStream>,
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

async fn serve_connection(stream: TcpStream, db_path: PathBuf) -> io::Result<()> {
    let mut reader = BufReader::new(stream);
    while let Some(attributes) = read_request(&mut reader).await? {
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

/// Accept loop for the Postfix policy service. Runs until the listener fails.
pub async fn serve_policy(listener: TcpListener, db_path: PathBuf) {
    loop {
        match listener.accept().await {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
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
    fn non_loopback_policy_address_is_refused() {
        assert!(parse_policy_addr("127.0.0.1:10041").is_ok());
        assert!(parse_policy_addr("[::1]:10041").is_ok());
        assert!(parse_policy_addr("0.0.0.0:10041").is_err());
        assert!(parse_policy_addr("192.168.1.5:10041").is_err());
    }

    #[tokio::test]
    async fn policy_server_records_and_always_answers_dunno() {
        let db = temp_db();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve_policy(listener, db.clone()));
        let mut client = TcpStream::connect(addr).await.unwrap();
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
}
