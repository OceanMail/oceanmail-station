//! Gateway mode and willingness, Station side (station #204, pre-RF gate
//! G-7 row GRID-4).
//!
//! The rules come from `docs/OCEANMAIL_0_2_PRODUCT_STATION_DECISIONS.md`
//! §15 and §16 (gateway modes Full, Minimal and Off, and the emergency
//! invariant), ADR-012 and ADR-025:
//!
//! - **Advertisement follows the Internet link.** A Station advertises
//!   gateway service only in Full mode and only while its Internet link is
//!   up. Each advertisement carries an expiry: the last time the link was
//!   seen up plus [`GatewayPolicy::advert_ttl`]. When the link is seen down
//!   the advertisement stops at once; when the link is not checked for a
//!   whole TTL it lapses on its own, so a stale "up" never keeps it alive.
//! - **Full** advertises and accepts ordinary third-party gateway work.
//! - **Minimal** never advertises. It accepts ordinary third-party work
//!   only as a fallback: when no Full gateway is available or the traffic
//!   has stalled. What counts as stalled is open policy work (§15: "the
//!   exact definition of too much delay remains future policy work"), so
//!   the caller decides and passes it in [`Routes`].
//! - **Off** neither advertises nor accepts ordinary third-party work.
//! - **Emergency** traffic is accepted in every mode (§16). The only
//!   refusal is technical: with no Internet link there is nothing to
//!   gateway to. The abuse and authentication safeguards §16 asks for
//!   belong to the classification of the traffic, not to this module.
//!
//! A Station's own local OceanMail synchronization is never third-party
//! gateway work and is not decided here (§15, last paragraph).
//!
//! This module is the policy only. It reads no clock, probes no network
//! and sends no advertisement: the caller feeds it link observations with
//! a time, and asks what to advertise and whether to accept a piece of
//! work. Times are Unix milliseconds (UTC). Evidence: UNIT only.

use std::fmt;
use std::str::FromStr;
use std::time::Duration;

/// The operator's gateway setting (decisions §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayMode {
    Full,
    Minimal,
    Off,
}

impl FromStr for GatewayMode {
    type Err = String;

    /// `full`, `minimal` or `off`, in any case.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" => Ok(Self::Full),
            "minimal" => Ok(Self::Minimal),
            "off" => Ok(Self::Off),
            _ => Err(format!("{s:?} is not full, minimal or off")),
        }
    }
}

impl fmt::Display for GatewayMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Full => "full",
            Self::Minimal => "minimal",
            Self::Off => "off",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GatewayPolicyError {
    /// An advertisement that expires at once could never be heard.
    ZeroAdvertTtl,
}

/// Gateway mode and advertisement lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GatewayPolicy {
    pub mode: GatewayMode,
    /// How long one observation of the link being up keeps the
    /// advertisement alive. The link should be checked more often than
    /// this.
    pub advert_ttl: Duration,
}

impl GatewayPolicy {
    pub fn new(mode: GatewayMode, advert_ttl: Duration) -> Result<Self, GatewayPolicyError> {
        if advert_ttl.is_zero() {
            return Err(GatewayPolicyError::ZeroAdvertTtl);
        }
        Ok(Self { mode, advert_ttl })
    }

    fn ttl_ms(&self) -> i64 {
        i64::try_from(self.advert_ttl.as_millis()).unwrap_or(i64::MAX)
    }
}

/// The Internet link as last observed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InternetLink {
    /// When the link was last seen up, if it has not been seen down since.
    last_up_ms: Option<i64>,
}

impl InternetLink {
    /// Record one check of the link at `now_ms`.
    pub fn observe(&mut self, up: bool, now_ms: i64) {
        self.last_up_ms = if up {
            // A clock that stepped back never shortens a live advertisement.
            Some(self.last_up_ms.map_or(now_ms, |t| t.max(now_ms)))
        } else {
            None
        };
    }

    /// The link counts as up at `now_ms` only if it was seen up within the
    /// policy's TTL and not seen down since.
    pub fn is_up(&self, policy: &GatewayPolicy, now_ms: i64) -> bool {
        self.last_up_ms
            .is_some_and(|t| now_ms < t.saturating_add(policy.ttl_ms()))
    }
}

