use super::*;
use crate::ocp::session::{PeerAuthStatus, SessionEnd};
use crate::ocp::wire::CustodyStatus;

/// When the tests' samples are taken.
const NOW: i64 = 1_800_000_000;

fn temp_db(tag: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "oceanmail-throughput-{tag}-{}.sqlite",
        uuid::Uuid::new_v4()
    ))
}

fn report(
    sent: u64,
    custody: Vec<Option<CustodyStatus>>,
    timeline: &[(&'static str, u64)],
) -> CallerReport {
    CallerReport {
        peer_station: Some("peerb".into()),
        version: Some((0, 2)),
        peer_auth: PeerAuthStatus::Unauthenticated,
        custody,
        item_bytes_sent: sent,
        item_bytes_received: 0,
        item_bytes_sent_by_fp: Default::default(),
        item_bytes_received_by_fp: Default::default(),
        turns: 0,
        peer_progress: vec![],
        peer_offered: 0,
        wanted_from_peer: 0,
        declined: 0,
        custody_given: vec![],
        progress_received: 0,
        progress_sent: 0,
        timeline: timeline.to_vec(),
        tx_ms: None,
        ptt_keydowns: 0,
        end: SessionEnd::Complete,
    }
}

fn sample(bytes: u64, ms: u64) -> ThroughputSample {
    ThroughputSample {
        delivered_bytes: bytes,
        elapsed: Duration::from_millis(ms),
    }
}

const STORED: Option<CustodyStatus> = Some(CustodyStatus::Stored);

/// A caller's report as `report`, ended with `end`.
fn ended(mut rep: CallerReport, end: SessionEnd) -> CallerReport {
    rep.end = end;
    rep
}

/// The span runs from `items` to the first mark after `custody`, past any
/// `progress` marks: the peer's CUSTODY ends it, not our last write. At
/// 0.2 the caller starts `return-items` once the CUSTODY is read.
#[test]
fn a_call_is_sampled_from_items_until_the_custody_came_back() {
    let timeline = [
        ("hello", 0),
        ("offer", 100),
        ("want", 300),
        ("items", 1_000),
        ("progress", 2_000),
        ("custody", 3_000),
        ("progress", 3_500),
        ("return-items", 5_000),
        ("end", 6_100),
    ];
    assert_eq!(
        sample_of_call(&report(2_000, vec![STORED], &timeline)),
        Some(sample(2_000, 4_000))
    );
    // Even when the return direction then breaks: the CUSTODY was read.
    let broke_later = ended(
        report(2_000, vec![STORED], &timeline),
        SessionEnd::LinkClosed {
            phase: "return-items",
        },
    );
    assert_eq!(sample_of_call(&broke_later), Some(sample(2_000, 4_000)));
    // At 0.1 there is no return direction: `end` follows `custody`, and a
    // session that completed read the CUSTODY.
    let v01 = [("items", 200), ("custody", 900), ("end", 1_200)];
    assert_eq!(
        sample_of_call(&report(500, vec![Some(CustodyStatus::Refused)], &v01)),
        Some(sample(500, 1_000))
    );
}

/// Codex P2 on #820: an item the peer already held, or refused, is
/// answered in a CUSTODY before WANT, so `custody` has a record even when
/// the link then drops while the CUSTODY for the sent items is awaited.
/// The `end` after `custody` of a session that did not complete proves
/// nothing crossed: no sample.
#[test]
fn custody_from_before_the_items_is_no_evidence() {
    let dropped_in_custody = [
        ("offer", 0),
        ("want", 300),
        ("items", 1_000),
        ("custody", 2_000),
        ("end", 9_000),
    ];
    for end in [
        SessionEnd::LinkClosed { phase: "custody" },
        SessionEnd::GuardTimeout { phase: "custody" },
        SessionEnd::Preempted { phase: "custody" },
    ] {
        let rep = ended(
            report(900, vec![STORED, None], &dropped_in_custody),
            end.clone(),
        );
        assert_eq!(sample_of_call(&rep), None, "{end:?}");
    }
    // The same call, with the CUSTODY read: sampled.
    let read = [
        ("offer", 0),
        ("want", 300),
        ("items", 1_000),
        ("custody", 2_000),
        ("return-items", 3_000),
        ("end", 9_000),
    ];
    assert_eq!(
        sample_of_call(&report(900, vec![STORED, STORED], &read)),
        Some(sample(900, 2_000))
    );
}

/// No sample without evidence: nothing sent, no CUSTODY back, a session
/// that ended before custody, or a zero-length span.
#[test]
fn a_call_without_evidence_of_a_rate_leaves_no_sample() {
    let full = [("items", 1_000), ("custody", 2_000), ("end", 3_000)];
    // Nothing sent.
    assert_eq!(sample_of_call(&report(0, vec![STORED], &full)), None);
    // No custody came back for anything.
    assert_eq!(sample_of_call(&report(900, vec![None, None], &full)), None);
    assert_eq!(sample_of_call(&report(900, vec![], &full)), None);
    // The link dropped in items: no custody phase.
    let dropped = [("items", 1_000), ("progress", 1_500), ("end", 2_000)];
    assert_eq!(sample_of_call(&report(900, vec![STORED], &dropped)), None);
    // In custody, and nothing after it.
    let waiting = [("items", 1_000), ("custody", 2_000), ("progress", 2_500)];
    assert_eq!(sample_of_call(&report(900, vec![STORED], &waiting)), None);
    // A zero-length items phase carries no rate.
    let instant = [("items", 1_000), ("custody", 1_000), ("end", 1_000)];
    assert_eq!(sample_of_call(&report(900, vec![STORED], &instant)), None);
    // A timeline that runs backward is not trusted.
    let backward = [("items", 5_000), ("custody", 6_000), ("end", 4_000)];
    assert_eq!(sample_of_call(&report(900, vec![STORED], &backward)), None);
}

/// Without a sample the route is costed at the estimate. The window is
/// taken together, as the tier estimator does: total bytes over total
/// time, so one fast call doesn't make a slow route cheap.
#[test]
fn a_route_is_measured_over_its_window_and_estimated_without_one() {
    let path = temp_db("window");
    let mut rates = MeasuredRates::open(&path, 3).unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Estimated(1_000));
    // 1 000 bytes in 4 s: 2 000 bit/s.
    rates.record("peerb", sample(1_000, 4_000), NOW).unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(2_000));
    // Plus 9 000 bytes in 1 s: 10 000 bytes in 5 s, 16 000 bit/s.
    rates.record("peerb", sample(9_000, 1_000), NOW).unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(16_000));
    // Another route is not affected.
    assert_eq!(rates.rate("peerc", 1_000), Rate::Estimated(1_000));
    // Past the window, the oldest sample goes.
    rates.record("peerb", sample(100, 1_000), NOW).unwrap();
    rates.record("peerb", sample(100, 1_000), NOW).unwrap();
    // 9 000 + 100 + 100 bytes in 3 s.
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(9_200 * 8 / 3));
    let _ = std::fs::remove_file(&path);
}

