//! ADR-007 HF link-capacity tiers for the scheduler (ADR-008 follow-on; see
//! `docs/LEASE_CONTROLLER.md`).
//!
//! Classifies delivered link throughput into ADR-007's five tiers and turns
//! a tier into scheduler cost: "As available throughput falls,
//! payload-size cost and relay cost should increase sharply" (ADR-007,
//! Scheduler principle). Capacity tier alters cost and, in survival mode,
//! defers background content; it is never a transmit permission, and it
//! does not touch Emergency, which `classify` keeps outside `TrafficClass`.
//!
//! ADR-007's tier boundaries are "initial policy values" that field
//! evidence may tune, so they are an explicit [`TierThresholds`] input with
//! the ADR's values available as [`TierThresholds::adr007_initial`]. ADR-007
//! names no numeric weighting function, so [`TierWeights`] has no default
//! at all: every multiplier is a required, validated input, like
//! `lease::LeasePolicy`.
//!
//! Throughput is what was delivered over a measured span
//! ([`ThroughputSample`]), not a modem's nominal rate. A span with no
//! elapsed time carries no evidence and classifies to nothing: an unknown
//! link is reported as unknown, never as a normal one. Nothing here
//! measures a link or keys a radio. The daemon makes [`ThroughputSample`]s
//! for Band 2 costs ([`crate::ocp_throughput`], station #805) and, since
//! station #817, classifies a route's fresh samples into its tier
//! (`MeasuredRates::tier`) for each placed call's Band 2 cost and
//! eligibility (`ocp_scheduler::band2_item`, `ocp_scheduler::tier_admits`).

use crate::classify::TrafficClass;
use std::collections::VecDeque;
use std::time::Duration;

/// ADR-007 tiers, lowest capacity first, so `Ord` follows capacity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapacityTier {
    /// Tier 0, below the Tier 1 threshold (ADR-007: < 0.1 kbps).
    Survival,
    /// Tier 1 (ADR-007: 0.1 to < 0.3 kbps).
    Severe,
    /// Tier 2 (ADR-007: 0.3 to < 1 kbps).
    Constrained,
    /// Tier 3 (ADR-007: 1 to < 3 kbps).
    Normal,
    /// Tier 4 (ADR-007: >= 3 kbps).
    Unrestricted,
}

impl CapacityTier {
    /// ADR-007's tier number, 0 (survival) to 4.
    pub fn number(self) -> u8 {
        match self {
            CapacityTier::Survival => 0,
            CapacityTier::Severe => 1,
            CapacityTier::Constrained => 2,
            CapacityTier::Normal => 3,
            CapacityTier::Unrestricted => 4,
        }
    }

    fn index(self) -> usize {
        usize::from(self.number())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TierPolicyError {
    /// A tier threshold was zero; Tier 0 has no lower bound to configure.
    ZeroThreshold,
    /// Thresholds must rise strictly from Tier 1 to Tier 4.
    ThresholdsNotIncreasing,
    /// A cost multiplier below 100 % would make a tier cheaper than its
    /// measured airtime.
    WeightBelowOne,
    /// A multiplier for a better tier exceeds the one for a worse tier;
    /// ADR-007 has cost rise as capacity falls, never the reverse.
    WeightsNotMonotonic,
    /// An estimator window of zero samples.
    ZeroWindow,
}

/// Lower bounds, in delivered bits per second, of Tiers 1 to 4. Anything
/// below `tier1_min_bps` is Tier 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierThresholds {
    min_bps: [u64; 4],
}

impl TierThresholds {
    pub fn new(
        tier1_min_bps: u64,
        tier2_min_bps: u64,
        tier3_min_bps: u64,
        tier4_min_bps: u64,
    ) -> Result<Self, TierPolicyError> {
        let min_bps = [tier1_min_bps, tier2_min_bps, tier3_min_bps, tier4_min_bps];
        if min_bps.contains(&0) {
            return Err(TierPolicyError::ZeroThreshold);
        }
        if min_bps.windows(2).any(|w| w[0] >= w[1]) {
            return Err(TierPolicyError::ThresholdsNotIncreasing);
        }
        Ok(Self { min_bps })
    }

