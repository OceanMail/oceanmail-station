//! Patient, bounded delivery repair for one logical OMail message (ADR-005;
//! `oceanmail-project` `docs/specifications/delivery-evidence-and-repair.md`).
//!
//! The rules this module enforces:
//!
//! - Missing final evidence is **unknown, not failed**. After a handoff the
//!   Station waits (`patience`) before treating the attempt as stale.
//! - **Probe before re-injection.** A stale attempt is probed for compact
//!   status evidence first. Three outcomes stay distinct: positive evidence
//!   ends repair; explicit negative evidence may justify a new attempt;
//!   no response means more patience with growing backoff, never success
//!   and never failure.
//! - **Same logical message.** A new attempt keeps the logical identity and
//!   gets the next epoch number; it is never a second email.
//! - **Bounded.** At most `max_reinjections` automatic new attempts, and at
//!   most `max_unanswered_probes` probes in a row with no answer. Past
//!   either bound the state is [`RepairState::NeedsAttention`] ("Delivery
//!   unconfirmed"): no more automatic traffic until the user acts or a
//!   materially new opportunity appears, and even then the next step is a
//!   probe, not a payload.
//! - **Positive evidence always wins**, also after `NeedsAttention`, and a
//!   delivered message is a tombstone: later stale attempts are suppressed.
//! - **Source retention.** The source copy may be released only when
//!   delivered or cancelled by the user; a handoff is never enough.
//!
//! Timers and bounds are policy values the spec leaves open, so
//! [`RepairPolicy`] has no defaults; Emergency would get its own policy
//! from the caller. What counts as positive or negative evidence (receipt
//! trust, signatures) is decided before an event reaches this module.
//! Times are caller-supplied Unix seconds. Nothing here sends anything or is
//! called by the daemon yet.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairPolicyError {
    ZeroPatience,
    ZeroBackoff,
    BackoffCapBelowBase,
    ZeroProbeBound,
}

/// Explicit tuning; seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RepairPolicy {
    patience_secs: u64,
    probe_backoff_base_secs: u64,
    probe_backoff_cap_secs: u64,
    max_unanswered_probes: u32,
    max_reinjections: u32,
}

impl RepairPolicy {
    /// `patience_secs`: how long after a handoff before an attempt is
    /// stale. Unanswered probes back off from `probe_backoff_base_secs`,
    /// doubling up to `probe_backoff_cap_secs`. `max_reinjections` may be
    /// zero (probe only, never resend automatically).
    pub fn new(
        patience_secs: u64,
        probe_backoff_base_secs: u64,
        probe_backoff_cap_secs: u64,
        max_unanswered_probes: u32,
        max_reinjections: u32,
    ) -> Result<Self, RepairPolicyError> {
        if patience_secs == 0 {
            return Err(RepairPolicyError::ZeroPatience);
        }
        if probe_backoff_base_secs == 0 {
            return Err(RepairPolicyError::ZeroBackoff);
        }
        if probe_backoff_cap_secs < probe_backoff_base_secs {
            return Err(RepairPolicyError::BackoffCapBelowBase);
        }
        if max_unanswered_probes == 0 {
            return Err(RepairPolicyError::ZeroProbeBound);
        }
        Ok(Self {
            patience_secs,
            probe_backoff_base_secs,
            probe_backoff_cap_secs,
            max_unanswered_probes,
            max_reinjections,
        })
    }

    fn probe_backoff(&self, unanswered: u32) -> u64 {
        let shift = unanswered.saturating_sub(1).min(63);
        self.probe_backoff_base_secs
            .saturating_mul(1u64 << shift)
            .min(self.probe_backoff_cap_secs)
    }
}

/// Where repair stands for one logical message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairState {
    /// Nothing handed off yet.
    NotSent,
    /// Attempt `epoch` was handed off at `at`; waiting for evidence.
    Waiting { epoch: u32, at: u64 },
    /// A probe for attempt `epoch` is outstanding since `at`.
    Probing { epoch: u32, at: u64 },
    /// Probes went unanswered; probe again at `next_probe_at`.
    BackingOff { epoch: u32, next_probe_at: u64 },
    /// Explicit negative evidence for `epoch`; a new attempt is due.
    ReinjectionDue { epoch: u32 },
    /// Bounds reached: "Delivery unconfirmed". No automatic traffic.
    NeedsAttention { epoch: u32 },
    /// Authoritative destination evidence received. Terminal; a tombstone.
    Delivered,
    /// The user abandoned the message. Terminal.
    Cancelled,
}

