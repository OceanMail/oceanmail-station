//! One-call status summary for the web UI's persistent status bar (station
//! #322): Internet, Radio, Grid freshness and queued count.
//!
//! `GET /api/v1/status/summary` needs `station_status_read` and is mounted on
//! the loopback listener only, like the other diagnostics. It aggregates what
//! the Station already observes and nothing else:
//!
//! - **Radio**: the read-only rigctld observer (`radio_observer`).
//! - **Grid**: the newest custody record in the OCP spool, named as a
//!   *proxy*; the web UI shows it as "last custody record HH:MMZ". GRID/CONTROL peer observation is not
//!   implemented, so this is freshness of the last custody exchange, never
//!   a live link state.
//! - **Queued**: the Postfix queue count from the background queue
//!   observer's last successful poll. The route never runs `postqueue`.
//! - **Internet**: no observer exists. The route reports `not_yet` and
//!   contacts no host.
//!
//! Evidence rules (AGENTS.md): no indicator is ever reported as connected.
//! A missing source gives `not_yet` or `not_configured` with null values,
//! never a guessed state. None of these values is evidence that a message
//! was sent, delivered or read.

use crate::radio_observer::{RadioObservation, SharedRadioObservation};
use crate::status_api::{scan_ocp_spool, OcpKind, OcpSpoolScan};
use axum::{extract::State, routing::get, Json, Router};
use serde::Serialize;
use std::{path::PathBuf, sync::Arc};
use tokio::sync::RwLock;

pub const SUMMARY_ROUTE: &str = "/api/v1/status/summary";

/// State of the background Postfix queue observer, shared between the
/// observer loop and the routes that report it.
#[derive(Clone, Debug, Serialize)]
pub struct QueueObserverStatus {
    pub mode: &'static str,
    pub poll_interval_seconds: u64,
    pub last_attempt_at_unix: Option<i64>,
    pub last_success_at_unix: Option<i64>,
    pub last_observed_entry_count: Option<usize>,
    pub consecutive_failures: u64,
    pub last_error: Option<String>,
    /// When the observer started: the reference for staleness until the
    /// first successful poll. Not part of the route's answer.
    #[serde(skip)]
    pub started_at_unix: i64,
}

/// More than this many poll intervals without a successful poll makes the
/// observer stale (station #174).
pub const QUEUE_OBSERVER_STALE_INTERVALS: u64 = 3;

/// `GET /api/v1/queues/outbound/observer`: the observer's state plus its
/// staleness, computed when the route is read (station #174).
#[derive(Clone, Debug, Serialize)]
pub struct QueueObserverReport {
    #[serde(flatten)]
    pub status: QueueObserverStatus,
    /// Seconds since the last successful poll; null before the first.
    pub last_success_age_seconds: Option<i64>,
    /// True when the time since the last successful poll, or since the
    /// observer started if none has succeeded, is more than
    /// `QUEUE_OBSERVER_STALE_INTERVALS` poll intervals.
    pub stale: bool,
}

impl QueueObserverStatus {
    pub fn new(poll_interval_seconds: u64) -> Self {
        Self::started_at(poll_interval_seconds, crate::now_unix())
    }

    pub fn started_at(poll_interval_seconds: u64, started_at_unix: i64) -> Self {
        Self {
            mode: "autonomous_postfix_polling",
            poll_interval_seconds,
            last_attempt_at_unix: None,
            last_success_at_unix: None,
            last_observed_entry_count: None,
            consecutive_failures: 0,
            last_error: None,
            started_at_unix,
        }
    }

    /// The report at `now`. A clock that went back counts as no time passed.
    pub fn at(&self, now: i64) -> QueueObserverReport {
        let since = self.last_success_at_unix.unwrap_or(self.started_at_unix);
        let age = now.saturating_sub(since).max(0);
        let limit = self
            .poll_interval_seconds
            .saturating_mul(QUEUE_OBSERVER_STALE_INTERVALS);
        QueueObserverReport {
            status: self.clone(),
            last_success_age_seconds: self
                .last_success_at_unix
                .map(|at| now.saturating_sub(at).max(0)),
            stale: u64::try_from(age).unwrap_or(0) > limit,
        }
    }
}

pub type SharedQueueObserverStatus = Arc<RwLock<QueueObserverStatus>>;