    /// ADR-007's initial values: 0.1, 0.3, 1 and 3 kbps.
    pub fn adr007_initial() -> Self {
        Self {
            min_bps: [100, 300, 1_000, 3_000],
        }
    }

    pub fn tier_for_bps(&self, delivered_bps: u64) -> CapacityTier {
        match self
            .min_bps
            .iter()
            .filter(|&&min| delivered_bps >= min)
            .count()
        {
            0 => CapacityTier::Survival,
            1 => CapacityTier::Severe,
            2 => CapacityTier::Constrained,
            3 => CapacityTier::Normal,
            _ => CapacityTier::Unrestricted,
        }
    }
}

/// Bytes the link actually delivered over a measured span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThroughputSample {
    pub delivered_bytes: u64,
    pub elapsed: Duration,
}

impl ThroughputSample {
    /// Delivered bits per second, rounded down; `None` for a span with no
    /// elapsed time, which is not evidence of any rate.
    pub fn delivered_bps(&self) -> Option<u64> {
        rate_bps(u128::from(self.delivered_bytes), self.elapsed.as_nanos())
    }

    pub fn tier(&self, thresholds: &TierThresholds) -> Option<CapacityTier> {
        self.delivered_bps().map(|bps| thresholds.tier_for_bps(bps))
    }
}

fn rate_bps(bytes: u128, nanos: u128) -> Option<u64> {
    if nanos == 0 {
        return None;
    }
    let bps = bytes.saturating_mul(8).saturating_mul(1_000_000_000) / nanos;
    Some(u64::try_from(bps).unwrap_or(u64::MAX))
}

/// Tier from the last `window` samples taken together (total bytes over
/// total time), so one short burst cannot lift a slow link into a better
/// tier and one stalled exchange cannot drop a good link to survival.
#[derive(Clone, Debug)]
pub struct TierEstimator {
    thresholds: TierThresholds,
    window: usize,
    samples: VecDeque<ThroughputSample>,
}

impl TierEstimator {
    pub fn new(thresholds: TierThresholds, window: usize) -> Result<Self, TierPolicyError> {
        if window == 0 {
            return Err(TierPolicyError::ZeroWindow);
        }
        Ok(Self {
            thresholds,
            window,
            samples: VecDeque::with_capacity(window),
        })
    }

    pub fn record(&mut self, sample: ThroughputSample) {
        if self.samples.len() == self.window {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
    }

    /// Delivered bits per second over the window; `None` until some sample
    /// has elapsed time.
    pub fn delivered_bps(&self) -> Option<u64> {
        // A zero-duration sample is no evidence (as for a single sample), so
        // its bytes must not count either.
        let (bytes, nanos) = self.samples.iter().filter(|s| !s.elapsed.is_zero()).fold(
            (0u128, 0u128),
            |(b, n), s| {
                (
                    b.saturating_add(u128::from(s.delivered_bytes)),
                    n.saturating_add(s.elapsed.as_nanos()),
                )
            },
        );
        rate_bps(bytes, nanos)
    }

    /// `None` means no evidence yet: the caller decides what an unmeasured
    /// link gets, and must not read it as a normal link.
    pub fn tier(&self) -> Option<CapacityTier> {
        self.delivered_bps()
            .map(|bps| self.thresholds.tier_for_bps(bps))
    }
}

/// Per-tier cost multipliers in percent (100 = measured airtime unchanged),
/// indexed by tier number 0 to 4. `payload_pct` applies to every payload
/// item; `relay_pct` applies on top of it to relay work.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierWeights {
    payload_pct: [u32; 5],
    relay_pct: [u32; 5],
}

