//! Provisional operating values for the scheduler, repair and radio-borrow
//! policies, and where the daemon reads them from.
//!
//! The policy modules ([`crate::delivery_repair`], [`crate::route_admission`],
//! [`crate::band2_fairness`], [`crate::lease`], [`crate::capacity_tier`],
//! [`crate::radio_borrow`], [`crate::rendezvous`], [`crate::gateway_policy`])
//! deliberately have no
//! defaults: ADR-005, ADR-007, ADR-008 and ADR-012 leave these numbers to
//! measurement. A daemon that uses them still needs a value for each, so
//! this module holds one documented starting value per setting, every one
//! overridable by an environment variable (for a packaged Station, in
//! `/etc/default/oceanmail-station`). The values are placeholders chosen to
//! be conservative, not measured results; see `docs/STATION_POLICY_DEFAULTS.md`.
//!
//! Every value goes through the policy module's own constructor, so an
//! override that breaks a module's rules (a backoff cap below its base, a
//! rendezvous guard wider than the window) stops the daemon at start with
//! the variable's name, rather than running with a value nobody chose.
//!
//! Nothing here talks to the radio or sends traffic. Loading the policy at
//! start only proves the values are usable; no dispatcher calls them yet.

use crate::band2_fairness::SelectionPolicy;
use crate::capacity_tier::{TierThresholds, TierWeights};
use crate::delivery_repair::{RepairPolicy, RepairPolicyError};
use crate::gateway_policy::{GatewayMode, GatewayPolicy};
use crate::lease::{LeaseError, LeasePolicy};
use crate::radio_borrow::BorrowPolicy;
use crate::rendezvous::{WindowPolicy, WindowPolicyError};
use crate::route_admission::{AttemptPolicy, AttemptPolicyError};
use std::fmt;
use std::time::Duration;

/// One tunable value: its environment variable, its provisional default,
/// and the decision that leaves it open.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Setting {
    pub key: &'static str,
    pub default: &'static str,
    pub source: &'static str,
}

const fn setting(key: &'static str, default: &'static str, source: &'static str) -> Setting {
    Setting {
        key,
        default,
        source,
    }
}

pub const REPAIR_PATIENCE_SECS: Setting =
    setting("OCEANMAIL_REPAIR_PATIENCE_SECS", "86400", "ADR-005");
pub const REPAIR_PROBE_BACKOFF_BASE_SECS: Setting = setting(
    "OCEANMAIL_REPAIR_PROBE_BACKOFF_BASE_SECS",
    "21600",
    "ADR-005",
);
pub const REPAIR_PROBE_BACKOFF_CAP_SECS: Setting = setting(
    "OCEANMAIL_REPAIR_PROBE_BACKOFF_CAP_SECS",
    "172800",
    "ADR-005",
);
pub const REPAIR_MAX_UNANSWERED_PROBES: Setting =
    setting("OCEANMAIL_REPAIR_MAX_UNANSWERED_PROBES", "5", "ADR-005");
pub const REPAIR_MAX_REINJECTIONS: Setting =
    setting("OCEANMAIL_REPAIR_MAX_REINJECTIONS", "2", "ADR-005");
pub const ROUTE_BACKOFF_BASE_SECS: Setting =
    setting("OCEANMAIL_ROUTE_BACKOFF_BASE_SECS", "60", "ADR-008");
