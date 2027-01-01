//! What a registered Station tells the Wharf and asks it: its sealing key,
//! the key directory, who joined or left the crew, and telemetry (station
//! #813; `docs/STATION_WHARF_CONTRACT.md` sections 4 and 5).

use super::{link, registered, waited, Answer, WharfClient, WharfError};
use crate::key_directory::{Added, KeyDirectory, SignedRecord};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::time::Duration;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use uuid::Uuid;

/// The wait after a `429` here without `Retry-After`. The contract names no
/// time.
pub const CONTROL_WAIT: Duration = Duration::from_secs(3600);
/// The longest wait a stored deadline may hold: the longest `Retry-After`
/// taken. A deadline further ahead is a clock that went back, and is
/// ignored (Codex on #887: a `Retry-After` of 2 h was taken, then ignored).
const CONTROL_LONGEST: Duration = Duration::from_secs(super::http::MAX_RETRY_AFTER);
/// Events in one telemetry batch.
pub const MAX_EVENTS: usize = 500;
/// JSON text of one event's data.
pub const MAX_EVENT_DATA: usize = 4096;
/// The Wharf reads a telemetry body of at most 1 MiB.
pub const MAX_BATCH_BYTES: usize = 1024 * 1024;

/// Where a submitted sealing key stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyStanding {
    /// Stored for the Wharf's operator to sign.
    Pending,
    /// Already in this Station's newest record.
    Current,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Joined,
    Departed,
}

/// A crew member joined or left this Station (ADR-015).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantEvent {
    /// Made once for the event and sent again unchanged with every retry:
    /// the Wharf knows a repeat by it.
    pub event_id: Uuid,
    pub account: String,
    pub change: Change,
    /// Unix seconds.
    pub occurred_at: i64,
}

/// What the Wharf did with a [`GrantEvent`]. It never says whether the name
/// is an account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantResult {
    /// The join waits for the holder's own confirmation, at most 7 days.
    PendingConfirmation,
    AlreadyActive,
    Departed,
    NotOnStation,
    /// Older than the last event the Wharf applied for this name.
    Stale,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GrantStatus {
    Active,
    Departed,
}

/// A grant that its holder confirmed. Times are RFC 3339 as sent.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Grant {
    pub account: String,
    pub call_sign: String,
    pub status: GrantStatus,
    pub claimed_at: Option<String>,
    pub confirmed_at: Option<String>,
    pub departed_at: Option<String>,
}

/// One telemetry event. It never carries message content, addresses or
/// credentials.
#[derive(Clone, Debug, PartialEq)]
pub struct TelemetryEvent {
    /// From 1, one more for each event of this Station.
    pub seq: u64,
    /// Unix seconds.
    pub occurred_at: i64,
    /// 1 to 64 of `[a-z0-9_.]`, starting with a letter.
    pub kind: String,
    pub data: Map<String, Value>,
}

/// What the Wharf has of this Station's telemetry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct Acknowledged {
    pub accepted: u64,
    pub duplicates: u64,
    /// Every event up to this one is stored: the Station may drop its copies.
    pub acked_through: u64,
}

#[derive(Deserialize)]
struct Status {
    status: String,
}

#[derive(Deserialize)]
struct Applied {
    event_id: Uuid,
    result: GrantResult,
}

#[derive(Deserialize)]
struct Directory {
    records: Vec<SignedRecord>,
}

impl WharfClient {
    /// Hand in this Station's X25519 sealing key for signing. It replaces
    /// one that still waits.
    pub async fn submit_sealing_key(
        &self,
        public: &[u8; 32],
        now: i64,
    ) -> Result<KeyStanding, WharfError> {
        let body = json!({"alg": "x25519", "public_key": b64(public)});
        let answer = self
            .control("keys", "PUT", "/v0/station/keys/sealing", Some(&body), now)
            .await?;
        let want = if answer.status == 200 { 200 } else { 202 };
        let said: Status = answer.expect(want)?;
        match (want, said.status.as_str()) {
            (202, "pending") => Ok(KeyStanding::Pending),
            (200, "current") => Ok(KeyStanding::Current),
            _ => Err(WharfError::Protocol(format!(
                "{want} for a key, but {:?}",
                said.status
            ))),
        }
    }