/// What the Station advertises about its gateway service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Advertisement {
    /// Listeners drop the advertisement at this time unless a newer one
    /// arrives.
    pub expires_at_ms: i64,
}

/// The gateway advertisement to send at `now_ms`, if any: only in Full
/// mode and only while the link is up.
pub fn advertisement(
    policy: &GatewayPolicy,
    link: &InternetLink,
    now_ms: i64,
) -> Option<Advertisement> {
    if policy.mode != GatewayMode::Full || !link.is_up(policy, now_ms) {
        return None;
    }
    link.last_up_ms.map(|t| Advertisement {
        expires_at_ms: t.saturating_add(policy.ttl_ms()),
    })
}

/// The class of a piece of third-party gateway work. There is no Priority
/// class (decisions §15).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrafficClass {
    Ordinary,
    Emergency,
}

/// What Grid policy knows about other routes, for a Minimal gateway.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Routes {
    /// A Full gateway (or other suitable route) is available for this work.
    pub full_gateway_available: bool,
    /// The work is stranded or has stalled past what Grid policy allows.
    pub stalled: bool,
}

/// Why gateway work was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// No Internet link: nothing to gateway to, in any mode.
    NoInternet,
    /// Gateway Off: no ordinary third-party gateway service.
    GatewayOff,
    /// Minimal gateway, and a Full gateway is available and the work has
    /// not stalled.
    MinimalNotNeeded,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoInternet => "no Internet link",
            Self::GatewayOff => "gateway off: no ordinary third-party gateway work",
            Self::MinimalNotNeeded => {
                "minimal gateway: a full gateway is available and the work has not stalled"
            }
        })
    }
}

