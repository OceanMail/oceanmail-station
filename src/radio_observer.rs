//! Optional, read-only radio observation through Hamlib `rigctld`.
//!
//! Station never owns the radio's serial/CAT port: per ADR-012 (proposed)
//! `rigctld` is the sole serial owner and other components are network
//! clients. This observer only sends Hamlib *get* commands (`get_freq`,
//! `get_mode`, `get_ptt`). It never sends a `set_*` command, never keys the
//! transmitter, and never changes frequency or mode.
//!
//! What a snapshot proves: what `rigctld` reported for the rig at poll time.
//! It does not prove that any message was transmitted, that a link exists,
//! or that the rig answered at all if `rigctld` is running with a dummy
//! backend. A PTT reading is radio state, never per-message evidence.
//!
//! The observer is off unless `OCEANMAIL_RIGCTLD_ADDR` names a loopback
//! `IP:port`. Unconfigured means the API reports `not_configured`, not a
//! guessed radio state.

use serde::Serialize;
use std::{io, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    sync::RwLock,
    time::{interval, timeout, MissedTickBehavior},
};

/// Hamlib extended-response read commands. Only `get_*` commands, by design.
const QUERY: &[u8] = b"+\\get_freq\n+\\get_mode\n+\\get_ptt\n";
const EXPECTED_REPORTS: usize = 3;
const POLL_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_LINES: usize = 64;
const MAX_LINE_BYTES: usize = 256;

#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct RigSnapshot {
    pub observed_at_unix: i64,
    pub frequency_hz: Option<u64>,
    pub mode: Option<String>,
    pub passband_hz: Option<i64>,
    /// `Some(true)` only when rigctld reported a non-zero PTT value.
    pub ptt_active: Option<bool>,
    /// Per-command Hamlib errors (`RPRT` < 0); a failed field stays `None`.
    pub command_errors: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RadioObservation {
    pub observer: &'static str,
    pub rigctld_address: Option<String>,
    pub poll_interval_seconds: Option<u64>,
    pub last_attempt_at_unix: Option<i64>,
    pub last_success_at_unix: Option<i64>,
    pub consecutive_failures: u64,
    pub last_error: Option<String>,
    pub last_snapshot: Option<RigSnapshot>,
    pub note: &'static str,
    /// When the observer was configured: the reference for staleness until
    /// the first successful poll. Not part of any route's answer.
    #[serde(skip)]
    pub started_at_unix: i64,
}

/// More than this many poll intervals without a successful poll, and no
/// recorded failure, makes the radio observer stale (station #635): the
/// observer task has stopped, so its last reading is not current. The same
/// test as the queue observer's (station #174).
pub const RADIO_OBSERVER_STALE_INTERVALS: u64 = 3;

const NOTE: &str = "Read-only rigctld get_freq/get_mode/get_ptt at poll time. \
Radio state only: not evidence that any message was sent, received or delivered.";

impl RadioObservation {
    pub fn not_configured() -> Self {
        Self {
            observer: "not_configured",
            rigctld_address: None,
            poll_interval_seconds: None,
            last_attempt_at_unix: None,
            last_success_at_unix: None,
            consecutive_failures: 0,
            last_error: None,
            last_snapshot: None,
            note: "No radio observer is configured (OCEANMAIL_RIGCTLD_ADDR unset). Radio state is unknown, not idle.",
            started_at_unix: 0,
        }
    }

    pub fn configured(address: SocketAddr, poll_interval_seconds: u64) -> Self {
        Self::configured_at(address, poll_interval_seconds, crate::now_unix())
    }

    pub fn configured_at(
        address: SocketAddr,
        poll_interval_seconds: u64,
        started_at_unix: i64,
    ) -> Self {
        Self {
            observer: "rigctld_read_only",
            rigctld_address: Some(address.to_string()),
            poll_interval_seconds: Some(poll_interval_seconds),
            last_attempt_at_unix: None,
            last_success_at_unix: None,
            consecutive_failures: 0,
            last_error: None,
            last_snapshot: None,
            note: NOTE,
            started_at_unix,
        }
    }