pub const ROUTE_BACKOFF_CAP_SECS: Setting =
    setting("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "3600", "ADR-008");
pub const BAND2_LOCAL_WEIGHT: Setting = setting("OCEANMAIL_BAND2_LOCAL_WEIGHT", "1", "ADR-008");
pub const BAND2_RELAY_WEIGHT: Setting = setting("OCEANMAIL_BAND2_RELAY_WEIGHT", "1", "ADR-008");
pub const BAND2_MAX_TURNS: Setting = setting("OCEANMAIL_BAND2_MAX_TURNS", "16", "ADR-008");
pub const LEASE_SECS: Setting = setting("OCEANMAIL_LEASE_SECS", "600", "ADR-008");
pub const LEASE_CONTROL_CAP_SECS: Setting =
    setting("OCEANMAIL_LEASE_CONTROL_CAP_SECS", "120", "ADR-008");
/// Kept back from a call's payload time for the session's own close
/// (custody, END, BYE), so Band 2 never fills the lease to its edge.
pub const LEASE_TEARDOWN_RESERVE_SECS: Setting =
    setting("OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS", "30", "ADR-008");
/// The link rate Band 2 assumes to turn an item's bytes into airtime on a
/// route with no measured throughput yet ([`crate::ocp_throughput`],
/// station #805, slice 4 of #21).
pub const BAND2_ESTIMATE_BPS: Setting = setting("OCEANMAIL_BAND2_ESTIMATE_BPS", "1000", "ADR-007");
/// The highest [`BAND2_ESTIMATE_BPS`] accepted (station #749), and the
/// highest measured rate a route is costed at (station #805): 10 Mbit/s,
/// far above any HF modem, so a larger value is a typo. Far below the
/// rate (about 5·10¹¹ bit/s) at which a call's Band 2 budget, capped at
/// the batch limit's worth of airtime in whole ms, would round to 0 and
/// a placed call would offer nothing.
pub const BAND2_ESTIMATE_BPS_MAX: u64 = 10_000_000;
pub const TIER_MIN_BPS: Setting = setting("OCEANMAIL_TIER_MIN_BPS", "100,300,1000,3000", "ADR-007");
pub const TIER_PAYLOAD_PCT: Setting = setting(
    "OCEANMAIL_TIER_PAYLOAD_PCT",
    "400,200,150,120,100",
    "ADR-007",
);
pub const TIER_RELAY_PCT: Setting =
    setting("OCEANMAIL_TIER_RELAY_PCT", "200,150,120,100,100", "ADR-007");
pub const TIER_WINDOW_SAMPLES: Setting = setting("OCEANMAIL_TIER_WINDOW_SAMPLES", "5", "ADR-007");
/// Station #817: a throughput sample older than this no longer counts
/// toward a route's tier. A route with none fresher is unknown, which the
/// daemon applies as survival.
pub const TIER_SAMPLE_MAX_AGE_SECS: Setting =
    setting("OCEANMAIL_TIER_SAMPLE_MAX_AGE_SECS", "21600", "ADR-007");
/// Station #817: a sample of fewer item bytes than this does not count
/// toward a tier. Every sample includes one turnaround, so a call with a
/// few small items reads far below the link.
pub const TIER_MIN_SAMPLE_BYTES: Setting =
    setting("OCEANMAIL_TIER_MIN_SAMPLE_BYTES", "4096", "ADR-007");
/// Station #817, ADR-007's survival relay rule: in Tier 0 a relay item of
/// at most this many bytes stays eligible ("a very small message whose
/// airtime cost is low").
pub const TIER_SURVIVAL_SMALL_BYTES: Setting =
    setting("OCEANMAIL_TIER_SURVIVAL_SMALL_BYTES", "1024", "ADR-007");
/// Station #817, ADR-007's survival relay rule: in Tier 0 a relay item
/// queued at least this long stays eligible ("stranded or excessively aged
/// traffic").
pub const TIER_SURVIVAL_STRANDED_SECS: Setting =
    setting("OCEANMAIL_TIER_SURVIVAL_STRANDED_SECS", "86400", "ADR-007");
pub const BORROW_VOICE_LOOKBACK_SECS: Setting =
    setting("OCEANMAIL_BORROW_VOICE_LOOKBACK_SECS", "300", "ADR-012");
/// 2026-01-01T00:00:00Z.
pub const RENDEZVOUS_EPOCH_UNIX_MS: Setting = setting(
    "OCEANMAIL_RENDEZVOUS_EPOCH_UNIX_MS",
    "1767225600000",
    "ADR-012",
);
pub const RENDEZVOUS_INTERVAL_SECS: Setting =
    setting("OCEANMAIL_RENDEZVOUS_INTERVAL_SECS", "1200", "ADR-012");
pub const RENDEZVOUS_LENGTH_SECS: Setting =
    setting("OCEANMAIL_RENDEZVOUS_LENGTH_SECS", "300", "ADR-012");
pub const RENDEZVOUS_GUARD_SECS: Setting =
    setting("OCEANMAIL_RENDEZVOUS_GUARD_SECS", "5", "ADR-012");
/// Station decisions §15: Internet access alone does not make a Station a
/// gateway, so the default offers no ordinary third-party service.
/// Emergency traffic is accepted in every mode (§16).
pub const GATEWAY_MODE: Setting = setting("OCEANMAIL_GATEWAY_MODE", "off", "decisions §15");
pub const GATEWAY_ADVERT_TTL_SECS: Setting =
    setting("OCEANMAIL_GATEWAY_ADVERT_TTL_SECS", "900", "ADR-025");

/// Every setting, in the order the docs and the startup log list them.
pub const SETTINGS: &[Setting] = &[
    REPAIR_PATIENCE_SECS,
    REPAIR_PROBE_BACKOFF_BASE_SECS,
    REPAIR_PROBE_BACKOFF_CAP_SECS,
    REPAIR_MAX_UNANSWERED_PROBES,
    REPAIR_MAX_REINJECTIONS,
    ROUTE_BACKOFF_BASE_SECS,
    ROUTE_BACKOFF_CAP_SECS,
    BAND2_LOCAL_WEIGHT,
    BAND2_RELAY_WEIGHT,
    BAND2_MAX_TURNS,
    LEASE_SECS,
    LEASE_CONTROL_CAP_SECS,
    LEASE_TEARDOWN_RESERVE_SECS,
    BAND2_ESTIMATE_BPS,
    TIER_MIN_BPS,
    TIER_PAYLOAD_PCT,
    TIER_RELAY_PCT,
    TIER_WINDOW_SAMPLES,
    TIER_SAMPLE_MAX_AGE_SECS,
    TIER_MIN_SAMPLE_BYTES,
    TIER_SURVIVAL_SMALL_BYTES,
    TIER_SURVIVAL_STRANDED_SECS,
    BORROW_VOICE_LOOKBACK_SECS,
    RENDEZVOUS_EPOCH_UNIX_MS,
    RENDEZVOUS_INTERVAL_SECS,
    RENDEZVOUS_LENGTH_SECS,
    RENDEZVOUS_GUARD_SECS,
    GATEWAY_MODE,
    GATEWAY_ADVERT_TTL_SECS,
];

/// A setting that could not be used, named by its environment variable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PolicyError {
    pub key: &'static str,
    pub reason: String,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.reason)
    }
}