/// A single huge sample is still within bounds: never above the highest
/// rate the policy accepts for the estimate, never below 1 bit/s.
#[test]
fn a_measured_rate_stays_within_the_policy_bounds() {
    let path = temp_db("bounds");
    let mut rates = MeasuredRates::open(&path, 4).unwrap();
    rates.record("fast", sample(u64::MAX / 2, 1), NOW).unwrap();
    assert_eq!(
        rates.rate("fast", 1_000),
        Rate::Measured(BAND2_ESTIMATE_BPS_MAX)
    );
    rates.record("slow", sample(1, 3_600_000), NOW).unwrap();
    assert_eq!(rates.rate("slow", 1_000), Rate::Measured(1));
    let _ = std::fs::remove_file(&path);
}

/// Samples are saved before they are used, at most the window per route,
/// and a restart reads them back.
#[test]
fn samples_survive_a_restart_and_keep_to_the_window() {
    let path = temp_db("restart");
    {
        let mut rates = MeasuredRates::open(&path, 2).unwrap();
        for ms in [1_000, 2_000, 4_000] {
            rates.record("peerb", sample(1_000, ms), NOW).unwrap();
        }
        rates.record("peerc", sample(500, 1_000), NOW).unwrap();
    }
    let rates = MeasuredRates::open(&path, 2).unwrap();
    // The last two of peerb: 2 000 bytes in 6 s.
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(2_000 * 8 / 6));
    assert_eq!(rates.rate("peerc", 1_000), Rate::Measured(4_000));
    assert_eq!(
        rates.summary(),
        "measured throughput: 2 route(s) sampled, last 2 call(s) each"
    );
    let rows: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM ocp_route_throughput WHERE peer = 'peerb'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 2, "only the window is kept");
    // A smaller window after a restart uses the newest samples only.
    let rates = MeasuredRates::open(&path, 1).unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(2_000));
    let _ = std::fs::remove_file(&path);
}