    /// Whether the observer is stale at `now` (station #635): configured,
    /// and more than `RADIO_OBSERVER_STALE_INTERVALS` poll intervals since
    /// the last successful poll, or since start if none has succeeded. A
    /// recorded failure is reported as such by the callers, not as stale. A
    /// clock that went back counts as no time passed.
    pub fn stale_at(&self, now: i64) -> bool {
        let Some(interval) = self.poll_interval_seconds else {
            return false;
        };
        if self.rigctld_address.is_none() {
            return false;
        }
        let since = self.last_success_at_unix.unwrap_or(self.started_at_unix);
        let age = u64::try_from(now.saturating_sub(since).max(0)).unwrap_or(0);
        age > interval.saturating_mul(RADIO_OBSERVER_STALE_INTERVALS)
    }
}

pub type SharedRadioObservation = Arc<RwLock<RadioObservation>>;

/// Parse `OCEANMAIL_RIGCTLD_ADDR`. Loopback only: a LAN rigctld would make
/// the Station a network client of another host's radio, which is not an
/// accepted deployment shape.
pub fn parse_rigctld_addr(value: &str) -> Result<SocketAddr, io::Error> {
    let address: SocketAddr = value
        .parse()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid rigctld address"))?;
    if !address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "rigctld observer address must be loopback",
        ));
    }
    Ok(address)
}

/// Parse a Hamlib extended-response transcript for the three `get_*` commands.
/// Fails closed: a missing `RPRT` terminator for any command is an error, and
/// an unparsable value leaves that field `None` rather than guessing.
pub fn parse_extended_response(text: &str, observed_at_unix: i64) -> Result<RigSnapshot, String> {
    let mut snapshot = RigSnapshot {
        observed_at_unix,
        ..RigSnapshot::default()
    };
    let mut reports = 0;
    let mut current_command: Option<String> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(code) = line.strip_prefix("RPRT ") {
            let code: i64 = code
                .trim()
                .parse()
                .map_err(|_| "malformed RPRT line".to_string())?;
            if code != 0 {
                snapshot.command_errors.push(format!(
                    "{}: RPRT {code}",
                    current_command.as_deref().unwrap_or("unknown")
                ));
            }
            reports += 1;
            current_command = None;
            continue;
        }
        if let Some(command) = line.strip_suffix(':') {
            current_command = Some(command.to_string());
            continue;
        }
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "Frequency" => snapshot.frequency_hz = value.parse::<f64>().ok().and_then(hz),
            "Mode" if valid_mode(value) => snapshot.mode = Some(value.to_string()),
            "Passband" => snapshot.passband_hz = value.parse().ok(),
            "PTT" => {
                snapshot.ptt_active = value.parse::<i64>().ok().map(|v| v != 0);
            }
            _ => {}
        }
    }
    if reports < EXPECTED_REPORTS {
        return Err(format!(
            "rigctld returned {reports} of {EXPECTED_REPORTS} command reports"
        ));
    }
    Ok(snapshot)
}

fn hz(value: f64) -> Option<u64> {
    (value.is_finite() && value > 0.0 && value < 1.0e12).then_some(value.round() as u64)
}

fn valid_mode(value: &str) -> bool {
    !value.is_empty() && value.len() <= 16 && value.bytes().all(|c| c.is_ascii_alphanumeric())
}

pub async fn poll_rigctld_once(address: SocketAddr, now: i64) -> Result<RigSnapshot, String> {
    let work = async {
        let mut stream = TcpStream::connect(address)
            .await
            .map_err(|err| format!("connect failed: {}", err.kind()))?;
        stream
            .write_all(QUERY)
            .await
            .map_err(|err| format!("write failed: {}", err.kind()))?;
        let mut reader = BufReader::new(stream);
        let mut transcript = String::new();
        let mut reports = 0;
        for _ in 0..MAX_LINES {
            let mut line = String::new();
            let read = reader
                .read_line(&mut line)
                .await
                .map_err(|err| format!("read failed: {}", err.kind()))?;
            if read == 0 {
                break;
            }
            if line.len() > MAX_LINE_BYTES {
                return Err("rigctld line too long".to_string());
            }
            if line.trim_start().starts_with("RPRT ") {
                reports += 1;
            }
            transcript.push_str(&line);
            if reports >= EXPECTED_REPORTS {
                break;
            }
        }
        parse_extended_response(&transcript, now)
    };
    timeout(POLL_TIMEOUT, work)
        .await
        .map_err(|_| "rigctld poll timed out".to_string())?
}

