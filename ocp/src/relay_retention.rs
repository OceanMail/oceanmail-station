// SPDX-License-Identifier: AGPL-3.0-only
//! Relay retention: what a relay Station does with a copy it holds for
//! someone else (station #117, pre-RF gate STO-4, OMail object spec §7).
//!
//! This module is the policy and state machine only. It touches no files
//! and no network: the caller feeds it events (an item arrived, it was
//! handed off, the Wharf confirmed it) with a time from an injected
//! [`Clock`], and asks [`RelayRetention::tick`] what to do now.
//! `oceanmail-ocp station` applies it to the relay copies in its spool
//! (station #117; docs/OCP_RUST.md, "Relay retention").
//!
//! Rules (station #117 reconciliation, criteria 1, 3, 6, 7):
//! - **Hand-off** to another relay logs `handed_off` and keeps the copy.
//! - **Retry and unconfirmed delete.** Without Wharf confirmation the relay
//!   retries every [`RetentionPolicy::retry_interval`] (12 h) and, once
//!   [`RetentionPolicy::unconfirmed_limit`] (3 d) has passed since receipt,
//!   deletes the copy and logs `deleted_unconfirmed`. The log entry stays.
//! - **Scope guard.** Local mail (this Station is the final destination, or
//!   it originated here) is never tracked, retried or deleted here, and has
//!   no expiry. The Server/Wharf copy is never on a relay, so it is out of
//!   reach by construction.
//! - **Policy values** live in [`RetentionPolicy`] with the defaults above.
//!
//! Wharf confirmation (criterion 2) arrives through the
//! [`WharfConfirmations`] trait: its wire format is GRID-6, still open, so
//! only a test double implements it today. A per-hop OCP custody ack is not
//! a confirmation and has no entry point here. Reconciliation (criterion 4)
//! and the full-buffer rule (criterion 5, station #211) are not built yet.
//!
//! Open owner points (job issue, OWNER-Q 2026-12-10 05:04Z) that can change
//! defaults: when the 3-day clock starts (here: at receipt, see
//! [`RelayRetention::admit`]) and whether the values are fixed or policy.
//! Both live only in this file.
//!
//! Evidence: UNIT only. Nothing here is RF, S0 or field evidence.

use std::{collections::BTreeMap, fmt, time::Duration};

use crate::wire::Fingerprint;

/// Seconds since the Unix epoch. Supplied by the caller's [`Clock`], so
/// tests control time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Timestamp(pub u64);

impl Timestamp {
    /// Time from `earlier` to `self`; zero if `earlier` is later (a clock
    /// that stepped back never makes an item older).
    pub fn since(self, earlier: Timestamp) -> Duration {
        Duration::from_secs(self.0.saturating_sub(earlier.0))
    }
}

/// Source of the current time.
pub trait Clock {
    /// The current time in Unix seconds.
    fn now(&self) -> Timestamp;
}

/// The system clock.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Timestamp {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Timestamp(secs)
    }
}

const HOUR: u64 = 3600;

/// Relay retention policy values (criterion 7). Defaults from STO-4.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    /// Time between retries of an unconfirmed item. Default 12 h.
    pub retry_interval: Duration,
    /// Time after receipt after which an unconfirmed item is deleted.
    /// Default 3 d.
    pub unconfirmed_limit: Duration,
    /// Mail younger than this is never evicted to make room (criterion 5,
    /// used once station #211 builds the relay cap). Default 12 h.
    pub young_mail: Duration,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            retry_interval: Duration::from_secs(12 * HOUR),
            unconfirmed_limit: Duration::from_secs(72 * HOUR),
            young_mail: Duration::from_secs(12 * HOUR),
        }
    }
}

/// A policy that cannot be applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyError(&'static str);

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for PolicyError {}