/// Losing the samples falls back to the estimate, never to a free cost.
#[test]
fn cleared_samples_fall_back_to_the_estimate() {
    let path = temp_db("cleared");
    {
        let mut rates = MeasuredRates::open(&path, 4).unwrap();
        rates
            .record("peerb", sample(1_000_000, 1_000), NOW)
            .unwrap();
        assert!(rates.rate("peerb", 1_000).is_measured());
    }
    Connection::open(&path)
        .unwrap()
        .execute("DELETE FROM ocp_route_throughput", [])
        .unwrap();
    let rates = MeasuredRates::open(&path, 4).unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Estimated(1_000));
    let _ = std::fs::remove_file(&path);
}

/// Samples that can't be read back: every rate is the estimate, and no
/// new sample is saved or used (D2 on #21).
#[test]
fn unreadable_samples_cost_at_the_estimate_and_save_nothing() {
    let path = temp_db("unreadable");
    {
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch(CREATE).unwrap();
        connection
            .execute(
                "INSERT INTO ocp_route_throughput (peer, seq, delivered_bytes, elapsed_ms) \
                 VALUES ('peerb', 1, -5, 1000)",
                [],
            )
            .unwrap();
    }
    let mut rates = MeasuredRates::open(&path, 4).unwrap();
    assert!(
        rates.summary().contains("samples unknown"),
        "{}",
        rates.summary()
    );
    assert_eq!(rates.rate("peerb", 1_000), Rate::Estimated(1_000));
    assert!(rates.record("peerb", sample(1_000, 1_000), NOW).is_err());
    assert_eq!(rates.rate("peerb", 1_000), Rate::Estimated(1_000));
    let _ = std::fs::remove_file(&path);
}

/// A failed save drops the sample: the rate stays what it was.
#[test]
fn a_sample_that_cannot_be_saved_is_not_used() {
    let path = temp_db("failed-save");
    let mut rates = MeasuredRates::open(&path, 4).unwrap();
    rates.record("peerb", sample(1_000, 8_000), NOW).unwrap();
    // Another connection holds the write lock past the busy timeout.
    rates
        .connection
        .busy_timeout(Duration::from_millis(50))
        .unwrap();
    let blocker = Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE;").unwrap();
    assert!(rates
        .record("peerb", sample(1_000_000, 1_000), NOW)
        .is_err());
    blocker.execute_batch("ROLLBACK;").unwrap();
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(1_000));
    let _ = std::fs::remove_file(&path);
}

// Station #817: a route's capacity tier from its samples.

fn rules() -> TierRules {
    TierRules {
        thresholds: crate::capacity_tier::TierThresholds::adr007_initial(),
        max_age: Duration::from_secs(21_600),
        min_sample_bytes: 4096,
    }
}

/// A sample of `bytes` moved at `bps`.
fn at_bps(bytes: u64, bps: u64) -> ThroughputSample {
    sample(bytes, bytes * 8 * 1000 / bps)
}

/// A deterministic trace: the tier follows the window up and down as
/// calls measure the route, and each step is the window taken together.
#[test]
fn the_tier_moves_up_and_down_with_the_route() {
    let path = temp_db("tier-trace");
    let mut rates = MeasuredRates::open(&path, 3).unwrap();
    let tier = |r: &MeasuredRates, now| r.tier("peerb", now, &rules());
    assert_eq!(tier(&rates, NOW), RouteTier::Unknown);
    assert_eq!(RouteTier::Unknown.applied(), CapacityTier::Survival);
    let mut now = NOW;
    let mut trace = Vec::new();
    for bps in [500, 500, 4_000, 4_000, 4_000, 150, 150, 150, 50] {
        rates.record("peerb", at_bps(40_000, bps), now).unwrap();
        trace.push(tier(&rates, now).applied().number());
        now += 600;
    }
    // Window of 3, total bytes over total time: 500 bit/s is Tier 2; one
    // fast call does not lift it (about 857 bit/s), two lift it to Tier 3,
    // three to Tier 4; slow calls bring it down a step at a time (418,
    // 214, 150 bit/s) and a slower one to survival.
    assert_eq!(trace, [2, 2, 2, 3, 4, 2, 1, 1, 0]);
    // A restart reads the same tier back.
    drop(rates);
    let rates = MeasuredRates::open(&path, 3).unwrap();
    assert_eq!(
        tier(&rates, now - 600),
        RouteTier::Measured(CapacityTier::Survival)
    );
    let _ = std::fs::remove_file(&path);
}

