//! Network rendezvous window timing (ADR-012 section 5).
//!
//! "Rendezvous windows are a network-wide deterministic schedule: window
//! start times derived from UTC ... Every Station computes the same
//! schedule offline; no live coordination is needed to know when to
//! listen." This module is that computation, and the time-source rule that
//! goes with it: "Without a valid time source a Station listens
//! continuously where it can, and otherwise waits rather than transmitting
//! into a window it may have mistimed."
//!
//! Interval, window length and guard time are tuning values ADR-012 leaves
//! to measurement, so [`WindowPolicy`] has no defaults. They, and the epoch,
//! must be the same on every Station for windows to line up; distributing
//! them is not this module's job.
//!
//! Guard time is the clock error allowed for each Station. A window is
//! heard from `guard` before its nominal start to `guard` after its nominal
//! end, and transmitted in only from `guard` after the start to `guard`
//! before the end. Two Stations each within `guard` of true UTC then always
//! transmit while the other is listening.
//!
//! The window number ([`Window::index`]) is what a channel rotation would
//! draw from the signed legal channel catalog. The catalog and the draw are
//! not defined yet (ADR-012, patent register PR-4), so no channel is chosen
//! here. Windows are rendezvous timing only, not TDMA slots (PR-5).
//!
//! Times are Unix milliseconds (UTC). Nothing here reads a clock, keys a
//! radio or is called by the daemon yet.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowPolicyError {
    ZeroInterval,
    ZeroLength,
    /// The transmit part (length minus two guards) would be empty.
    GuardTooLarge,
    /// Listening spans (length plus two guards) of neighbouring windows
    /// would overlap.
    IntervalTooShort,
}

/// The network-wide schedule. Milliseconds throughout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPolicy {
    epoch_ms: i64,
    interval_ms: i64,
    length_ms: i64,
    guard_ms: i64,
}

impl WindowPolicy {
    /// `epoch_ms` is the UTC start of window 0; windows repeat every
    /// `interval_ms` before and after it.
    pub fn new(
        epoch_ms: i64,
        interval_ms: i64,
        length_ms: i64,
        guard_ms: i64,
    ) -> Result<Self, WindowPolicyError> {
        if interval_ms <= 0 {
            return Err(WindowPolicyError::ZeroInterval);
        }
        if length_ms <= 0 {
            return Err(WindowPolicyError::ZeroLength);
        }
        if guard_ms < 0 || guard_ms.saturating_mul(2) >= length_ms {
            return Err(WindowPolicyError::GuardTooLarge);
        }
        if length_ms.saturating_add(guard_ms.saturating_mul(2)) > interval_ms {
            return Err(WindowPolicyError::IntervalTooShort);
        }
        Ok(Self {
            epoch_ms,
            interval_ms,
            length_ms,
            guard_ms,
        })
    }

    pub fn window(&self, index: i64) -> Window {
        let start_ms = self.epoch_ms + index * self.interval_ms;
        Window {
            index,
            start_ms,
            end_ms: start_ms + self.length_ms,
            guard_ms: self.guard_ms,
        }
    }

    /// The window whose nominal span holds `at_ms`, if any.
    pub fn window_at(&self, at_ms: i64) -> Option<Window> {
        let w = self.window((at_ms - self.epoch_ms).div_euclid(self.interval_ms));
        (at_ms < w.end_ms).then_some(w)
    }

    /// The first window this Station attends whose listening span has not
    /// ended at `at_ms`. A Station attending `every` = 1 attends all windows
    /// (Eager); `every` = n attends window numbers divisible by n, so
    /// Stations attending different subsets still share windows.
    pub fn next_attended(&self, at_ms: i64, every: u32) -> Window {
        let every = i64::from(every.max(1));
        // First window whose listening span ends after `at_ms`.
        let mut index =
            (at_ms - self.guard_ms - self.length_ms - self.epoch_ms).div_euclid(self.interval_ms);
        while self.window(index).listen_end_ms() <= at_ms {
            index += 1;
        }
        let rem = index.rem_euclid(every);
        if rem != 0 {
            index += every - rem;
        }
        self.window(index)
    }
}

/// One rendezvous window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    /// Window number since the epoch (negative before it). The input a
    /// channel rotation would use.
    pub index: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    guard_ms: i64,
}

impl Window {
    pub fn listen_start_ms(&self) -> i64 {
        self.start_ms - self.guard_ms
    }

    pub fn listen_end_ms(&self) -> i64 {
        self.end_ms + self.guard_ms
    }

    pub fn transmit_start_ms(&self) -> i64 {
        self.start_ms + self.guard_ms
    }

    pub fn transmit_end_ms(&self) -> i64 {
        self.end_ms - self.guard_ms
    }
}

/// Whether the Station's clock can be trusted to within the guard time.
/// Deciding that (GNSS fix, NTP sync age, drift since) is the caller's job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeSource {
    /// GNSS (the radio's or the boat's NMEA feed) or NTP, within guard.
    Valid,
    Invalid,
}

/// What the Station should do with the radio at `at_ms`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioPlan {
    /// Inside an attended window's transmit span with a valid clock.
    ListenAndTransmit(Window),
    /// Inside an attended window's listening span, outside its transmit
    /// span.
    Listen(Window),
    /// No valid time source, but the Station can listen without borrowing
    /// (R2 secondary receiver, R3, R4): listen, never transmit.
    ListenContinuously,
    /// Nothing to do until this window's listening span starts.
    WaitFor(Window),
    /// No valid time source and no way to listen without borrowing: wait.
    WaitForValidTime,
}