    /// Read the key directory into `directory`, which checks every record.
    /// The Wharf is only the messenger here: what it says counts for nothing
    /// without the directory key's signature. A list without a Station that
    /// is already held changes nothing for it.
    pub async fn fetch_keys(
        &self,
        directory: &KeyDirectory,
        connection: &mut Connection,
        now: i64,
    ) -> Result<Added, WharfError> {
        let listed: Directory = self
            .control("directory", "GET", "/v0/station/key-directory", None, now)
            .await?
            .expect(200)?;
        directory
            .add(connection, &listed.records, now)
            .map_err(|err| WharfError::Local(format!("Station database: {err}")))
    }

    /// Report a join or a departure. If there is no answer, send the same
    /// event again.
    pub async fn report_grant(
        &self,
        event: &GrantEvent,
        now: i64,
    ) -> Result<GrantResult, WharfError> {
        // The Wharf's limit is on unconfirmed joins, and a departure can
        // free a place, so only another join has to wait.
        let (kind, wait) = match event.change {
            Change::Joined => ("joined", "grant-joined"),
            Change::Departed => ("departed", "grant-departed"),
        };
        let body = json!({
            "event_id": event.event_id,
            "account": event.account,
            "kind": kind,
            "occurred_at": rfc3339(event.occurred_at)?,
        });
        let applied: Applied = self
            .control(wait, "POST", "/v0/station/grant-events", Some(&body), now)
            .await?
            .expect(200)?;
        if applied.event_id != event.event_id {
            return Err(WharfError::Protocol(
                "the answer is for another event".into(),
            ));
        }
        Ok(applied.result)
    }

    /// The grants on this Station that their holders confirmed.
    pub async fn grants(&self, now: i64) -> Result<Vec<Grant>, WharfError> {
        let ours = registered(&self.store.load()?)?.call_sign.clone();
        let grants: Vec<Grant> = self
            .control("grants", "GET", "/v0/station/grants", None, now)
            .await?
            .expect(200)?;
        if grants.iter().any(|grant| grant.call_sign != ours) {
            return Err(WharfError::Protocol("a grant for another Station".into()));
        }
        Ok(grants)
    }

    /// Send a batch of telemetry, in rising `seq`. The Wharf takes all of it
    /// or nothing. A repeated event is counted, not stored again.
    ///
    /// Compare `acked_through` with the highest `seq` ever sent: a higher
    /// one means that this Station began to count again, for example after
    /// its database was lost, and that the Wharf takes its new events for
    /// old ones.
    pub async fn send_telemetry(
        &self,
        events: &[TelemetryEvent],
        now: i64,
    ) -> Result<Acknowledged, WharfError> {
        let body = batch(events)?;
        let ack: Acknowledged = self
            .control(
                "telemetry",
                "POST",
                "/v0/station/telemetry",
                Some(&body),
                now,
            )
            .await?
            .expect(200)?;
        if ack.accepted.checked_add(ack.duplicates) != Some(events.len() as u64) {
            return Err(WharfError::Protocol(format!(
                "{} events sent, but {} and {} counted",
                events.len(),
                ack.accepted,
                ack.duplicates
            )));
        }
        Ok(ack)
    }

    /// One request with this Station's certificate. `wait` names the wait
    /// after a `429`.
    async fn control(
        &self,
        wait: &str,
        method: &str,
        path: &str,
        body: Option<&Value>,
        now: i64,
    ) -> Result<Answer, WharfError> {
        let state = self.store.load()?;
        waited(state.control_after.get(wait).copied(), CONTROL_LONGEST, now)?;
        let answer = link(registered(&state)?)?
            .send(method, path, None, body)
            .await?;
        if answer.status == 429 {
            let time = answer.retry_after().unwrap_or(CONTROL_WAIT);
            // Under the state file's lock, as every other change to it, and
            // read again inside it: a renewal may have put a new key there
            // meanwhile, and must not be undone (Codex on #887).
            let _held = self.store.lock()?;
            let mut state = self.store.load()?;
            state
                .control_after
                .insert(wait.to_string(), now + time.as_secs() as i64);
            self.store.save(&state)?;
            return Err(WharfError::RateLimited { wait: time });
        }
        Ok(answer)
    }
}