/// Only stale samples: unknown, applied as survival, never as the tier
/// they once showed. A sample stamped in the future is no evidence either.
#[test]
fn stale_samples_give_no_tier() {
    let path = temp_db("tier-stale");
    let mut rates = MeasuredRates::open(&path, 3).unwrap();
    rates.record("peerb", at_bps(40_000, 4_000), NOW).unwrap();
    let max = 21_600;
    assert_eq!(
        rates.tier("peerb", NOW + max - 1, &rules()),
        RouteTier::Measured(CapacityTier::Unrestricted)
    );
    assert_eq!(rates.tier("peerb", NOW + max, &rules()), RouteTier::Unknown);
    assert_eq!(rates.tier("peerb", NOW - 1, &rules()), RouteTier::Unknown);
    // The rate still uses the sample: cost is not tier.
    assert!(rates.rate("peerb", 1_000).is_measured());
    // A fresh slow sample is the only evidence: the stale fast one doesn't
    // lift it.
    rates
        .record("peerb", at_bps(40_000, 150), NOW + max)
        .unwrap();
    assert_eq!(
        rates.tier("peerb", NOW + max, &rules()),
        RouteTier::Measured(CapacityTier::Severe)
    );
    let _ = std::fs::remove_file(&path);
}

/// A sample with too few bytes is mostly turnaround: it doesn't count
/// toward the tier, though it still costs Band 2 items.
#[test]
fn small_samples_do_not_count_toward_the_tier() {
    let path = temp_db("tier-small");
    let mut rates = MeasuredRates::open(&path, 3).unwrap();
    rates.record("peerb", sample(100, 10_000), NOW).unwrap();
    assert_eq!(rates.tier("peerb", NOW, &rules()), RouteTier::Unknown);
    assert_eq!(rates.rate("peerb", 1_000), Rate::Measured(80));
    rates.record("peerb", at_bps(4096, 2_000), NOW).unwrap();
    assert_eq!(
        rates.tier("peerb", NOW, &rules()),
        RouteTier::Measured(CapacityTier::Normal)
    );
    let _ = std::fs::remove_file(&path);
}

/// A cleared database, or samples that can't be read back: unknown, so
/// survival, never a free or fast route.
#[test]
fn cleared_or_unreadable_samples_give_no_tier() {
    let path = temp_db("tier-cleared");
    {
        let mut rates = MeasuredRates::open(&path, 3).unwrap();
        rates.record("peerb", at_bps(40_000, 4_000), NOW).unwrap();
    }
    Connection::open(&path)
        .unwrap()
        .execute("DELETE FROM ocp_route_throughput", [])
        .unwrap();
    let rates = MeasuredRates::open(&path, 3).unwrap();
    assert_eq!(rates.tier("peerb", NOW, &rules()), RouteTier::Unknown);
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO ocp_route_throughput VALUES ('peerb', 1, -1, 1000, ?1)",
            [NOW],
        )
        .unwrap();
    let rates = MeasuredRates::open(&path, 3).unwrap();
    assert_eq!(rates.tier("peerb", NOW, &rules()), RouteTier::Unknown);
    let _ = std::fs::remove_file(&path);
}

/// A table from before `sampled_at_unix` gets the column; its rows count
/// as stale, and new samples are stamped.
#[test]
fn a_table_without_sample_times_is_upgraded_and_stale() {
    let path = temp_db("tier-upgrade");
    {
        let c = Connection::open(&path).unwrap();
        c.execute_batch(
            "CREATE TABLE ocp_route_throughput (peer TEXT NOT NULL, seq INTEGER NOT NULL, \
             delivered_bytes INTEGER NOT NULL, elapsed_ms INTEGER NOT NULL, \
             PRIMARY KEY (peer, seq)); \
             INSERT INTO ocp_route_throughput VALUES ('peerb', 1, 40000, 80);",
        )
        .unwrap();
    }
    let mut rates = MeasuredRates::open(&path, 3).unwrap();
    assert!(rates.rate("peerb", 1_000).is_measured());
    assert_eq!(rates.tier("peerb", NOW, &rules()), RouteTier::Unknown);
    rates.record("peerb", at_bps(40_000, 500), NOW).unwrap();
    drop(rates);
    let rates = MeasuredRates::open(&path, 3).unwrap();
    assert_eq!(
        rates.tier("peerb", NOW, &rules()),
        RouteTier::Measured(CapacityTier::Constrained)
    );
    let _ = std::fs::remove_file(&path);
}