impl std::error::Error for PolicyError {}

/// Where a value came from, for the startup log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Default,
    Override,
}

/// How the daemon reads a route's capacity tier from its measured
/// throughput and applies it to a placed call (station #817, ADR-007).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TierUse {
    /// [`TIER_SAMPLE_MAX_AGE_SECS`]: never zero.
    pub sample_max_age: Duration,
    /// [`TIER_MIN_SAMPLE_BYTES`].
    pub min_sample_bytes: u64,
    /// [`TIER_SURVIVAL_SMALL_BYTES`].
    pub survival_small_bytes: u64,
    /// [`TIER_SURVIVAL_STRANDED_SECS`].
    pub survival_stranded: Duration,
}

/// The effective, validated policy set.
#[derive(Clone, Debug)]
pub struct StationPolicy {
    pub repair: RepairPolicy,
    pub route_attempts: AttemptPolicy,
    pub band2: SelectionPolicy,
    pub lease: LeasePolicy,
    /// Shorter than the lease ([`LEASE_TEARDOWN_RESERVE_SECS`]).
    pub teardown_reserve: Duration,
    /// 1 to [`BAND2_ESTIMATE_BPS_MAX`] ([`BAND2_ESTIMATE_BPS`]).
    pub band2_estimate_bps: u64,
    pub tier_thresholds: TierThresholds,
    pub tier_weights: TierWeights,
    pub tier_window_samples: usize,
    /// How the daemon reads a route's tier and applies it (station #817).
    pub tier_use: TierUse,
    pub borrow: BorrowPolicy,
    pub rendezvous: WindowPolicy,
    pub gateway: GatewayPolicy,
    /// Each setting's effective text and origin, in [`SETTINGS`] order.
    pub effective: Vec<(Setting, String, Origin)>,
}