/// The body of a telemetry batch, or why the Wharf would refuse it whole.
fn batch(events: &[TelemetryEvent]) -> Result<Value, WharfError> {
    let bad = |why: String| Err(WharfError::Local(format!("telemetry batch: {why}")));
    if events.is_empty() || events.len() > MAX_EVENTS {
        return bad(format!("1 to {MAX_EVENTS} events, not {}", events.len()));
    }
    let mut list = Vec::with_capacity(events.len());
    let mut last = 0;
    for event in events {
        let seq = event.seq;
        if seq <= last || i64::try_from(seq).is_err() {
            return bad(format!("seq {seq} after {last}"));
        }
        last = seq;
        let kind = event.kind.as_bytes();
        if !(1..=64).contains(&kind.len())
            || !kind[0].is_ascii_lowercase()
            || !kind
                .iter()
                .all(|c| matches!(c, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.'))
        {
            return bad(format!("the kind of event {seq} is not valid"));
        }
        let data = Value::Object(event.data.clone());
        if data.to_string().len() > MAX_EVENT_DATA {
            return bad(format!(
                "the data of event {seq} is over {MAX_EVENT_DATA} bytes"
            ));
        }
        list.push(json!({
            "seq": seq,
            "occurred_at": rfc3339(event.occurred_at)?,
            "kind": event.kind,
            "data": data,
        }));
    }
    let body = json!({ "events": list });
    let size = body.to_string().len();
    if size > MAX_BATCH_BYTES {
        return bad(format!(
            "{size} bytes, over {MAX_BATCH_BYTES}; send fewer events"
        ));
    }
    Ok(body)
}

fn rfc3339(unix: i64) -> Result<String, WharfError> {
    OffsetDateTime::from_unix_timestamp(unix)
        .ok()
        .and_then(|time| time.format(&Rfc3339).ok())
        .ok_or_else(|| WharfError::Local(format!("{unix} is not a time")))
}

/// Base64url without padding.
fn b64(bytes: &[u8; 32]) -> String {
    const SET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(43);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().fold(0u32, |n, b| (n << 8) | u32::from(*b)) << (8 * (3 - chunk.len()));
        for i in 0..=chunk.len() {
            out.push(char::from(SET[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(seq: u64) -> TelemetryEvent {
        TelemetryEvent {
            seq,
            occurred_at: 1_800_000_000,
            kind: "link.up".into(),
            data: Map::new(),
        }
    }

    #[test]
    fn a_batch_the_wharf_would_refuse_is_not_made() {
        let refused = |events: &[TelemetryEvent]| match batch(events) {
            Err(WharfError::Local(why)) => why,
            other => panic!("{other:?}"),
        };
        assert_eq!(
            batch(&[event(4), event(9)]).unwrap()["events"][1],
            json!({"seq": 9, "occurred_at": "2027-01-15T08:00:00Z", "kind": "link.up", "data": {}})
        );
        refused(&[]);
        refused(&(1..=501).map(event).collect::<Vec<_>>());
        assert!(batch(&(1..=500).map(event).collect::<Vec<_>>()).is_ok());
        for wrong in [[0, 1], [2, 2], [3, 2], [1, u64::MAX]] {
            refused(&wrong.map(event));
        }
        for kind in [
            "",
            "Link",
            "1up",
            ".up",
            "link-up",
            "\u{e9}t\u{e9}",
            &"a".repeat(65),
        ] {
            refused(&[TelemetryEvent {
                kind: kind.into(),
                ..event(1)
            }]);
        }
        let sized = |bytes: usize| {
            // {"x":"..."} is 8 bytes around the text.
            let data = json!({"x": "a".repeat(bytes - 8)});
            TelemetryEvent {
                data: data.as_object().unwrap().clone(),
                ..event(1)
            }
        };
        assert!(batch(&[sized(MAX_EVENT_DATA)]).is_ok());
        refused(&[sized(MAX_EVENT_DATA + 1)]);
        let many: Vec<_> = (1..=300)
            .map(|seq| TelemetryEvent {
                seq,
                ..sized(MAX_EVENT_DATA)
            })
            .collect();
        assert!(refused(&many).contains("send fewer events"));
        assert!(batch(&many[..200]).is_ok());
    }

    #[test]
    fn a_key_is_written_as_the_contract_has_it() {
        let mut key = [0; 32];
        assert_eq!(b64(&key), "A".repeat(43));
        key = [0xff; 32];
        assert_eq!(b64(&key), format!("{}8", "_".repeat(42)));
    }
}