impl RetentionPolicy {
    /// Refuse values that would retry in a loop or delete before the first
    /// retry: the unconfirmed limit must be longer than the retry interval.
    pub fn validate(&self) -> Result<(), PolicyError> {
        if self.retry_interval.is_zero() {
            return Err(PolicyError("retry interval must be above zero"));
        }
        // Equal values would delete at the first retry's time, before it:
        // `tick` checks the limit first (station #125).
        if self.unconfirmed_limit <= self.retry_interval {
            return Err(PolicyError(
                "unconfirmed limit must be longer than one retry interval",
            ));
        }
        if self.young_mail.is_zero() {
            return Err(PolicyError("young-mail threshold must be above zero"));
        }
        Ok(())
    }
}

/// Whose mail an item is, from this Station's point of view (criterion 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Held for someone else on the way to a Wharf: the relay rules apply.
    Relayed,
    /// This Station is the final destination: never touched here.
    LocalDestination,
    /// Originated at this Station: never touched here.
    LocalOriginated,
}

/// One retention log event. The log outlives the stored copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A relayed item was stored and is now tracked
    /// ([`RelayRetention::admit`]); the unconfirmed-delete clock starts.
    Received,
    /// A full OCP hand-off to another relay was confirmed
    /// ([`RelayRetention::handed_off`]). The copy is kept: per-hop custody
    /// is not Wharf confirmation.
    HandedOff {
        /// The Station that took custody.
        next_hop: String,
    },
    /// A retry fell due ([`RelayRetention::tick`]).
    Retried {
        /// Retries so far for this item, counting from 1. A hand-off resets
        /// the retry timer but is not counted here.
        attempt: u32,
    },
    /// The Wharf confirmed the item, and the copy is to be deleted
    /// ([`RelayRetention::confirmed_at_wharf`]).
    ConfirmedAtWharf,
    /// The unconfirmed limit passed with no Wharf confirmation, and the copy
    /// is to be deleted ([`RelayRetention::tick`]).
    DeletedUnconfirmed,
}

/// One line of the retention log ([`RelayRetention::log`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// The item's content fingerprint.
    pub mail_fp: Fingerprint,
    /// When it happened, from the caller's [`Clock`].
    pub at: Timestamp,
    /// What happened.
    pub event: Event,
}

/// What the caller should do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Look for a route to a gateway and offer the item again.
    Retry(Fingerprint),
    /// Delete the stored relay copy.
    Delete(Fingerprint),
}

/// Wharf confirmations (criterion 2). The input format is GRID-6, still
/// open, so only test doubles implement this today.
pub trait WharfConfirmations {
    /// `mail_fp`s the Wharf has confirmed since the last call.
    fn take_confirmed(&mut self) -> Vec<Fingerprint>;
}

#[derive(Debug, Clone)]
struct Tracked {
    received_at: Timestamp,
    last_attempt_at: Timestamp,
    attempts: u32,
}

/// Relay retention state for one Station.
#[derive(Debug, Clone)]
pub struct RelayRetention {
    policy: RetentionPolicy,
    active: BTreeMap<Fingerprint, Tracked>,
    log: Vec<LogEntry>,
}

impl RelayRetention {
    /// Empty state under `policy`, tracking nothing yet. A policy that fails
    /// [`RetentionPolicy::validate`] is refused with its [`PolicyError`].
    pub fn new(policy: RetentionPolicy) -> Result<Self, PolicyError> {
        policy.validate()?;
        Ok(Self {
            policy,
            active: BTreeMap::new(),
            log: Vec::new(),
        })
    }

    /// The policy this state was made with.
    pub fn policy(&self) -> &RetentionPolicy {
        &self.policy
    }

    /// An item arrived and is now stored. Only [`Origin::Relayed`] items are
    /// tracked; local mail is ignored and returns `false`. The 3-day clock
    /// starts here, at receipt (owner point 4, pending).
    pub fn admit(&mut self, mail_fp: Fingerprint, origin: Origin, now: Timestamp) -> bool {
        if origin != Origin::Relayed {
            return false;
        }
        if self.active.contains_key(&mail_fp) {
            return true; // a repeat offer of an item we already hold
        }
        self.active.insert(
            mail_fp,
            Tracked {
                received_at: now,
                last_attempt_at: now,
                attempts: 0,
            },
        );
        self.record(mail_fp, now, Event::Received);
        true
    }