/// What happened. Evidence events must already be judged authoritative
/// (or not) by the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairEvent {
    /// The payload for `epoch` left this Station (an intermediate handoff,
    /// not delivery).
    HandedOff {
        epoch: u32,
        at: u64,
    },
    /// A probe for the current epoch was sent.
    ProbeSent {
        at: u64,
    },
    /// Authoritative destination evidence (receipt or positive probe).
    PositiveEvidence,
    /// Authoritative explicit "not here" for the current epoch.
    NegativeEvidence,
    /// The outstanding probe got no answer by `at`.
    ProbeUnanswered {
        at: u64,
    },
    /// A materially new path or opportunity appeared.
    NewOpportunity {
        at: u64,
    },
    /// The user asked to try again.
    UserRetry {
        at: u64,
    },
    UserCancel,
}

/// What the Station should do next at `now`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairAction {
    /// Hand off the first attempt (epoch 1).
    SendFirst,
    /// Nothing until `until` (or new evidence).
    WaitUntil { until: u64 },
    /// Probe for compact status of `epoch` before any payload.
    Probe { epoch: u32 },
    /// Hand off the same logical message again as `epoch`.
    Reinject { epoch: u32 },
    /// Tell the user "Delivery unconfirmed"; no automatic traffic.
    AskUser,
    /// Nothing more to do.
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RepairError {
    /// An event that does not fit the current state (for example a
    /// handoff for an epoch other than the one that is due).
    Unexpected,
}

/// Repair state for one logical message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Repair {
    policy: RepairPolicy,
    state: RepairState,
    reinjections: u32,
    unanswered: u32,
}

impl Repair {
    pub fn new(policy: RepairPolicy) -> Self {
        Self {
            policy,
            state: RepairState::NotSent,
            reinjections: 0,
            unanswered: 0,
        }
    }

    pub fn state(&self) -> RepairState {
        self.state
    }

    /// The source copy may be dropped only after delivery or the user's
    /// cancel; an intermediate handoff is never enough.
    pub fn source_may_be_released(&self) -> bool {
        matches!(self.state, RepairState::Delivered | RepairState::Cancelled)
    }

    /// A delivered message suppresses any later stale re-injection of it.
    pub fn suppresses_reinjection(&self) -> bool {
        self.state == RepairState::Delivered
    }

    fn current_epoch(&self) -> Option<u32> {
        match self.state {
            RepairState::Waiting { epoch, .. }
            | RepairState::Probing { epoch, .. }
            | RepairState::BackingOff { epoch, .. }
            | RepairState::ReinjectionDue { epoch }
            | RepairState::NeedsAttention { epoch } => Some(epoch),
            _ => None,
        }
    }

    pub fn apply(&mut self, event: RepairEvent) -> Result<(), RepairError> {
        use RepairEvent as E;
        use RepairState as S;
        // Terminal states absorb everything; positive evidence after a
        // cancel changes nothing either.
        if matches!(self.state, S::Delivered | S::Cancelled) {
            return Ok(());
        }
        match event {
            E::PositiveEvidence => self.state = S::Delivered,
            E::UserCancel => self.state = S::Cancelled,
            E::HandedOff { epoch, at } => {
                let due = match self.state {
                    S::NotSent => 1,
                    S::ReinjectionDue { epoch } => epoch + 1,
                    _ => return Err(RepairError::Unexpected),
                };
                if epoch != due {
                    return Err(RepairError::Unexpected);
                }
                if epoch > 1 {
                    self.reinjections += 1;
                }
                self.unanswered = 0;
                self.state = S::Waiting { epoch, at };
            }
            E::ProbeSent { at } => match self.state {
                S::Waiting { epoch, .. }
                | S::BackingOff { epoch, .. }
                | S::NeedsAttention { epoch } => self.state = S::Probing { epoch, at },
                _ => return Err(RepairError::Unexpected),
            },
            E::NegativeEvidence => {
                let epoch = self.current_epoch().ok_or(RepairError::Unexpected)?;
                self.unanswered = 0;
                self.state = if self.reinjections < self.policy.max_reinjections {
                    S::ReinjectionDue { epoch }
                } else {
                    S::NeedsAttention { epoch }
                };
            }
            E::ProbeUnanswered { at } => {
                let S::Probing { epoch, .. } = self.state else {
                    return Err(RepairError::Unexpected);
                };
                self.unanswered += 1;
                self.state = if self.unanswered >= self.policy.max_unanswered_probes {
                    S::NeedsAttention { epoch }
                } else {
                    S::BackingOff {
                        epoch,
                        next_probe_at: at
                            .saturating_add(self.policy.probe_backoff(self.unanswered)),
                    }
                };
            }
            E::NewOpportunity { at } | E::UserRetry { at } => {
                // A new chance to learn something: probe now, with a fresh
                // allowance of unanswered probes. Never straight to payload.
                let epoch = self.current_epoch().ok_or(RepairError::Unexpected)?;
                if let S::ReinjectionDue { .. } | S::Probing { .. } = self.state {
                    return Ok(());
                }
                self.unanswered = 0;
                self.state = S::BackingOff {
                    epoch,
                    next_probe_at: at,
                };
            }
        }
        Ok(())
    }