impl TierWeights {
    /// Both arrays run from Tier 0 to Tier 4. Every value must be at least
    /// 100 and must not rise from a worse tier to a better one.
    pub fn new(payload_pct: [u32; 5], relay_pct: [u32; 5]) -> Result<Self, TierPolicyError> {
        for weights in [&payload_pct, &relay_pct] {
            if weights.iter().any(|&w| w < 100) {
                return Err(TierPolicyError::WeightBelowOne);
            }
            if weights.windows(2).any(|w| w[1] > w[0]) {
                return Err(TierPolicyError::WeightsNotMonotonic);
            }
        }
        Ok(Self {
            payload_pct,
            relay_pct,
        })
    }

    /// Scheduler cost of `airtime` in `tier`. Saturates rather than wraps.
    pub fn scaled(&self, airtime: Duration, tier: CapacityTier, relay: bool) -> Duration {
        let mut nanos = airtime
            .as_nanos()
            .saturating_mul(u128::from(self.payload_pct[tier.index()]))
            / 100;
        if relay {
            nanos = nanos.saturating_mul(u128::from(self.relay_pct[tier.index()])) / 100;
        }
        let secs = u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX);
        if secs == u64::MAX {
            return Duration::MAX;
        }
        Duration::new(secs, (nanos % 1_000_000_000) as u32)
    }
}