/// The states an indicator can be in. There is deliberately no
/// "connected": an observation is a reading at a time, not a link state.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum IndicatorState {
    /// A real source gave a value; see `observed_at_unix`.
    Observed,
    /// A real source exists but has recorded nothing yet.
    NoRecord,
    /// The source exists in the Station but is switched off here.
    NotConfigured,
    /// The source's last attempt failed; any value is from before that.
    Failing,
    /// The source has gone longer than it should without a reading, and
    /// has not reported a failure either (it may be stuck); any value is
    /// old (station #627).
    Stale,
    /// No Station source exists yet.
    NotYet,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Indicator {
    pub state: IndicatorState,
    /// What produced the value, named exactly (or `none`).
    pub source: &'static str,
    /// When the source last produced a value, if ever.
    pub observed_at_unix: Option<i64>,
    pub age_seconds: Option<i64>,
    /// Short operator-facing value, for example `14.105 MHz USB RX` or `3`.
    /// Null whenever there is no observation.
    pub value: Option<String>,
    pub note: &'static str,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct QueuedIndicator {
    #[serde(flatten)]
    pub indicator: Indicator,
    /// Messages in the Postfix queue at the last successful poll.
    pub count: Option<usize>,
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct StatusSummary {
    pub source: &'static str,
    pub observed_at_unix: i64,
    pub internet: Indicator,
    pub radio: Indicator,
    pub grid: Indicator,
    pub queued: QueuedIndicator,
    pub note: &'static str,
}

const SUMMARY_NOTE: &str = "Status-bar summary of what this Station observes. No value here \
is evidence that a message was sent, delivered or read, and none is a live link state.";

const INTERNET_NOTE: &str = "No Internet reachability observer exists yet. The Station \
contacts no outside host to check, so Internet state is unknown, not offline.";

const GRID_NOTE: &str = "Proxy: the newest custody record in the OCP spool \
(custody-received.jsonl or custody-given.jsonl), of any custody status. It says when that \
record was written, not that the Grid is reachable now or that a peer was authenticated. \
GRID/CONTROL peer observation is not implemented.";

const GRID_UNREADABLE_NOTE: &str = "The OCP spool state directory is missing or unreadable, \
so the Grid proxy has no source here.";

const QUEUED_NOTE: &str = "Postfix queue count at the background observer's last successful \
poll. Queued means Postfix still holds the message; leaving the queue is not delivery.";

const QUEUED_WAITING_NOTE: &str = "The background queue observer has not completed a poll yet.";

const QUEUED_FAILING_NOTE: &str = "The background queue observer's last poll failed. The count, \
if any, is from the last successful poll.";

const QUEUED_STALE_NOTE: &str = "The background queue observer has had no successful poll for \
more than three poll intervals and has not reported a failure, so it may be stuck. The count, \
if any, is from the last successful poll.";

const RADIO_STALE_NOTE: &str = "The rigctld observer has had no successful poll for more than \
three poll intervals and has not reported a failure, so it may have stopped. The value, if any, \
is from the last successful poll.";

const RADIO_WAITING_NOTE: &str = "The rigctld observer is configured but has no reading yet.";

const RADIO_FAILING_NOTE: &str = "The rigctld observer's last poll failed. The value, if any, \
is from the last successful poll.";

fn age(now: i64, at: Option<i64>) -> Option<i64> {
    at.map(|at| now.saturating_sub(at).max(0))
}

fn internet() -> Indicator {
    Indicator {
        state: IndicatorState::NotYet,
        source: "none",
        observed_at_unix: None,
        age_seconds: None,
        value: None,
        note: INTERNET_NOTE,
    }
}

fn radio_value(radio: &RadioObservation) -> Option<String> {
    let snap = radio.last_snapshot.as_ref()?;
    let mut parts = Vec::new();
    if let Some(hz) = snap.frequency_hz {
        parts.push(format!(
            "{}.{:03} MHz",
            hz / 1_000_000,
            (hz % 1_000_000) / 1_000
        ));
    }
    if let Some(mode) = &snap.mode {
        parts.push(mode.clone());
    }
    parts.push(
        match snap.ptt_active {
            Some(true) => "TX",
            Some(false) => "RX",
            None => "PTT unknown",
        }
        .to_string(),
    );
    Some(parts.join(" "))
}

fn radio(now: i64, radio: &RadioObservation) -> Indicator {
    let observed_at = radio.last_snapshot.as_ref().map(|s| s.observed_at_unix);
    let (state, note) = if radio.rigctld_address.is_none() {
        (IndicatorState::NotConfigured, radio.note)
    } else if radio.consecutive_failures > 0 {
        (IndicatorState::Failing, RADIO_FAILING_NOTE)
    } else if radio.stale_at(now) {
        // An observer that stopped neither succeeds nor fails: without this
        // its last reading would read as current (station #635).
        (IndicatorState::Stale, RADIO_STALE_NOTE)
    } else if radio.last_snapshot.is_none() {
        (IndicatorState::NoRecord, RADIO_WAITING_NOTE)
    } else {
        (IndicatorState::Observed, radio.note)
    };
    Indicator {
        state,
        source: if radio.rigctld_address.is_some() {
            "rigctld_read_only"
        } else {
            "none"
        },
        observed_at_unix: observed_at,
        age_seconds: age(now, observed_at),
        value: radio_value(radio),
        note,
    }
}

fn grid(now: i64, ocp: &OcpSpoolScan) -> Indicator {
    let latest = [OcpKind::CustodyReceived, OcpKind::CustodyGiven]
        .into_iter()
        .filter_map(|kind| ocp.summary(kind).latest_record_at_unix)
        .max();
    let (state, note) = if !ocp.readable {
        (IndicatorState::NotYet, GRID_UNREADABLE_NOTE)
    } else if latest.is_none() {
        (IndicatorState::NoRecord, GRID_NOTE)
    } else {
        (IndicatorState::Observed, GRID_NOTE)
    };
    Indicator {
        state,
        source: "ocp_spool_latest_custody_proxy",
        observed_at_unix: latest,
        age_seconds: age(now, latest),
        value: None,
        note,
    }
}

/// Whether the background observer's last queue reading is current, and why.
/// Only [`IndicatorState::Observed`] says that it is.
pub fn queue_reading(now: i64, queue: &QueueObserverStatus) -> (IndicatorState, &'static str) {
    if queue.consecutive_failures > 0 {
        (IndicatorState::Failing, QUEUED_FAILING_NOTE)
    } else if queue.at(now).stale {
        // A stuck observer neither succeeds nor fails: without this its
        // last count would read as current (station #627).
        (IndicatorState::Stale, QUEUED_STALE_NOTE)
    } else if queue.last_observed_entry_count.is_none() {
        (IndicatorState::NoRecord, QUEUED_WAITING_NOTE)
    } else {
        (IndicatorState::Observed, QUEUED_NOTE)
    }
}

fn queued(now: i64, queue: &QueueObserverStatus) -> QueuedIndicator {
    let at = queue.last_success_at_unix;
    let count = queue.last_observed_entry_count;
    let (state, note) = queue_reading(now, queue);
    QueuedIndicator {
        indicator: Indicator {
            state,
            source: "postfix_queue_observer",
            observed_at_unix: at,
            age_seconds: age(now, at),
            value: count.map(|c| c.to_string()),
            note,
        },
        count,
    }
}

/// Pure aggregation, so every case is unit-testable.
pub fn summarize(
    now: i64,
    radio_obs: &RadioObservation,
    ocp: &OcpSpoolScan,
    queue: &QueueObserverStatus,
) -> StatusSummary {
    StatusSummary {
        source: "station-status-summary",
        observed_at_unix: now,
        internet: internet(),
        radio: radio(now, radio_obs),
        grid: grid(now, ocp),
        queued: queued(now, queue),
        note: SUMMARY_NOTE,
    }
}

#[derive(Clone)]
pub struct StatusSummaryState {
    pub radio: SharedRadioObservation,
    /// OCP spool state directory, read-only and bounded.
    pub ocp_state_dir: PathBuf,
    pub queue: SharedQueueObserverStatus,
}

/// The summary route. It carries no authentication of its own: mount it
/// behind `require_station_status_read`, on the loopback listener only.
pub fn build_status_summary_router(state: StatusSummaryState) -> Router {
    Router::new()
        .route(SUMMARY_ROUTE, get(summary))
        .with_state(state)
}

async fn summary(State(state): State<StatusSummaryState>) -> Json<StatusSummary> {
    let dir = state.ocp_state_dir.clone();
    let ocp = tokio::task::spawn_blocking(move || scan_ocp_spool(&dir))
        .await
        .unwrap_or_else(|_| OcpSpoolScan::absent());
    let radio = state.radio.read().await.clone();
    let queue = state.queue.read().await.clone();
    Json(summarize(crate::now_unix(), &radio, &ocp, &queue))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::radio_observer::RigSnapshot;
    use std::fs;

    fn configured() -> RadioObservation {
        RadioObservation::configured("127.0.0.1:4532".parse().unwrap(), 10)
    }

    fn spool_with(lines: &[(&str, i64)]) -> (PathBuf, OcpSpoolScan) {
        let root = std::env::temp_dir().join(format!(
            "om-summary-{}-{}",
            std::process::id(),
            rand_suffix()
        ));
        let dir = root.join("state");
        fs::create_dir_all(&dir).unwrap();
        for (file, at) in lines {
            let line = if *file == "handed-to-postfix.jsonl" {
                format!("{{\"ts\":{at},\"fp\":\"{at:064x}\",\"evidence\":\"handed_to_postfix\"}}\n")
            } else {
                format!("{{\"ts\":{at},\"fp\":\"{at:064x}\",\"status\":0}}\n")
            };
            let path = dir.join(file);
            let mut text = fs::read_to_string(&path).unwrap_or_default();
            text.push_str(&line);
            fs::write(path, text).unwrap();
        }
        let scan = scan_ocp_spool(&dir);
        (root, scan)
    }

    fn rand_suffix() -> u64 {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(1, Ordering::SeqCst)
    }

    fn no_sources() -> StatusSummary {
        summarize(
            1_000,
            &RadioObservation::not_configured(),
            &OcpSpoolScan::absent(),
            &QueueObserverStatus::new(5),
        )
    }

    #[test]
    fn no_source_gives_null_values_and_never_observed() {
        let s = no_sources();
        assert_eq!(s.internet.state, IndicatorState::NotYet);
        assert_eq!(s.radio.state, IndicatorState::NotConfigured);
        assert_eq!(s.grid.state, IndicatorState::NotYet);
        assert_eq!(s.queued.indicator.state, IndicatorState::NoRecord);
        for i in [&s.internet, &s.radio, &s.grid, &s.queued.indicator] {
            assert_eq!(i.value, None);
            assert_eq!(i.observed_at_unix, None);
            assert_eq!(i.age_seconds, None);
        }
        assert_eq!(s.queued.count, None);
        assert_eq!(s.radio.source, "none");
    }

    #[test]
    fn nothing_is_ever_called_connected() {
        let (root, scan) = spool_with(&[("custody-given.jsonl", 900)]);
        let mut radio = configured();
        radio.last_snapshot = Some(RigSnapshot {
            observed_at_unix: 990,
            frequency_hz: Some(14_105_000),
            mode: Some("USB".into()),
            ptt_active: Some(false),
            ..RigSnapshot::default()
        });
        let mut queue = QueueObserverStatus::new(5);
        queue.last_success_at_unix = Some(995);
        queue.last_observed_entry_count = Some(2);
        for s in [no_sources(), summarize(1_000, &radio, &scan, &queue)] {
            let text = serde_json::to_string(&s).unwrap().to_ascii_lowercase();
            assert!(!text.contains("connected"), "{text}");
            assert!(!text.contains("online"), "{text}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn internet_has_no_observer_and_stays_not_yet() {
        let s = no_sources();
        assert_eq!(s.internet.source, "none");
        assert!(s.internet.note.contains("contacts no outside host"));
    }

    #[test]
    fn radio_reports_reading_with_age_and_failures_separately() {
        let mut radio = configured();
        assert_eq!(
            summarize(
                1_000,
                &radio,
                &OcpSpoolScan::absent(),
                &QueueObserverStatus::new(5)
            )
            .radio
            .state,
            IndicatorState::NoRecord
        );
        radio.last_snapshot = Some(RigSnapshot {
            observed_at_unix: 970,
            frequency_hz: Some(7_074_500),
            mode: Some("PKTUSB".into()),
            ptt_active: Some(true),
            ..RigSnapshot::default()
        });
        let s = summarize(
            1_000,
            &radio,
            &OcpSpoolScan::absent(),
            &QueueObserverStatus::new(5),
        );
        assert_eq!(s.radio.state, IndicatorState::Observed);
        assert_eq!(s.radio.value.as_deref(), Some("7.074 MHz PKTUSB TX"));
        assert_eq!(s.radio.age_seconds, Some(30));

        radio.consecutive_failures = 2;
        let s = summarize(
            1_000,
            &radio,
            &OcpSpoolScan::absent(),
            &QueueObserverStatus::new(5),
        );
        assert_eq!(s.radio.state, IndicatorState::Failing);
        // The last good reading is kept, with its true age.
        assert_eq!(s.radio.observed_at_unix, Some(970));
    }

    #[test]
    fn grid_is_newest_custody_as_a_named_proxy() {
        let (root, scan) = spool_with(&[
            ("custody-received.jsonl", 500),
            ("custody-given.jsonl", 700),
            // A hand-off to Postfix is local, not peer contact.
            ("handed-to-postfix.jsonl", 950),
        ]);
        let s = summarize(
            1_000,
            &RadioObservation::not_configured(),
            &scan,
            &QueueObserverStatus::new(5),
        );
        assert_eq!(s.grid.state, IndicatorState::Observed);
        assert_eq!(s.grid.source, "ocp_spool_latest_custody_proxy");
        assert_eq!(s.grid.observed_at_unix, Some(700));
        assert_eq!(s.grid.age_seconds, Some(300));
        assert!(s.grid.note.starts_with("Proxy:"));
        fs::remove_dir_all(root).unwrap();

        let (root, empty) = spool_with(&[]);
        let s = summarize(
            1_000,
            &RadioObservation::not_configured(),
            &empty,
            &QueueObserverStatus::new(5),
        );
        assert_eq!(s.grid.state, IndicatorState::NoRecord);
        assert_eq!(s.grid.observed_at_unix, None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn queued_comes_from_the_observer_and_keeps_failures_visible() {
        let mut queue = QueueObserverStatus::new(5);
        queue.last_success_at_unix = Some(990);
        queue.last_observed_entry_count = Some(0);
        let s = summarize(
            1_000,
            &RadioObservation::not_configured(),
            &OcpSpoolScan::absent(),
            &queue,
        );
        assert_eq!(s.queued.indicator.state, IndicatorState::Observed);
        assert_eq!(s.queued.count, Some(0));
        assert_eq!(s.queued.indicator.value.as_deref(), Some("0"));

        queue.consecutive_failures = 1;
        let s = summarize(
            1_000,
            &RadioObservation::not_configured(),
            &OcpSpoolScan::absent(),
            &queue,
        );
        assert_eq!(s.queued.indicator.state, IndicatorState::Failing);
        assert_eq!(s.queued.count, Some(0));
    }

    /// Station #635: a radio observer that stops polling without recording
    /// a failure makes the radio indicator stale, keeping its last reading;
    /// a failure still wins, a success clears it, and one that never
    /// succeeded is stale three intervals after it started.
    #[test]
    fn a_stopped_radio_observer_makes_radio_stale() {
        let summary = |radio: &RadioObservation, now| {
            summarize(
                now,
                radio,
                &OcpSpoolScan::absent(),
                &QueueObserverStatus::started_at(5, now),
            )
            .radio
        };
        let mut radio = RadioObservation::configured_at("127.0.0.1:4532".parse().unwrap(), 10, 900);
        radio.last_success_at_unix = Some(1_000);
        radio.last_snapshot = Some(RigSnapshot {
            observed_at_unix: 1_000,
            frequency_hz: Some(7_074_500),
            mode: Some("PKTUSB".into()),
            ptt_active: Some(false),
            ..RigSnapshot::default()
        });
        assert_eq!(summary(&radio, 1_030).state, IndicatorState::Observed);

        let s = summary(&radio, 1_031);
        assert_eq!(s.state, IndicatorState::Stale);
        assert_eq!(s.note, RADIO_STALE_NOTE);
        assert_eq!(s.value.as_deref(), Some("7.074 MHz PKTUSB RX"));
        assert_eq!(s.age_seconds, Some(31));

        radio.consecutive_failures = 1;
        assert_eq!(summary(&radio, 1_031).state, IndicatorState::Failing);
        radio.consecutive_failures = 0;
        radio.last_success_at_unix = Some(1_031);
        assert_eq!(summary(&radio, 1_031).state, IndicatorState::Observed);

        let never = RadioObservation::configured_at("127.0.0.1:4532".parse().unwrap(), 10, 900);
        assert_eq!(summary(&never, 930).state, IndicatorState::NoRecord);
        assert_eq!(summary(&never, 931).state, IndicatorState::Stale);
        // Not configured is never stale.
        assert_eq!(
            summary(&RadioObservation::not_configured(), 1_000_000).state,
            IndicatorState::NotConfigured
        );
    }

    /// Station #627: an observer that stops polling without recording a
    /// failure makes the count stale, not current; a failure still wins,
    /// and a new success makes it observed again.
    #[test]
    fn a_stuck_observer_makes_queued_stale() {
        let summary = |queue: &QueueObserverStatus, now| {
            summarize(
                now,
                &RadioObservation::not_configured(),
                &OcpSpoolScan::absent(),
                queue,
            )
        };
        let mut queue = QueueObserverStatus::started_at(5, 900);
        queue.last_success_at_unix = Some(1_000);
        queue.last_observed_entry_count = Some(3);
        let s = summary(&queue, 1_015);
        assert_eq!(s.queued.indicator.state, IndicatorState::Observed);

        let s = summary(&queue, 1_016);
        assert_eq!(s.queued.indicator.state, IndicatorState::Stale);
        assert_eq!(s.queued.indicator.note, QUEUED_STALE_NOTE);
        assert_eq!(s.queued.count, Some(3));
        assert_eq!(s.queued.indicator.age_seconds, Some(16));
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["queued"]["state"], "stale");

        queue.consecutive_failures = 1;
        assert_eq!(
            summary(&queue, 1_016).queued.indicator.state,
            IndicatorState::Failing
        );

        queue.consecutive_failures = 0;
        queue.last_success_at_unix = Some(1_016);
        assert_eq!(
            summary(&queue, 1_016).queued.indicator.state,
            IndicatorState::Observed
        );

        // Never polled successfully, long after the start: stale with no count.
        let never = QueueObserverStatus::started_at(5, 900);
        let s = summary(&never, 1_000);
        assert_eq!(s.queued.indicator.state, IndicatorState::Stale);
        assert_eq!(s.queued.count, None);
    }

    #[test]
    fn future_timestamps_never_give_negative_age() {
        let mut queue = QueueObserverStatus::new(5);
        queue.last_success_at_unix = Some(2_000);
        queue.last_observed_entry_count = Some(1);
        let s = summarize(
            1_000,
            &RadioObservation::not_configured(),
            &OcpSpoolScan::absent(),
            &queue,
        );
        assert_eq!(s.queued.indicator.age_seconds, Some(0));
    }

    /// Station #174: stale past three poll intervals without a success.
    #[test]
    fn queue_observer_goes_stale_past_three_intervals_and_a_success_clears_it() {
        let start = 1_000;
        let mut queue = QueueObserverStatus::started_at(5, start);

        let fresh = queue.at(start);
        assert!(!fresh.stale);
        assert_eq!(fresh.last_success_age_seconds, None);
        assert!(
            !queue.at(start + 15).stale,
            "exactly 3 intervals is not stale"
        );
        assert!(
            queue.at(start + 16).stale,
            "past 3 intervals with no success"
        );

        queue.consecutive_failures = 7;
        queue.last_success_at_unix = Some(start + 100);
        let recent = queue.at(start + 101);
        assert!(!recent.stale, "a recent success clears it");
        assert_eq!(recent.last_success_age_seconds, Some(1));
        assert!(!queue.at(start + 115).stale);
        assert!(queue.at(start + 116).stale);
        assert!(
            !queue.at(start).stale,
            "a clock that went back is not stale"
        );

        let json = serde_json::to_value(queue.at(start + 116)).unwrap();
        assert_eq!(json["stale"], true);
        assert_eq!(json["last_success_age_seconds"], 16);
        assert_eq!(json["consecutive_failures"], 7);
        assert_eq!(json["mode"], "autonomous_postfix_polling");
        assert!(json.get("started_at_unix").is_none(), "{json}");
    }
}