    /// The next step at `now`.
    pub fn next_action(&self, now: u64) -> RepairAction {
        use RepairAction as A;
        use RepairState as S;
        match self.state {
            S::NotSent => A::SendFirst,
            S::Waiting { epoch, at } => {
                let stale_at = at.saturating_add(self.policy.patience_secs);
                if now >= stale_at {
                    A::Probe { epoch }
                } else {
                    A::WaitUntil { until: stale_at }
                }
            }
            // The caller times out an outstanding probe and reports it.
            S::Probing { at, .. } => A::WaitUntil {
                until: at.saturating_add(self.policy.patience_secs),
            },
            S::BackingOff {
                epoch,
                next_probe_at,
            } => {
                if now >= next_probe_at {
                    A::Probe { epoch }
                } else {
                    A::WaitUntil {
                        until: next_probe_at,
                    }
                }
            }
            S::ReinjectionDue { epoch } => A::Reinject { epoch: epoch + 1 },
            S::NeedsAttention { .. } => A::AskUser,
            S::Delivered | S::Cancelled => A::Done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(max_reinjections: u32) -> RepairPolicy {
        // patience 1 h, probe backoff 10 min doubling to 2 h, 3 unanswered.
        RepairPolicy::new(3_600, 600, 7_200, 3, max_reinjections).unwrap()
    }

    fn sent(max_reinjections: u32) -> Repair {
        let mut r = Repair::new(policy(max_reinjections));
        assert_eq!(r.next_action(0), RepairAction::SendFirst);
        r.apply(RepairEvent::HandedOff {
            epoch: 1,
            at: 1_000,
        })
        .unwrap();
        r
    }

    #[test]
    fn policy_validation() {
        assert_eq!(
            RepairPolicy::new(0, 1, 1, 1, 0),
            Err(RepairPolicyError::ZeroPatience)
        );
        assert_eq!(
            RepairPolicy::new(1, 0, 1, 1, 0),
            Err(RepairPolicyError::ZeroBackoff)
        );
        assert_eq!(
            RepairPolicy::new(1, 2, 1, 1, 0),
            Err(RepairPolicyError::BackoffCapBelowBase)
        );
        assert_eq!(
            RepairPolicy::new(1, 1, 1, 0, 0),
            Err(RepairPolicyError::ZeroProbeBound)
        );
        assert!(RepairPolicy::new(1, 1, 1, 1, 0).is_ok());
    }

    #[test]
    fn missing_evidence_is_unknown_and_waits_then_probes_not_resends() {
        let r = sent(2);
        assert!(!r.source_may_be_released());
        assert_eq!(
            r.next_action(1_000 + 3_599),
            RepairAction::WaitUntil { until: 4_600 }
        );
        assert_eq!(r.next_action(4_600), RepairAction::Probe { epoch: 1 });
    }

    #[test]
    fn positive_evidence_ends_repair_and_becomes_a_tombstone() {
        let mut r = sent(2);
        r.apply(RepairEvent::PositiveEvidence).unwrap();
        assert_eq!(r.state(), RepairState::Delivered);
        assert_eq!(r.next_action(u64::MAX), RepairAction::Done);
        assert!(r.source_may_be_released());
        assert!(r.suppresses_reinjection());
        // Later stale events change nothing.
        r.apply(RepairEvent::NegativeEvidence).unwrap();
        r.apply(RepairEvent::HandedOff { epoch: 9, at: 9 }).unwrap();
        assert_eq!(r.state(), RepairState::Delivered);
    }

    #[test]
    fn unanswered_probes_back_off_then_need_attention_without_resending() {
        let mut r = sent(5);
        r.apply(RepairEvent::ProbeSent { at: 4_600 }).unwrap();
        r.apply(RepairEvent::ProbeUnanswered { at: 5_000 }).unwrap();
        assert_eq!(
            r.next_action(5_000),
            RepairAction::WaitUntil { until: 5_600 }
        );
        r.apply(RepairEvent::ProbeSent { at: 5_600 }).unwrap();
        r.apply(RepairEvent::ProbeUnanswered { at: 6_000 }).unwrap();
        assert_eq!(
            r.next_action(6_000),
            RepairAction::WaitUntil { until: 7_200 }
        );
        r.apply(RepairEvent::ProbeSent { at: 7_200 }).unwrap();
        r.apply(RepairEvent::ProbeUnanswered { at: 8_000 }).unwrap();
        // No response never turned into a resend, despite 5 allowed.
        assert_eq!(r.state(), RepairState::NeedsAttention { epoch: 1 });
        assert_eq!(r.next_action(u64::MAX), RepairAction::AskUser);
        assert!(!r.source_may_be_released());
    }

    #[test]
    fn backoff_is_capped() {
        let p = RepairPolicy::new(1, 600, 7_200, 100, 0).unwrap();
        assert_eq!(p.probe_backoff(1), 600);
        assert_eq!(p.probe_backoff(4), 4_800);
        assert_eq!(p.probe_backoff(5), 7_200);
        assert_eq!(p.probe_backoff(99), 7_200);
    }

    #[test]
    fn explicit_negative_reinjects_same_message_under_next_epoch_bounded() {
        let mut r = sent(1);
        r.apply(RepairEvent::ProbeSent { at: 4_600 }).unwrap();
        r.apply(RepairEvent::NegativeEvidence).unwrap();
        assert_eq!(r.next_action(4_700), RepairAction::Reinject { epoch: 2 });
        // Only the due epoch is accepted.
        assert_eq!(
            r.apply(RepairEvent::HandedOff {
                epoch: 3,
                at: 4_700
            }),
            Err(RepairError::Unexpected)
        );
        r.apply(RepairEvent::HandedOff {
            epoch: 2,
            at: 4_700,
        })
        .unwrap();
        assert_eq!(
            r.state(),
            RepairState::Waiting {
                epoch: 2,
                at: 4_700
            }
        );
        // The bound (1) is used up: the next negative asks the user.
        r.apply(RepairEvent::ProbeSent { at: 8_300 }).unwrap();
        r.apply(RepairEvent::NegativeEvidence).unwrap();
        assert_eq!(r.state(), RepairState::NeedsAttention { epoch: 2 });
    }

    #[test]
    fn zero_reinjections_means_probe_only() {
        let mut r = sent(0);
        r.apply(RepairEvent::ProbeSent { at: 4_600 }).unwrap();
        r.apply(RepairEvent::NegativeEvidence).unwrap();
        assert_eq!(r.next_action(5_000), RepairAction::AskUser);
    }

    #[test]
    fn new_opportunity_or_user_retry_probes_first_never_payload() {
        let mut r = sent(2);
        for _ in 0..3 {
            r.apply(RepairEvent::ProbeSent { at: 4_600 }).unwrap();
            r.apply(RepairEvent::ProbeUnanswered { at: 4_700 }).unwrap();
            if r.state() == (RepairState::NeedsAttention { epoch: 1 }) {
                break;
            }
        }
        assert_eq!(r.state(), RepairState::NeedsAttention { epoch: 1 });
        r.apply(RepairEvent::NewOpportunity { at: 9_000 }).unwrap();
        assert_eq!(r.next_action(9_000), RepairAction::Probe { epoch: 1 });
        // A fresh allowance of unanswered probes.
        r.apply(RepairEvent::ProbeSent { at: 9_000 }).unwrap();
        r.apply(RepairEvent::ProbeUnanswered { at: 9_100 }).unwrap();
        assert!(matches!(r.state(), RepairState::BackingOff { .. }));
        r.apply(RepairEvent::UserRetry { at: 9_200 }).unwrap();
        assert_eq!(r.next_action(9_200), RepairAction::Probe { epoch: 1 });
    }

    #[test]
    fn positive_evidence_still_wins_after_needs_attention() {
        let mut r = sent(0);
        r.apply(RepairEvent::ProbeSent { at: 4_600 }).unwrap();
        r.apply(RepairEvent::NegativeEvidence).unwrap();
        assert_eq!(r.next_action(5_000), RepairAction::AskUser);
        r.apply(RepairEvent::PositiveEvidence).unwrap();
        assert_eq!(r.next_action(5_000), RepairAction::Done);
    }

    #[test]
    fn cancel_is_terminal_and_releases_the_source() {
        let mut r = sent(2);
        r.apply(RepairEvent::UserCancel).unwrap();
        assert!(r.source_may_be_released());
        assert!(!r.suppresses_reinjection());
        r.apply(RepairEvent::PositiveEvidence).unwrap();
        assert_eq!(r.state(), RepairState::Cancelled);
    }

    #[test]
    fn out_of_order_events_are_refused() {
        let mut r = Repair::new(policy(1));
        assert_eq!(
            r.apply(RepairEvent::ProbeSent { at: 1 }),
            Err(RepairError::Unexpected)
        );
        assert_eq!(
            r.apply(RepairEvent::NegativeEvidence),
            Err(RepairError::Unexpected)
        );
        assert_eq!(
            r.apply(RepairEvent::HandedOff { epoch: 2, at: 1 }),
            Err(RepairError::Unexpected)
        );
        let mut r = sent(1);
        assert_eq!(
            r.apply(RepairEvent::ProbeUnanswered { at: 2 }),
            Err(RepairError::Unexpected)
        );
        assert_eq!(
            r.apply(RepairEvent::HandedOff { epoch: 2, at: 2 }),
            Err(RepairError::Unexpected)
        );
    }
}