    /// A full OCP hand-off to another relay was confirmed (criterion 1). The
    /// copy is kept; the hand-off counts as an attempt for the retry timer
    /// (the next retry is one interval from `now`), but not in
    /// [`Event::Retried`]'s count. Returns `false` for an item that is not
    /// tracked (local mail or unknown).
    pub fn handed_off(&mut self, mail_fp: Fingerprint, next_hop: &str, now: Timestamp) -> bool {
        let Some(t) = self.active.get_mut(&mail_fp) else {
            return false;
        };
        t.last_attempt_at = now;
        self.record(
            mail_fp,
            now,
            Event::HandedOff {
                next_hop: next_hop.to_string(),
            },
        );
        true
    }

    /// The Wharf confirmed this item: delete the copy at once. `None` for an
    /// item that is not tracked, so a confirmation can never delete local
    /// mail.
    pub fn confirmed_at_wharf(&mut self, mail_fp: Fingerprint, now: Timestamp) -> Option<Action> {
        self.active.remove(&mail_fp)?;
        self.record(mail_fp, now, Event::ConfirmedAtWharf);
        Some(Action::Delete(mail_fp))
    }

    /// Apply every confirmation the source has.
    pub fn apply_confirmations(
        &mut self,
        source: &mut impl WharfConfirmations,
        now: Timestamp,
    ) -> Vec<Action> {
        source
            .take_confirmed()
            .into_iter()
            .filter_map(|fp| self.confirmed_at_wharf(fp, now))
            .collect()
    }

    /// What is due now (criterion 3): delete items past the unconfirmed
    /// limit, retry items whose retry interval has passed. Each action is
    /// logged.
    pub fn tick(&mut self, now: Timestamp) -> Vec<Action> {
        let mut actions = Vec::new();
        let mut expired = Vec::new();
        let mut retried = Vec::new();
        for (fp, t) in self.active.iter_mut() {
            if now.since(t.received_at) >= self.policy.unconfirmed_limit {
                expired.push(*fp);
            } else if now.since(t.last_attempt_at) >= self.policy.retry_interval {
                t.attempts += 1;
                t.last_attempt_at = now;
                retried.push((*fp, t.attempts));
            }
        }
        for fp in expired {
            self.active.remove(&fp);
            self.record(fp, now, Event::DeletedUnconfirmed);
            actions.push(Action::Delete(fp));
        }
        for (fp, attempt) in retried {
            self.record(fp, now, Event::Retried { attempt });
            actions.push(Action::Retry(fp));
        }
        actions
    }

    /// Whether this item is tracked (relayed, not yet confirmed or deleted).
    pub fn is_active(&self, mail_fp: &Fingerprint) -> bool {
        self.active.contains_key(mail_fp)
    }

    /// The retention log, oldest first. Entries stay after the copy is gone.
    pub fn log(&self) -> &[LogEntry] {
        &self.log
    }