struct Reader<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    effective: Vec<(Setting, String, Origin)>,
}

impl Reader<'_> {
    fn text(&mut self, setting: Setting) -> String {
        let (value, origin) = match (self.lookup)(setting.key) {
            Some(value) if !value.trim().is_empty() => (value.trim().to_string(), Origin::Override),
            _ => (setting.default.to_string(), Origin::Default),
        };
        self.effective.push((setting, value.clone(), origin));
        value
    }

    fn number<T: std::str::FromStr>(&mut self, setting: Setting) -> Result<T, PolicyError> {
        let value = self.text(setting);
        value.parse().map_err(|_| PolicyError {
            key: setting.key,
            reason: format!("{value:?} is not a whole number in range"),
        })
    }

    fn list<const N: usize, T: std::str::FromStr + Copy + Default>(
        &mut self,
        setting: Setting,
    ) -> Result<[T; N], PolicyError> {
        let value = self.text(setting);
        let bad = || PolicyError {
            key: setting.key,
            reason: format!("{value:?} is not {N} comma-separated whole numbers"),
        };
        let parts: Vec<&str> = value.split(',').map(str::trim).collect();
        if parts.len() != N {
            return Err(bad());
        }
        let mut out = [T::default(); N];
        for (slot, part) in out.iter_mut().zip(parts) {
            *slot = part.parse().map_err(|_| bad())?;
        }
        Ok(out)
    }
}

fn rejected(key: &'static str, error: impl fmt::Debug) -> PolicyError {
    PolicyError {
        key,
        reason: format!("rejected by policy rules: {error:?}"),
    }
}

fn seconds_to_ms(setting: Setting, seconds: i64) -> Result<i64, PolicyError> {
    seconds.checked_mul(1000).ok_or(PolicyError {
        key: setting.key,
        reason: "too large".to_string(),
    })
}