/// ADR-012 section 5 for one instant. `can_listen_continuously` is true for
/// profiles that hear without borrowing the shared radio (R2, R3, R4).
pub fn radio_plan(
    policy: &WindowPolicy,
    at_ms: i64,
    every: u32,
    time: TimeSource,
    can_listen_continuously: bool,
) -> RadioPlan {
    if time == TimeSource::Invalid {
        return if can_listen_continuously {
            RadioPlan::ListenContinuously
        } else {
            RadioPlan::WaitForValidTime
        };
    }
    let w = policy.next_attended(at_ms, every);
    if at_ms < w.listen_start_ms() {
        RadioPlan::WaitFor(w)
    } else if at_ms >= w.transmit_start_ms() && at_ms < w.transmit_end_ms() {
        RadioPlan::ListenAndTransmit(w)
    } else {
        RadioPlan::Listen(w)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;

    // A 20-minute interval with 5-minute windows and 30 s guard, epoch at
    // 2026-01-01T00:00Z. Illustration only; ADR-012 sets no values.
    fn policy() -> WindowPolicy {
        WindowPolicy::new(1_767_225_600_000, 20 * MIN, 5 * MIN, 30_000).unwrap()
    }

    #[test]
    fn policy_validation() {
        assert_eq!(
            WindowPolicy::new(0, 0, 1, 0),
            Err(WindowPolicyError::ZeroInterval)
        );
        assert_eq!(
            WindowPolicy::new(0, 10, 0, 0),
            Err(WindowPolicyError::ZeroLength)
        );
        assert_eq!(
            WindowPolicy::new(0, 100, 10, 5),
            Err(WindowPolicyError::GuardTooLarge)
        );
        assert_eq!(
            WindowPolicy::new(0, 100, 10, -1),
            Err(WindowPolicyError::GuardTooLarge)
        );
        assert_eq!(
            WindowPolicy::new(0, 13, 10, 2),
            Err(WindowPolicyError::IntervalTooShort)
        );
        assert!(WindowPolicy::new(0, 14, 10, 2).is_ok());
    }

    #[test]
    fn every_station_computes_the_same_windows() {
        let p = policy();
        let a = p.window_at(p.window(1234).start_ms + 90_000).unwrap();
        let b = policy().window_at(a.start_ms + 4 * MIN).unwrap();
        assert_eq!(a, b);
        assert_eq!(a.index, 1234);
        assert_eq!(a.end_ms - a.start_ms, 5 * MIN);
        // Between windows there is none; end is exclusive.
        assert_eq!(p.window_at(a.end_ms), None);
        assert_eq!(p.window_at(a.start_ms - 1), None);
        // Before the epoch works the same way.
        assert_eq!(p.window_at(p.window(-3).start_ms).unwrap().index, -3);
    }

    #[test]
    fn guard_makes_transmit_fall_inside_the_other_stations_listening() {
        let p = policy();
        let w = p.window(7);
        let g = 30_000;
        // Our clock up to g fast, theirs up to g slow, or the reverse: our
        // transmit span in true time still sits in their listening span.
        for (ours, theirs) in [(g, -g), (-g, g), (0, 0)] {
            let tx_true = (w.transmit_start_ms() - ours, w.transmit_end_ms() - ours);
            let rx_true = (w.listen_start_ms() - theirs, w.listen_end_ms() - theirs);
            assert!(rx_true.0 <= tx_true.0 && tx_true.1 <= rx_true.1);
        }
        assert_eq!(w.transmit_end_ms() - w.transmit_start_ms(), 4 * MIN);
    }

    #[test]
    fn next_attended_respects_the_subset_and_guard() {
        let p = policy();
        let w5 = p.window(5);
        assert_eq!(p.next_attended(w5.start_ms, 1).index, 5);
        // Still inside window 5's trailing guard: still window 5.
        assert_eq!(p.next_attended(w5.end_ms + 29_999, 1).index, 5);
        assert_eq!(p.next_attended(w5.end_ms + 30_000, 1).index, 6);
        // Every third window: 6 is the next multiple of 3 after 5.
        assert_eq!(p.next_attended(w5.start_ms, 3).index, 6);
        // Stations attending every 2nd and every 3rd window meet at 6, 12...
        let a = p.next_attended(w5.start_ms, 2);
        let b = p.next_attended(w5.start_ms, 3);
        assert_eq!((a.index, b.index), (6, 6));
        // every = 0 is treated as every window.
        assert_eq!(p.next_attended(w5.start_ms, 0).index, 5);
        assert_eq!(p.next_attended(p.window(-2).start_ms, 4).index, 0);
    }

    #[test]
    fn plan_with_a_valid_clock() {
        let p = policy();
        let w = p.window(9);
        let at = |ms| radio_plan(&p, ms, 1, TimeSource::Valid, false);
        assert_eq!(at(w.listen_start_ms() - 1), RadioPlan::WaitFor(w));
        assert_eq!(at(w.listen_start_ms()), RadioPlan::Listen(w));
        assert_eq!(at(w.transmit_start_ms()), RadioPlan::ListenAndTransmit(w));
        assert_eq!(at(w.transmit_end_ms() - 1), RadioPlan::ListenAndTransmit(w));
        assert_eq!(at(w.transmit_end_ms()), RadioPlan::Listen(w));
        assert_eq!(at(w.listen_end_ms() - 1), RadioPlan::Listen(w));
        assert_eq!(at(w.listen_end_ms()), RadioPlan::WaitFor(p.window(10)));
    }

    #[test]
    fn invalid_clock_never_transmits() {
        let p = policy();
        let mid = p.window(9).start_ms + 2 * MIN;
        assert_eq!(
            radio_plan(&p, mid, 1, TimeSource::Invalid, true),
            RadioPlan::ListenContinuously
        );
        assert_eq!(
            radio_plan(&p, mid, 1, TimeSource::Invalid, false),
            RadioPlan::WaitForValidTime
        );
    }
}