/// Whether a classified kind of work may be scheduled at all in `tier`.
/// Only survival mode defers anything here, and only background content
/// (ADR-007: "News/content feeds and other background content" are normally
/// suppressed or deferred). Everything else stays eligible and is shaped by
/// [`TierWeights`]; ADR-007's survival relay rule needs per-message facts
/// (reachability, partial transfer, age) this function does not have.
pub fn tier_allows(tier: CapacityTier, class: TrafficClass) -> bool {
    !(tier == CapacityTier::Survival && class == TrafficClass::Background)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(bytes: u64, ms: u64) -> ThroughputSample {
        ThroughputSample {
            delivered_bytes: bytes,
            elapsed: Duration::from_millis(ms),
        }
    }

    fn weights() -> TierWeights {
        TierWeights::new([800, 400, 200, 120, 100], [1_000, 400, 200, 100, 100]).unwrap()
    }

    #[test]
    fn adr007_boundaries() {
        let t = TierThresholds::adr007_initial();
        for (bps, tier) in [
            (0, CapacityTier::Survival),
            (99, CapacityTier::Survival),
            (100, CapacityTier::Severe),
            (299, CapacityTier::Severe),
            (300, CapacityTier::Constrained),
            (999, CapacityTier::Constrained),
            (1_000, CapacityTier::Normal),
            (2_999, CapacityTier::Normal),
            (3_000, CapacityTier::Unrestricted),
            (u64::MAX, CapacityTier::Unrestricted),
        ] {
            assert_eq!(t.tier_for_bps(bps), tier, "{bps} bps");
        }
        assert_eq!(CapacityTier::Survival.number(), 0);
        assert_eq!(CapacityTier::Unrestricted.number(), 4);
        assert!(CapacityTier::Survival < CapacityTier::Unrestricted);
    }

    #[test]
    fn thresholds_are_validated() {
        assert_eq!(
            TierThresholds::new(0, 300, 1_000, 3_000),
            Err(TierPolicyError::ZeroThreshold)
        );
        assert_eq!(
            TierThresholds::new(100, 100, 1_000, 3_000),
            Err(TierPolicyError::ThresholdsNotIncreasing)
        );
        assert_eq!(
            TierThresholds::new(100, 300, 1_000, 3_000),
            Ok(TierThresholds::adr007_initial())
        );
    }

    #[test]
    fn sample_rate_and_unknown() {
        // 497 bytes in 68 s (an early lab call) is about 58 bps, Tier 0.
        let lab = sample(497, 68_000);
        assert_eq!(lab.delivered_bps(), Some(58));
        assert_eq!(
            lab.tier(&TierThresholds::adr007_initial()),
            Some(CapacityTier::Survival)
        );
        // No elapsed time is no evidence, not an infinitely fast link.
        assert_eq!(sample(1_000, 0).delivered_bps(), None);
        assert_eq!(
            sample(1_000, 0).tier(&TierThresholds::adr007_initial()),
            None
        );
        // A span that delivered nothing is survival, not unknown.
        assert_eq!(
            sample(0, 1_000).tier(&TierThresholds::adr007_initial()),
            Some(CapacityTier::Survival)
        );
        assert_eq!(sample(u64::MAX, 1).delivered_bps(), Some(u64::MAX));
    }

    #[test]
    fn estimator_ignores_bytes_of_zero_duration_samples() {
        let mut e = TierEstimator::new(TierThresholds::adr007_initial(), 3).unwrap();
        e.record(sample(1, 1_000));
        e.record(sample(1_000, 0));
        assert_eq!(e.delivered_bps(), Some(8));
        assert_eq!(e.tier(), Some(CapacityTier::Survival));
    }

    #[test]
    fn estimator_uses_the_window_as_a_whole() {
        let mut e = TierEstimator::new(TierThresholds::adr007_initial(), 3).unwrap();
        assert_eq!(e.tier(), None);
        e.record(sample(0, 0));
        assert_eq!(e.tier(), None);
        // Totals over the window: 4,500 bytes in 11 s is about 3.3 kbps.
        e.record(sample(4_000, 10_000));
        e.record(sample(500, 1_000));
        assert_eq!(e.delivered_bps(), Some(3_272));
        // A stalled minute drags the whole window down (the empty first
        // sample falls out): 4,500 bytes in 71 s.
        e.record(sample(0, 60_000));
        assert_eq!(e.delivered_bps(), Some(507));
        assert_eq!(e.tier(), Some(CapacityTier::Constrained));
        assert_eq!(
            TierEstimator::new(TierThresholds::adr007_initial(), 0).err(),
            Some(TierPolicyError::ZeroWindow)
        );
    }

    #[test]
    fn weights_are_validated() {
        assert_eq!(
            TierWeights::new([100, 100, 100, 100, 99], [100; 5]),
            Err(TierPolicyError::WeightBelowOne)
        );
        assert_eq!(
            TierWeights::new([100, 200, 100, 100, 100], [100; 5]),
            Err(TierPolicyError::WeightsNotMonotonic)
        );
        assert_eq!(
            TierWeights::new([100; 5], [100, 100, 100, 100, 150]),
            Err(TierPolicyError::WeightsNotMonotonic)
        );
        assert!(TierWeights::new([100; 5], [100; 5]).is_ok());
    }

    #[test]
    fn cost_rises_as_capacity_falls_and_relay_more_so() {
        let w = weights();
        let ten = Duration::from_secs(10);
        let tiers = [
            CapacityTier::Unrestricted,
            CapacityTier::Normal,
            CapacityTier::Constrained,
            CapacityTier::Severe,
            CapacityTier::Survival,
        ];
        let local: Vec<_> = tiers.iter().map(|&t| w.scaled(ten, t, false)).collect();
        let relay: Vec<_> = tiers.iter().map(|&t| w.scaled(ten, t, true)).collect();
        assert_eq!(local[0], ten);
        assert!(local.windows(2).all(|p| p[0] <= p[1]));
        assert!(relay.windows(2).all(|p| p[0] <= p[1]));
        assert_eq!(local[4], Duration::from_secs(80));
        assert_eq!(relay[4], Duration::from_secs(800));
        for (l, r) in local.iter().zip(&relay) {
            assert!(r >= l);
        }
        assert_eq!(
            w.scaled(Duration::MAX, CapacityTier::Survival, true),
            Duration::MAX
        );
    }

    #[test]
    fn only_survival_defers_and_only_background() {
        let classes = [
            TrafficClass::NecessaryRouteSetup,
            TrafficClass::PublicCoordination,
            TrafficClass::OrdinaryMail,
            TrafficClass::Background,
        ];
        for tier in [
            CapacityTier::Severe,
            CapacityTier::Constrained,
            CapacityTier::Normal,
            CapacityTier::Unrestricted,
        ] {
            for class in classes {
                assert!(tier_allows(tier, class));
            }
        }
        for class in classes {
            assert_eq!(
                tier_allows(CapacityTier::Survival, class),
                class != TrafficClass::Background
            );
        }
    }
}