impl StationPolicy {
    /// Read every setting through `lookup` (an empty or missing value means
    /// the default) and validate it with its module's constructor.
    pub fn load(lookup: &dyn Fn(&str) -> Option<String>) -> Result<Self, PolicyError> {
        let mut r = Reader {
            lookup,
            effective: Vec::with_capacity(SETTINGS.len()),
        };

        let repair = RepairPolicy::new(
            r.number(REPAIR_PATIENCE_SECS)?,
            r.number(REPAIR_PROBE_BACKOFF_BASE_SECS)?,
            r.number(REPAIR_PROBE_BACKOFF_CAP_SECS)?,
            r.number(REPAIR_MAX_UNANSWERED_PROBES)?,
            r.number(REPAIR_MAX_REINJECTIONS)?,
        )
        .map_err(|e| {
            let key = match e {
                RepairPolicyError::ZeroPatience => REPAIR_PATIENCE_SECS.key,
                RepairPolicyError::ZeroBackoff => REPAIR_PROBE_BACKOFF_BASE_SECS.key,
                RepairPolicyError::BackoffCapBelowBase => REPAIR_PROBE_BACKOFF_CAP_SECS.key,
                RepairPolicyError::ZeroProbeBound => REPAIR_MAX_UNANSWERED_PROBES.key,
            };
            rejected(key, e)
        })?;

        let route_attempts = AttemptPolicy::new(
            Duration::from_secs(r.number(ROUTE_BACKOFF_BASE_SECS)?),
            Duration::from_secs(r.number(ROUTE_BACKOFF_CAP_SECS)?),
        )
        .map_err(|e| {
            let key = match e {
                AttemptPolicyError::ZeroBackoffBase => ROUTE_BACKOFF_BASE_SECS.key,
                AttemptPolicyError::BackoffCapBelowBase => ROUTE_BACKOFF_CAP_SECS.key,
            };
            rejected(key, e)
        })?;

        let local_weight: u32 = r.number(BAND2_LOCAL_WEIGHT)?;
        let relay_weight: u32 = r.number(BAND2_RELAY_WEIGHT)?;
        let band2 = SelectionPolicy::new(local_weight, relay_weight, r.number(BAND2_MAX_TURNS)?)
            .map_err(|e| {
                let key = if local_weight == 0 {
                    BAND2_LOCAL_WEIGHT.key
                } else {
                    BAND2_RELAY_WEIGHT.key
                };
                rejected(key, e)
            })?;

        let lease = LeasePolicy::new(
            Duration::from_secs(r.number(LEASE_SECS)?),
            Duration::from_secs(r.number(LEASE_CONTROL_CAP_SECS)?),
        )
        .map_err(|e| {
            let key = match e {
                LeaseError::ControlCapExceedsLease => LEASE_CONTROL_CAP_SECS.key,
                _ => LEASE_SECS.key,
            };
            rejected(key, e)
        })?;
        let teardown_reserve = Duration::from_secs(r.number(LEASE_TEARDOWN_RESERVE_SECS)?);
        if teardown_reserve >= lease.duration() {
            return Err(rejected(
                LEASE_TEARDOWN_RESERVE_SECS.key,
                "ReserveNotShorterThanLease",
            ));
        }
        let band2_estimate_bps: u64 = r.number(BAND2_ESTIMATE_BPS)?;
        if band2_estimate_bps == 0 {
            return Err(rejected(BAND2_ESTIMATE_BPS.key, "ZeroRate"));
        }
        if band2_estimate_bps > BAND2_ESTIMATE_BPS_MAX {
            return Err(rejected(BAND2_ESTIMATE_BPS.key, "RateTooHigh"));
        }

        let [t1, t2, t3, t4] = r.list::<4, u64>(TIER_MIN_BPS)?;
        let tier_thresholds =
            TierThresholds::new(t1, t2, t3, t4).map_err(|e| rejected(TIER_MIN_BPS.key, e))?;
        let payload_pct = r.list::<5, u32>(TIER_PAYLOAD_PCT)?;
        let relay_pct = r.list::<5, u32>(TIER_RELAY_PCT)?;
        // Check each list on its own so an error names the right variable.
        TierWeights::new(payload_pct, payload_pct)
            .map_err(|e| rejected(TIER_PAYLOAD_PCT.key, e))?;
        let tier_weights = TierWeights::new(payload_pct, relay_pct)
            .map_err(|e| rejected(TIER_RELAY_PCT.key, e))?;
        let tier_window_samples: usize = r.number(TIER_WINDOW_SAMPLES)?;
        if tier_window_samples == 0 {
            return Err(rejected(TIER_WINDOW_SAMPLES.key, "ZeroWindow"));
        }
        let max_age: u64 = r.number(TIER_SAMPLE_MAX_AGE_SECS)?;
        if max_age == 0 {
            return Err(rejected(TIER_SAMPLE_MAX_AGE_SECS.key, "ZeroAge"));
        }
        let tier_use = TierUse {
            sample_max_age: Duration::from_secs(max_age),
            min_sample_bytes: r.number(TIER_MIN_SAMPLE_BYTES)?,
            survival_small_bytes: r.number(TIER_SURVIVAL_SMALL_BYTES)?,
            survival_stranded: Duration::from_secs(r.number(TIER_SURVIVAL_STRANDED_SECS)?),
        };

        let borrow = BorrowPolicy {
            voice_lookback: Duration::from_secs(r.number(BORROW_VOICE_LOOKBACK_SECS)?),
        };

        let epoch_ms: i64 = r.number(RENDEZVOUS_EPOCH_UNIX_MS)?;
        let interval: i64 = r.number(RENDEZVOUS_INTERVAL_SECS)?;
        let length: i64 = r.number(RENDEZVOUS_LENGTH_SECS)?;
        let guard: i64 = r.number(RENDEZVOUS_GUARD_SECS)?;
        let rendezvous = WindowPolicy::new(
            epoch_ms,
            seconds_to_ms(RENDEZVOUS_INTERVAL_SECS, interval)?,
            seconds_to_ms(RENDEZVOUS_LENGTH_SECS, length)?,
            seconds_to_ms(RENDEZVOUS_GUARD_SECS, guard)?,
        )
        .map_err(|e| {
            let key = match e {
                WindowPolicyError::ZeroLength => RENDEZVOUS_LENGTH_SECS.key,
                WindowPolicyError::GuardTooLarge => RENDEZVOUS_GUARD_SECS.key,
                _ => RENDEZVOUS_INTERVAL_SECS.key,
            };
            rejected(key, e)
        })?;

        let mode_text = r.text(GATEWAY_MODE);
        let mode: GatewayMode = mode_text.parse().map_err(|reason| PolicyError {
            key: GATEWAY_MODE.key,
            reason,
        })?;
        let gateway = GatewayPolicy::new(
            mode,
            Duration::from_secs(r.number(GATEWAY_ADVERT_TTL_SECS)?),
        )
        .map_err(|e| rejected(GATEWAY_ADVERT_TTL_SECS.key, e))?;

        Ok(Self {
            repair,
            route_attempts,
            band2,
            lease,
            teardown_reserve,
            band2_estimate_bps,
            tier_thresholds,
            tier_weights,
            tier_window_samples,
            tier_use,
            borrow,
            rendezvous,
            gateway,
            effective: r.effective,
        })
    }