    fn record(&mut self, mail_fp: Fingerprint, at: Timestamp, event: Event) {
        self.log.push(LogEntry { mail_fp, at, event });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    struct TestClock(Cell<u64>);

    impl TestClock {
        fn at_hours(h: u64) -> Self {
            Self(Cell::new(h * HOUR))
        }
        fn advance_hours(&self, h: u64) {
            self.0.set(self.0.get() + h * HOUR);
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Timestamp {
            Timestamp(self.0.get())
        }
    }

    #[derive(Default)]
    struct FakeWharf(Vec<Fingerprint>);

    impl WharfConfirmations for FakeWharf {
        fn take_confirmed(&mut self) -> Vec<Fingerprint> {
            std::mem::take(&mut self.0)
        }
    }

    fn fp(n: u8) -> Fingerprint {
        [n; 16]
    }

    fn relay() -> RelayRetention {
        RelayRetention::new(RetentionPolicy::default()).unwrap()
    }

    fn events(r: &RelayRetention, f: Fingerprint) -> Vec<Event> {
        r.log()
            .iter()
            .filter(|e| e.mail_fp == f)
            .map(|e| e.event.clone())
            .collect()
    }

    #[test]
    fn defaults_are_the_sto4_values() {
        let p = RetentionPolicy::default();
        assert_eq!(p.retry_interval, Duration::from_secs(12 * HOUR));
        assert_eq!(p.unconfirmed_limit, Duration::from_secs(3 * 24 * HOUR));
        assert_eq!(p.young_mail, Duration::from_secs(12 * HOUR));
        assert!(p.validate().is_ok());
    }

    #[test]
    fn invalid_policy_is_refused() {
        let zero = RetentionPolicy {
            retry_interval: Duration::ZERO,
            ..RetentionPolicy::default()
        };
        assert!(RelayRetention::new(zero).is_err());
        let short = RetentionPolicy {
            unconfirmed_limit: Duration::from_secs(HOUR),
            ..RetentionPolicy::default()
        };
        assert!(RelayRetention::new(short).is_err());
        let young = RetentionPolicy {
            young_mail: Duration::ZERO,
            ..RetentionPolicy::default()
        };
        assert!(RelayRetention::new(young).is_err());
    }

    /// Station #125: an unconfirmed limit equal to the retry interval would
    /// delete at the first retry's time without retrying, so it is refused.
    /// One second longer gives the retry first, then the delete.
    #[test]
    fn unconfirmed_limit_must_be_longer_than_the_retry_interval() {
        let interval = Duration::from_secs(12 * HOUR);
        let equal = RetentionPolicy {
            retry_interval: interval,
            unconfirmed_limit: interval,
            ..RetentionPolicy::default()
        };
        assert!(RelayRetention::new(equal).is_err());
        let just_over = RetentionPolicy {
            retry_interval: interval,
            unconfirmed_limit: interval + Duration::from_secs(1),
            ..RetentionPolicy::default()
        };
        let mut r = RelayRetention::new(just_over).unwrap();
        let t0 = Timestamp(100 * HOUR);
        assert!(r.admit(fp(1), Origin::Relayed, t0));
        let at_retry = Timestamp(t0.0 + 12 * HOUR);
        assert_eq!(r.tick(at_retry), vec![Action::Retry(fp(1))]);
        assert_eq!(
            r.tick(Timestamp(at_retry.0 + 1)),
            vec![Action::Delete(fp(1))]
        );
    }

    #[test]
    fn hand_off_logs_and_keeps_the_copy() {
        let clock = TestClock::at_hours(100);
        let mut r = relay();
        assert!(r.admit(fp(1), Origin::Relayed, clock.now()));
        clock.advance_hours(1);
        assert!(r.handed_off(fp(1), "relay-b", clock.now()));
        assert!(r.is_active(&fp(1)));
        assert_eq!(r.tick(clock.now()), vec![]);
        assert_eq!(
            events(&r, fp(1)),
            vec![
                Event::Received,
                Event::HandedOff {
                    next_hop: "relay-b".into()
                }
            ]
        );
    }

    #[test]
    fn hand_off_without_confirmation_retries_then_deletes_and_keeps_the_log() {
        let clock = TestClock::at_hours(0);
        let mut r = relay();
        r.admit(fp(1), Origin::Relayed, clock.now());
        clock.advance_hours(2);
        r.handed_off(fp(1), "relay-b", clock.now()); // t = 2 h
        let mut retries = Vec::new();
        let mut deleted_at = None;
        for _ in 0..80 {
            clock.advance_hours(1);
            for a in r.tick(clock.now()) {
                match a {
                    Action::Retry(f) => retries.push((f, clock.now().0 / HOUR)),
                    Action::Delete(f) => {
                        assert_eq!(f, fp(1));
                        deleted_at = Some(clock.now().0 / HOUR);
                    }
                }
            }
        }
        // retries every 12 h after the hand-off, until 72 h after receipt
        assert_eq!(
            retries,
            vec![
                (fp(1), 14),
                (fp(1), 26),
                (fp(1), 38),
                (fp(1), 50),
                (fp(1), 62)
            ]
        );
        assert_eq!(deleted_at, Some(72));
        assert!(!r.is_active(&fp(1)));
        let ev = events(&r, fp(1));
        assert_eq!(ev.last(), Some(&Event::DeletedUnconfirmed));
        assert_eq!(
            ev.iter()
                .filter(|e| matches!(e, Event::Retried { .. }))
                .count(),
            5
        );
        // nothing more is ever due for a deleted item
        clock.advance_hours(100);
        assert_eq!(r.tick(clock.now()), vec![]);
    }

    #[test]
    fn confirmation_mid_retry_deletes_at_once_and_stops_retries() {
        let clock = TestClock::at_hours(0);
        let mut r = relay();
        r.admit(fp(1), Origin::Relayed, clock.now());
        r.admit(fp(2), Origin::Relayed, clock.now());
        clock.advance_hours(12);
        assert_eq!(
            r.tick(clock.now()),
            vec![Action::Retry(fp(1)), Action::Retry(fp(2))]
        );
        clock.advance_hours(5);
        let mut wharf = FakeWharf(vec![fp(1)]);
        assert_eq!(
            r.apply_confirmations(&mut wharf, clock.now()),
            vec![Action::Delete(fp(1))]
        );
        assert!(!r.is_active(&fp(1)));
        assert!(r.is_active(&fp(2)));
        clock.advance_hours(7); // 24 h
        assert_eq!(r.tick(clock.now()), vec![Action::Retry(fp(2))]);
        assert_eq!(events(&r, fp(1)).last(), Some(&Event::ConfirmedAtWharf));
        // a repeated confirmation is a no-op
        assert_eq!(r.confirmed_at_wharf(fp(1), clock.now()), None);
    }

    #[test]
    fn local_mail_is_never_tracked_retried_or_deleted() {
        let clock = TestClock::at_hours(0);
        let mut r = relay();
        assert!(!r.admit(fp(7), Origin::LocalDestination, clock.now()));
        assert!(!r.admit(fp(8), Origin::LocalOriginated, clock.now()));
        assert!(!r.handed_off(fp(7), "relay-b", clock.now()));
        clock.advance_hours(24 * 365);
        assert_eq!(r.tick(clock.now()), vec![]);
        let mut wharf = FakeWharf(vec![fp(7), fp(8)]);
        assert_eq!(r.apply_confirmations(&mut wharf, clock.now()), vec![]);
        assert!(r.log().is_empty());
    }

    #[test]
    fn repeat_admit_keeps_the_original_receipt_time() {
        let clock = TestClock::at_hours(0);
        let mut r = relay();
        r.admit(fp(1), Origin::Relayed, clock.now());
        clock.advance_hours(60);
        assert!(r.admit(fp(1), Origin::Relayed, clock.now()));
        clock.advance_hours(12); // 72 h after the first receipt
        assert_eq!(r.tick(clock.now()), vec![Action::Delete(fp(1))]);
        assert_eq!(
            events(&r, fp(1))
                .iter()
                .filter(|e| **e == Event::Received)
                .count(),
            1
        );
    }

    #[test]
    fn a_clock_step_back_never_ages_an_item() {
        let clock = TestClock::at_hours(100);
        let mut r = relay();
        r.admit(fp(1), Origin::Relayed, clock.now());
        assert_eq!(r.tick(Timestamp(0)), vec![]);
        assert!(r.is_active(&fp(1)));
    }

    #[test]
    fn system_clock_is_after_2026() {
        assert!(SystemClock.now().0 > 1_767_225_600);
    }
}