pub async fn radio_observer_loop(
    address: SocketAddr,
    status: SharedRadioObservation,
    poll_interval_seconds: u64,
) {
    let mut ticker = interval(Duration::from_secs(poll_interval_seconds));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let attempted_at = crate::now_unix();
        let result = poll_rigctld_once(address, attempted_at).await;
        let mut current = status.write().await;
        current.last_attempt_at_unix = Some(attempted_at);
        match result {
            Ok(snapshot) => {
                current.last_success_at_unix = Some(attempted_at);
                current.consecutive_failures = 0;
                current.last_error = None;
                current.last_snapshot = Some(snapshot);
            }
            Err(message) => {
                current.consecutive_failures = current.consecutive_failures.saturating_add(1);
                current.last_error = Some(message);
                // Keep the last snapshot with its own timestamp; callers see
                // its age and the failure, never a silently refreshed value.
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncReadExt, net::TcpListener};

    const GOOD: &str = "get_freq:\nFrequency: 7102000\nRPRT 0\nget_mode:\nMode: USB\nPassband: 2400\nRPRT 0\nget_ptt:\nPTT: 0\nRPRT 0\n";

    #[test]
    fn parses_extended_response() {
        let s = parse_extended_response(GOOD, 42).unwrap();
        assert_eq!(s.frequency_hz, Some(7_102_000));
        assert_eq!(s.mode.as_deref(), Some("USB"));
        assert_eq!(s.passband_hz, Some(2400));
        assert_eq!(s.ptt_active, Some(false));
        assert!(s.command_errors.is_empty());
        assert_eq!(s.observed_at_unix, 42);
    }

    #[test]
    fn failed_command_leaves_field_unknown() {
        let text = "get_freq:\nRPRT -11\nget_mode:\nMode: USB\nPassband: 2400\nRPRT 0\nget_ptt:\nRPRT -1\n";
        let s = parse_extended_response(text, 1).unwrap();
        assert_eq!(s.frequency_hz, None);
        assert_eq!(
            s.ptt_active, None,
            "failed get_ptt must not read as PTT off"
        );
        assert_eq!(
            s.command_errors,
            vec!["get_freq: RPRT -11", "get_ptt: RPRT -1"]
        );
    }

    #[test]
    fn truncated_transcript_fails_closed() {
        let text = "get_freq:\nFrequency: 7102000\nRPRT 0\n";
        assert!(parse_extended_response(text, 1).is_err());
        assert!(parse_extended_response("", 1).is_err());
        assert!(parse_extended_response("RPRT x\nRPRT 0\nRPRT 0\n", 1).is_err());
    }

    #[test]
    fn junk_values_are_not_guessed() {
        let text = "get_freq:\nFrequency: -5\nRPRT 0\nget_mode:\nMode: U SB;rm\nPassband: x\nRPRT 0\nget_ptt:\nPTT: maybe\nRPRT 0\n";
        let s = parse_extended_response(text, 1).unwrap();
        assert_eq!(s.frequency_hz, None);
        assert_eq!(s.mode, None);
        assert_eq!(s.passband_hz, None);
        assert_eq!(s.ptt_active, None);
    }

    #[test]
    fn rigctld_address_must_be_loopback() {
        assert!(parse_rigctld_addr("127.0.0.1:4532").is_ok());
        assert!(parse_rigctld_addr("[::1]:4532").is_ok());
        assert!(parse_rigctld_addr("192.168.1.2:4532").is_err());
        assert!(parse_rigctld_addr("0.0.0.0:4532").is_err());
        assert!(parse_rigctld_addr("localhost:4532").is_err());
    }

    /// Fake rigctld: records exactly what the observer sent, answers GOOD.
    #[tokio::test]
    async fn poll_sends_only_get_commands_to_fake_rigctld() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut received = vec![0u8; QUERY.len()];
            socket.read_exact(&mut received).await.unwrap();
            socket.write_all(GOOD.as_bytes()).await.unwrap();
            received
        });
        let snapshot = poll_rigctld_once(address, 7).await.unwrap();
        let received = String::from_utf8(server.await.unwrap()).unwrap();
        for line in received.lines() {
            assert!(line.starts_with("+\\get_"), "non-read command sent: {line}");
        }
        assert_eq!(snapshot.frequency_hz, Some(7_102_000));
    }

    #[tokio::test]
    async fn unreachable_rigctld_is_an_error_not_a_state() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        assert!(poll_rigctld_once(address, 1).await.is_err());
    }
}