    /// [`StationPolicy::load`] from the process environment.
    pub fn from_env() -> Result<Self, PolicyError> {
        Self::load(&|key| std::env::var(key).ok())
    }

    /// One line for the startup log: the overridden settings by name, and
    /// how many kept their provisional default.
    pub fn summary(&self) -> String {
        let overrides: Vec<String> = self
            .effective
            .iter()
            .filter(|(_, _, origin)| *origin == Origin::Override)
            .map(|(setting, value, _)| format!("{}={}", setting.key, value))
            .collect();
        let defaults = self.effective.len() - overrides.len();
        if overrides.is_empty() {
            format!("policy: all {defaults} values at provisional defaults")
        } else {
            format!(
                "policy: {defaults} values at provisional defaults; overrides {}",
                overrides.join(" ")
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn load_with(pairs: &[(&str, &str)]) -> Result<StationPolicy, PolicyError> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        StationPolicy::load(&move |key| map.get(key).cloned())
    }

    #[test]
    fn defaults_are_valid_for_every_policy() {
        let policy = load_with(&[]).expect("defaults must validate");
        assert_eq!(policy.effective.len(), SETTINGS.len());
        assert!(policy
            .effective
            .iter()
            .all(|(_, _, origin)| *origin == Origin::Default));
        assert_eq!(policy.tier_thresholds, TierThresholds::adr007_initial());
        assert_eq!(policy.band2.max_turns, 16);
        assert_eq!(policy.teardown_reserve, Duration::from_secs(30));
        assert_eq!(policy.band2_estimate_bps, 1000);
        assert_eq!(
            policy.tier_use,
            TierUse {
                sample_max_age: Duration::from_secs(21_600),
                min_sample_bytes: 4096,
                survival_small_bytes: 1024,
                survival_stranded: Duration::from_secs(86_400),
            }
        );
        assert_eq!(policy.borrow.voice_lookback, Duration::from_secs(300));
        assert_eq!(policy.gateway.mode, GatewayMode::Off);
        assert_eq!(policy.gateway.advert_ttl, Duration::from_secs(900));
        assert_eq!(
            policy.summary(),
            format!(
                "policy: all {} values at provisional defaults",
                SETTINGS.len()
            )
        );
    }

    #[test]
    fn every_setting_is_read_exactly_once_in_listed_order() {
        let policy = load_with(&[]).unwrap();
        let read: Vec<&str> = policy.effective.iter().map(|(s, _, _)| s.key).collect();
        let listed: Vec<&str> = SETTINGS.iter().map(|s| s.key).collect();
        assert_eq!(read, listed);
    }

    #[test]
    fn default_rendezvous_window_starts_on_the_epoch_and_repeats() {
        let policy = load_with(&[]).unwrap();
        let w0 = policy.rendezvous.window(0);
        assert_eq!(w0.start_ms, 1_767_225_600_000);
        assert_eq!(w0.end_ms - w0.start_ms, 300_000);
        assert_eq!(
            policy.rendezvous.window(1).start_ms - w0.start_ms,
            1_200_000
        );
        assert_eq!(w0.transmit_start_ms() - w0.start_ms, 5_000);
    }

    #[test]
    fn override_is_used_and_named_in_the_summary() {
        let policy = load_with(&[("OCEANMAIL_REPAIR_MAX_REINJECTIONS", " 0 ")]).unwrap();
        let (_, value, origin) = policy
            .effective
            .iter()
            .find(|(s, _, _)| s.key == "OCEANMAIL_REPAIR_MAX_REINJECTIONS")
            .unwrap();
        assert_eq!((value.as_str(), *origin), ("0", Origin::Override));
        assert!(policy
            .summary()
            .ends_with("overrides OCEANMAIL_REPAIR_MAX_REINJECTIONS=0"));
    }

    #[test]
    fn empty_override_means_default() {
        let policy = load_with(&[("OCEANMAIL_LEASE_SECS", "")]).unwrap();
        assert!(policy
            .effective
            .iter()
            .all(|(_, _, origin)| *origin == Origin::Default));
    }

    #[test]
    fn unparsable_value_names_its_variable() {
        let err = load_with(&[("OCEANMAIL_ROUTE_BACKOFF_CAP_SECS", "an hour")]).unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_ROUTE_BACKOFF_CAP_SECS");
        let err = load_with(&[("OCEANMAIL_REPAIR_PATIENCE_SECS", "-1")]).unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_REPAIR_PATIENCE_SECS");
    }

    #[test]
    fn gateway_mode_override_is_parsed_and_a_bad_one_named() {
        let policy = load_with(&[("OCEANMAIL_GATEWAY_MODE", " Full ")]).unwrap();
        assert_eq!(policy.gateway.mode, GatewayMode::Full);
        let err = load_with(&[("OCEANMAIL_GATEWAY_MODE", "eager")]).unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_GATEWAY_MODE");
    }

    #[test]
    fn module_rules_still_apply_to_overrides() {
        let cases: &[(&str, &str, &str)] = &[
            (
                "OCEANMAIL_REPAIR_PROBE_BACKOFF_CAP_SECS",
                "60",
                "OCEANMAIL_REPAIR_PROBE_BACKOFF_CAP_SECS",
            ),
            (
                "OCEANMAIL_ROUTE_BACKOFF_BASE_SECS",
                "0",
                "OCEANMAIL_ROUTE_BACKOFF_BASE_SECS",
            ),
            (
                "OCEANMAIL_BAND2_RELAY_WEIGHT",
                "0",
                "OCEANMAIL_BAND2_RELAY_WEIGHT",
            ),
            (
                "OCEANMAIL_LEASE_CONTROL_CAP_SECS",
                "601",
                "OCEANMAIL_LEASE_CONTROL_CAP_SECS",
            ),
            ("OCEANMAIL_LEASE_SECS", "0", "OCEANMAIL_LEASE_SECS"),
            (
                "OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS",
                "600",
                "OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS",
            ),
            (
                "OCEANMAIL_BAND2_ESTIMATE_BPS",
                "0",
                "OCEANMAIL_BAND2_ESTIMATE_BPS",
            ),
            (
                "OCEANMAIL_TIER_MIN_BPS",
                "300,100,1000,3000",
                "OCEANMAIL_TIER_MIN_BPS",
            ),
            (
                "OCEANMAIL_TIER_RELAY_PCT",
                "100,100,100,100,150",
                "OCEANMAIL_TIER_RELAY_PCT",
            ),
            (
                "OCEANMAIL_TIER_PAYLOAD_PCT",
                "90,90,90,90,90",
                "OCEANMAIL_TIER_PAYLOAD_PCT",
            ),
            (
                "OCEANMAIL_TIER_WINDOW_SAMPLES",
                "0",
                "OCEANMAIL_TIER_WINDOW_SAMPLES",
            ),
            (
                "OCEANMAIL_RENDEZVOUS_GUARD_SECS",
                "150",
                "OCEANMAIL_RENDEZVOUS_GUARD_SECS",
            ),
            (
                "OCEANMAIL_RENDEZVOUS_LENGTH_SECS",
                "1200",
                "OCEANMAIL_RENDEZVOUS_INTERVAL_SECS",
            ),
            (
                "OCEANMAIL_GATEWAY_ADVERT_TTL_SECS",
                "0",
                "OCEANMAIL_GATEWAY_ADVERT_TTL_SECS",
            ),
        ];
        for (key, value, named) in cases {
            let err = load_with(&[(key, value)]).unwrap_err();
            assert_eq!(err.key, *named, "{key}={value}");
            assert!(err.reason.starts_with("rejected"), "{key}={value}: {err}");
        }
    }

    /// Station #749: the Band 2 estimate has an upper bound; the maximum
    /// is accepted and one over it is refused by name.
    #[test]
    fn band2_estimate_has_an_upper_bound() {
        let max = BAND2_ESTIMATE_BPS_MAX.to_string();
        let policy = load_with(&[("OCEANMAIL_BAND2_ESTIMATE_BPS", &max)]).unwrap();
        assert_eq!(policy.band2_estimate_bps, BAND2_ESTIMATE_BPS_MAX);
        for over in [BAND2_ESTIMATE_BPS_MAX + 1, u64::MAX] {
            let err =
                load_with(&[("OCEANMAIL_BAND2_ESTIMATE_BPS", &over.to_string())]).unwrap_err();
            assert_eq!(err.key, "OCEANMAIL_BAND2_ESTIMATE_BPS");
            assert!(err.reason.contains("RateTooHigh"), "{over}: {err}");
        }
    }

    #[test]
    fn lists_need_the_exact_count() {
        let err = load_with(&[("OCEANMAIL_TIER_MIN_BPS", "100,300,1000")]).unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_TIER_MIN_BPS");
        let err =
            load_with(&[("OCEANMAIL_TIER_PAYLOAD_PCT", "400,200,150,120,100,100")]).unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_TIER_PAYLOAD_PCT");
    }

    #[test]
    fn huge_rendezvous_seconds_do_not_overflow() {
        let err = load_with(&[("OCEANMAIL_RENDEZVOUS_INTERVAL_SECS", &i64::MAX.to_string())])
            .unwrap_err();
        assert_eq!(err.key, "OCEANMAIL_RENDEZVOUS_INTERVAL_SECS");
    }
}