/// Whether to accept a piece of third-party gateway work of `class` at
/// `now_ms`.
pub fn decide(
    policy: &GatewayPolicy,
    link: &InternetLink,
    now_ms: i64,
    class: TrafficClass,
    routes: Routes,
) -> Result<(), Refusal> {
    if !link.is_up(policy, now_ms) {
        return Err(Refusal::NoInternet);
    }
    match (class, policy.mode) {
        (TrafficClass::Emergency, _) | (TrafficClass::Ordinary, GatewayMode::Full) => Ok(()),
        (TrafficClass::Ordinary, GatewayMode::Off) => Err(Refusal::GatewayOff),
        (TrafficClass::Ordinary, GatewayMode::Minimal) => {
            if !routes.full_gateway_available || routes.stalled {
                Ok(())
            } else {
                Err(Refusal::MinimalNotNeeded)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TTL: Duration = Duration::from_secs(900);
    const T0: i64 = 1_800_000_000_000;

    fn policy(mode: GatewayMode) -> GatewayPolicy {
        GatewayPolicy::new(mode, TTL).unwrap()
    }

    fn up_at(t: i64) -> InternetLink {
        let mut l = InternetLink::default();
        l.observe(true, t);
        l
    }

    const ALL: [GatewayMode; 3] = [GatewayMode::Full, GatewayMode::Minimal, GatewayMode::Off];
    const FULL_AVAILABLE: Routes = Routes {
        full_gateway_available: true,
        stalled: false,
    };

    #[test]
    fn mode_parses_in_any_case_and_round_trips() {
        for m in ALL {
            assert_eq!(m.to_string().parse::<GatewayMode>(), Ok(m));
            assert_eq!(m.to_string().to_uppercase().parse::<GatewayMode>(), Ok(m));
        }
        assert!("eager".parse::<GatewayMode>().is_err());
        assert_eq!(
            GatewayPolicy::new(GatewayMode::Full, Duration::ZERO),
            Err(GatewayPolicyError::ZeroAdvertTtl)
        );
    }

    /// AC 1: advertised only while the link is up; the advertisement
    /// expires when the link drops or is not seen up for a whole TTL.
    #[test]
    fn advertisement_follows_the_link_and_expires() {
        let p = policy(GatewayMode::Full);
        assert_eq!(advertisement(&p, &InternetLink::default(), T0), None);
        let mut link = up_at(T0);
        let ad = advertisement(&p, &link, T0 + 1).unwrap();
        assert_eq!(ad.expires_at_ms, T0 + 900_000);
        // Not checked for a whole TTL: it lapses on its own.
        assert!(advertisement(&p, &link, T0 + 899_999).is_some());
        assert_eq!(advertisement(&p, &link, T0 + 900_000), None);
        // A new observation renews it.
        link.observe(true, T0 + 600_000);
        assert_eq!(
            advertisement(&p, &link, T0 + 900_000)
                .unwrap()
                .expires_at_ms,
            T0 + 1_500_000
        );
        // Seen down: gone at once, well before the old expiry.
        link.observe(false, T0 + 600_001);
        assert_eq!(advertisement(&p, &link, T0 + 600_001), None);
        // A clock step back does not shorten a live advertisement.
        let mut link = up_at(T0);
        link.observe(true, T0 - 60_000);
        assert_eq!(
            advertisement(&p, &link, T0).unwrap().expires_at_ms,
            T0 + 900_000
        );
    }

    /// AC 2 to 4: only Full advertises.
    #[test]
    fn only_full_advertises() {
        let link = up_at(T0);
        assert!(advertisement(&policy(GatewayMode::Full), &link, T0).is_some());
        assert_eq!(
            advertisement(&policy(GatewayMode::Minimal), &link, T0),
            None
        );
        assert_eq!(advertisement(&policy(GatewayMode::Off), &link, T0), None);
    }

    /// AC 2: Full accepts ordinary third-party work.
    #[test]
    fn full_accepts_ordinary_work() {
        let p = policy(GatewayMode::Full);
        let link = up_at(T0);
        for routes in [Routes::default(), FULL_AVAILABLE] {
            assert_eq!(
                decide(&p, &link, T0, TrafficClass::Ordinary, routes),
                Ok(())
            );
        }
    }

    /// AC 3: Minimal takes ordinary work only as a fallback; with a Full
    /// gateway available and nothing stalled it refuses.
    #[test]
    fn minimal_accepts_ordinary_work_only_as_fallback() {
        let p = policy(GatewayMode::Minimal);
        let link = up_at(T0);
        let ord = |r| decide(&p, &link, T0, TrafficClass::Ordinary, r);
        assert_eq!(ord(FULL_AVAILABLE), Err(Refusal::MinimalNotNeeded));
        assert_eq!(ord(Routes::default()), Ok(()), "no full gateway");
        let stalled = Routes {
            full_gateway_available: true,
            stalled: true,
        };
        assert_eq!(ord(stalled), Ok(()), "stalled despite a full gateway");
    }

    /// AC 4: Off takes no ordinary third-party work, even as a fallback.
    #[test]
    fn off_refuses_ordinary_work() {
        let p = policy(GatewayMode::Off);
        let link = up_at(T0);
        for routes in [
            Routes::default(),
            FULL_AVAILABLE,
            Routes {
                full_gateway_available: false,
                stalled: true,
            },
        ] {
            assert_eq!(
                decide(&p, &link, T0, TrafficClass::Ordinary, routes),
                Err(Refusal::GatewayOff)
            );
        }
    }

    /// AC 5: Emergency is accepted in every mode; only a missing Internet
    /// link refuses it, and that refuses everything.
    #[test]
    fn emergency_is_accepted_in_every_mode() {
        for m in ALL {
            let p = policy(m);
            for routes in [Routes::default(), FULL_AVAILABLE] {
                assert_eq!(
                    decide(&p, &up_at(T0), T0, TrafficClass::Emergency, routes),
                    Ok(()),
                    "{m}"
                );
            }
            for class in [TrafficClass::Emergency, TrafficClass::Ordinary] {
                assert_eq!(
                    decide(&p, &InternetLink::default(), T0, class, Routes::default()),
                    Err(Refusal::NoInternet)
                );
                assert_eq!(
                    decide(&p, &up_at(T0), T0 + 900_000, class, Routes::default()),
                    Err(Refusal::NoInternet),
                    "a lapsed observation is not a link"
                );
            }
        }
    }
}
