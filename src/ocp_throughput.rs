//! Measured Band 2 throughput per route (station #805, slice 4 of the #21
//! wiring split).
//!
//! Until this slice, `oceanmail-ocp station --state-db` costed every Band 2
//! item at `OCEANMAIL_BAND2_ESTIMATE_BPS`. Now each call this Station places
//! that hands items over leaves a [`ThroughputSample`] for its peer: the
//! item bytes we sent ([`CallerReport::item_bytes_sent`]) over the time from
//! the start of the `items` phase until the peer's CUSTODY for them was
//! read: `return-items` at 0.2 and later, or the end of a session that
//! completed at 0.1. A custody record alone proves nothing, since items the
//! peer already held are answered before WANT (Codex P2 on #820). The span ends at
//! the peer's answer, not when our last ITEM was written to the TNC's
//! buffer, so it counts time on the link and one turnaround: slower than
//! the link, never faster, which errs toward a higher cost.
//!
//! [`MeasuredRates::rate`] gives the route's rate over its last
//! `OCEANMAIL_TIER_WINDOW_SAMPLES` samples taken together (total bytes over
//! total time, as [`crate::capacity_tier::TierEstimator`]), capped at
//! [`BAND2_ESTIMATE_BPS_MAX`]. A route with no sample, or a store that
//! can't be read back, gives [`Rate::Estimated`] at the configured
//! estimate. Measurement never makes an item free and never adds airtime:
//! the lease's payload grant still bounds what a call offers, and losing
//! the samples falls back to the estimate.
//!
//! Samples live in the Station state database (D1 on #21), table
//! [`TABLE`], at most the window's worth per peer. A sample is saved before
//! it is used; a failed save is the caller's to log, and the sample is
//! dropped (D2 on #21).

use crate::capacity_tier::ThroughputSample;
use crate::ocp::session::{CallerReport, SessionEnd};
use crate::station_policy::BAND2_ESTIMATE_BPS_MAX;
use rusqlite::{params, Connection, TransactionBehavior};
use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::Duration;

/// The table that keeps each route's last samples.
pub const TABLE: &str = "ocp_route_throughput";

const CREATE: &str = "CREATE TABLE IF NOT EXISTS ocp_route_throughput (\n\
         peer TEXT NOT NULL,\n\
         seq INTEGER NOT NULL,\n\
         delivered_bytes INTEGER NOT NULL,\n\
         elapsed_ms INTEGER NOT NULL,\n\
         PRIMARY KEY (peer, seq)\n\
     );";

/// The rate one call's Band 2 items are costed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
    /// From the route's samples, in bits per second.
    Measured(u64),
    /// `OCEANMAIL_BAND2_ESTIMATE_BPS`: the route has no sample, or the
    /// store can't be read back.
    Estimated(u64),
}

impl Rate {
    pub fn bps(self) -> u64 {
        match self {
            Rate::Measured(bps) | Rate::Estimated(bps) => bps,
        }
    }

    pub fn is_measured(self) -> bool {
        matches!(self, Rate::Measured(_))
    }

    /// For the call's log line.
    pub fn describe(self) -> String {
        match self {
            Rate::Measured(bps) => format!("measured {bps} bit/s"),
            Rate::Estimated(bps) => format!("estimated at {bps} bit/s"),
        }
    }
}

/// The sample a placed call leaves, if it carries evidence of a rate: we
/// sent item bytes, the peer's CUSTODY for the items came back, and the
/// span from the `items` phase to the phase after `custody` took time.
/// `None` otherwise: nothing sent, no custody, or the session ended while
/// it waited for the CUSTODY that follows the items. A custody record
/// alone is no proof of that: an item the peer already held, or refused,
/// is answered before WANT (Codex P2 on #820).
pub fn sample_of_call(rep: &CallerReport) -> Option<ThroughputSample> {
    if rep.item_bytes_sent == 0 || !rep.custody.iter().any(Option::is_some) {
        return None;
    }
    let elapsed = items_span(&rep.timeline, rep.end == SessionEnd::Complete)?;
    (!elapsed.is_zero()).then_some(ThroughputSample {
        delivered_bytes: rep.item_bytes_sent,
        elapsed,
    })
}

/// From the start of `items` to the first mark after `custody`, skipping
/// `progress` marks, when that mark shows the peer's CUSTODY was read
/// ([`crate::ocp::session::call_exchange`]): at 0.2 and later the caller
/// starts `return-items` only then; at 0.1 nothing follows `custody` but
/// `end`, so it counts only for a session that ended `Complete`. An `end`
/// after `custody` in any other session means it stopped while waiting
/// for the CUSTODY: nothing confirms the bytes crossed.
fn items_span(timeline: &[(&'static str, u64)], complete: bool) -> Option<Duration> {
    let items = timeline.iter().position(|(what, _)| *what == "items")?;
    let custody = items
        + 1
        + timeline[items + 1..]
            .iter()
            .position(|(what, _)| *what == "custody")?;
    let (_, done) = timeline[custody + 1..]
        .iter()
        .find(|(what, _)| *what != "progress")
        .filter(|(what, _)| *what == "return-items" || (complete && *what == "end"))?;
    let (_, start) = timeline[items];
    Some(Duration::from_millis(done.checked_sub(start)?))
}

/// Each route's last samples, kept in the Station state database.
#[derive(Debug)]
pub struct MeasuredRates {
    connection: Connection,
    window: usize,
    /// `None` when the store can't be read back: every rate is the
    /// estimate and nothing is saved.
    routes: Option<BTreeMap<String, VecDeque<ThroughputSample>>>,
    unknown: Option<String>,
}

impl MeasuredRates {
    /// Open the samples in the database at `path`, keeping `window` per
    /// route. An error means the database can't be opened or the table
    /// can't be made; samples that can't be read back give a store whose
    /// every rate is the estimate.
    pub fn open(path: &Path, window: usize) -> Result<Self, String> {
        let connection = Connection::open(path).map_err(|e| e.to_string())?;
        connection
            .busy_timeout(Duration::from_secs(5))
            .map_err(|e| e.to_string())?;
        connection
            .execute_batch(CREATE)
            .map_err(|e| e.to_string())?;
        Ok(Self::with_connection(connection, window))
    }

    /// [`Self::open`] on a connection whose table exists.
    pub fn with_connection(connection: Connection, window: usize) -> Self {
        let window = window.max(1);
        match load(&connection, window) {
            Ok(routes) => Self {
                connection,
                window,
                routes: Some(routes),
                unknown: None,
            },
            Err(reason) => Self {
                connection,
                window,
                routes: None,
                unknown: Some(reason),
            },
        }
    }

    /// One line for the start-up log.
    pub fn summary(&self) -> String {
        match (&self.routes, &self.unknown) {
            (Some(routes), _) => format!(
                "measured throughput: {} route(s) sampled, last {} call(s) each",
                routes.len(),
                self.window
            ),
            (None, reason) => format!(
                "measured throughput: samples unknown ({}): every cost is the estimate",
                reason.as_deref().unwrap_or("unreadable")
            ),
        }
    }

    /// The rate `peer`'s items are costed at: measured over its samples,
    /// at least 1 bit/s and at most [`BAND2_ESTIMATE_BPS_MAX`], or
    /// `estimate_bps` when it has none.
    pub fn rate(&self, peer: &str, estimate_bps: u64) -> Rate {
        let Some(samples) = self.routes.as_ref().and_then(|r| r.get(peer)) else {
            return Rate::Estimated(estimate_bps);
        };
        match window_bps(samples) {
            Some(bps) => Rate::Measured(bps.clamp(1, BAND2_ESTIMATE_BPS_MAX)),
            None => Rate::Estimated(estimate_bps),
        }
    }

    /// Save `sample` for `peer`, then use it. An error is a failed save, or
    /// a store that can't be read back: the sample is dropped and the
    /// route's rate is unchanged.
    pub fn record(&mut self, peer: &str, sample: ThroughputSample) -> Result<(), String> {
        let Some(routes) = self.routes.as_mut() else {
            return Err(format!(
                "samples unknown ({}); not saved",
                self.unknown.as_deref().unwrap_or("unreadable")
            ));
        };
        save(&mut self.connection, peer, sample, self.window).map_err(|e| e.to_string())?;
        let samples = routes.entry(peer.to_string()).or_default();
        samples.push_back(sample);
        while samples.len() > self.window {
            samples.pop_front();
        }
        Ok(())
    }
}

/// Total bytes over total time of the samples with elapsed time; `None`
/// when no sample has any.
fn window_bps(samples: &VecDeque<ThroughputSample>) -> Option<u64> {
    let (bytes, nanos) =
        samples
            .iter()
            .filter(|s| !s.elapsed.is_zero())
            .fold((0u128, 0u128), |(b, n), s| {
                (
                    b.saturating_add(u128::from(s.delivered_bytes)),
                    n.saturating_add(s.elapsed.as_nanos()),
                )
            });
    if nanos == 0 {
        return None;
    }
    let bps = bytes.saturating_mul(8).saturating_mul(1_000_000_000) / nanos;
    Some(u64::try_from(bps).unwrap_or(u64::MAX))
}

fn load(
    connection: &Connection,
    window: usize,
) -> Result<BTreeMap<String, VecDeque<ThroughputSample>>, String> {
    let mut statement = connection
        .prepare(
            "SELECT peer, delivered_bytes, elapsed_ms FROM ocp_route_throughput ORDER BY peer, seq",
        )
        .map_err(|e| e.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    let mut routes: BTreeMap<String, VecDeque<ThroughputSample>> = BTreeMap::new();
    for row in rows {
        let (peer, bytes, ms) = row.map_err(|e| e.to_string())?;
        let (Ok(bytes), Ok(ms)) = (u64::try_from(bytes), u64::try_from(ms)) else {
            return Err(format!("{TABLE}: a negative value for {peer}"));
        };
        let samples = routes.entry(peer).or_default();
        samples.push_back(ThroughputSample {
            delivered_bytes: bytes,
            elapsed: Duration::from_millis(ms),
        });
        if samples.len() > window {
            samples.pop_front();
        }
    }
    Ok(routes)
}

fn save(
    connection: &mut Connection,
    peer: &str,
    sample: ThroughputSample,
    window: usize,
) -> rusqlite::Result<()> {
    let bytes = i64::try_from(sample.delivered_bytes).unwrap_or(i64::MAX);
    let ms = i64::try_from(sample.elapsed.as_millis()).unwrap_or(i64::MAX);
    let keep = i64::try_from(window).unwrap_or(i64::MAX);
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let seq: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM ocp_route_throughput WHERE peer = ?1",
        params![peer],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO ocp_route_throughput(peer, seq, delivered_bytes, elapsed_ms) \
         VALUES (?1, ?2, ?3, ?4)",
        params![peer, seq, bytes, ms],
    )?;
    tx.execute(
        "DELETE FROM ocp_route_throughput WHERE peer = ?1 AND seq <= ?2",
        params![peer, seq.saturating_sub(keep)],
    )?;
    tx.commit()
}

#[cfg(test)]
mod tests;
