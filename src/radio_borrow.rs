//! Rules for borrowing the boat's shared SSB (ADR-012 section 4, radio
//! profiles R1 and R2). ADR-012: "The Station may borrow the shared SSB only
//! under these rules. Each must be enforced in software and tested."
//!
//! This module is the decision half only. It never talks to the radio:
//! callers read the rig through `rigctld` (the only process that opens the
//! radio's control port, ADR-012 section 7) and carry out what these
//! functions return. Nothing here is called by the daemon yet, and nothing
//! here is RF permission; regulatory and Phase 5 gates still apply.
//!
//! The six rules and where each lives:
//!
//! 1. Voice-busy check: [`before_window`] postpones on recent crew-channel
//!    activity or a busy/DCD indication.
//! 2. Crew override wins: [`before_window`] skips when the rig's
//!    frequency/mode differs from what the Station last recorded;
//!    [`BorrowSession::check`] aborts when it changes during the window, and
//!    then releases *without* retuning, so the crew's own setting stands.
//! 3. Quiet calendar: [`before_window`] never borrows a window that overlaps
//!    an owner-entered net or broadcast time ([`QuietCalendar`]).
//! 4. Listen before transmit on the data channel: [`BorrowSession::may_transmit`]
//!    refuses while Mercury reports the channel busy or cannot say.
//! 5. Restore: every way out of a [`BorrowSession`] other than a crew
//!    override returns [`Release::RestoreTo`] the recorded setting,
//!    including errors and a rig that stops answering.
//! 6. No radio power control: a rig that does not answer defers the window
//!    with a reason for the UI ([`Skip::RadioNotAnswering`]); there is no
//!    power-on action to return.
//!
//! The look-back for recent voice activity is tuning (ADR-012 leaves
//! numeric values to measurement), so it is a required input.

use std::time::Duration;

/// What the rig reported through `rigctld`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RigSetting {
    pub frequency_hz: u64,
    /// Hamlib mode name as reported (for example `USB`).
    pub mode: String,
}

/// One read of the rig. `NotAnswering` covers a rig that is off, a cable
/// fault, or `rigctld` getting no reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RigReading {
    Answered(RigSetting),
    NotAnswering,
}

/// A span of UTC time, `[start, end)` in Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcSpan {
    pub start_unix: i64,
    pub end_unix: i64,
}

impl UtcSpan {
    fn overlaps(&self, other: &UtcSpan) -> bool {
        self.start_unix < other.end_unix && other.start_unix < self.end_unix
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CalendarError {
    /// A span or daily entry that ends at or before it starts.
    EmptySpan,
    /// A daily time past 24:00.
    MinuteOutOfRange,
}

/// Owner-entered nets and weather broadcasts the Station must never borrow
/// (rule 3). Daily entries are UTC minutes of the day and may run past
/// midnight (for example 23:30 to 00:15).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QuietCalendar {
    daily: Vec<(u32, u32)>,
    once: Vec<UtcSpan>,
}

impl QuietCalendar {
    pub fn new() -> Self {
        Self::default()
    }

    /// A net or broadcast every day from `start_minute` to `end_minute`
    /// (UTC, 0 to 1440). An end before the start runs past midnight.
    pub fn add_daily(&mut self, start_minute: u32, end_minute: u32) -> Result<(), CalendarError> {
        if start_minute > 1440 || end_minute > 1440 {
            return Err(CalendarError::MinuteOutOfRange);
        }
        if start_minute == end_minute {
            return Err(CalendarError::EmptySpan);
        }
        self.daily.push((start_minute, end_minute));
        Ok(())
    }

    pub fn add_once(&mut self, span: UtcSpan) -> Result<(), CalendarError> {
        if span.end_unix <= span.start_unix {
            return Err(CalendarError::EmptySpan);
        }
        self.once.push(span);
        Ok(())
    }

    /// Whether any quiet time overlaps `window`.
    pub fn blocks(&self, window: &UtcSpan) -> bool {
        if self.once.iter().any(|q| q.overlaps(window)) {
            return true;
        }
        // Check every day the window touches, plus the day before for
        // entries that run past midnight.
        let first_day = window.start_unix.div_euclid(86_400) - 1;
        let last_day = (window.end_unix - 1).div_euclid(86_400);
        (first_day..=last_day).any(|day| {
            self.daily.iter().any(|&(start, end)| {
                let base = day * 86_400;
                let start_unix = base + i64::from(start) * 60;
                let mut end_unix = base + i64::from(end) * 60;
                if end < start {
                    end_unix += 86_400;
                }
                UtcSpan {
                    start_unix,
                    end_unix,
                }
                .overlaps(window)
            })
        })
    }
}

/// Why a window is not borrowed. Every reason is for the UI as well as the
/// log: the owner should be able to see why the Station stayed quiet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Rule 3.
    QuietCalendar,
    /// Rule 6: the rig did not answer; the Station never powers it on.
    RadioNotAnswering,
    /// Rule 2: the rig is not where the Station last recorded it.
    CrewChangedSetting {
        recorded: RigSetting,
        found: RigSetting,
    },
    /// Rule 2, first sighting: nothing recorded yet to compare with. The
    /// setting is recorded now and the next window can proceed.
    NoRecordedSetting { found: RigSetting },
    /// Rule 1: crew-channel activity within the look-back.
    RecentVoiceActivity { seconds_ago: u64 },
    /// Rule 1: the rig's own busy/DCD indication.
    ChannelBusy,
}

/// Inputs gathered just before a window.
#[derive(Clone, Debug)]
pub struct BeforeWindow<'a> {
    pub now_unix: i64,
    pub window: UtcSpan,
    pub reading: RigReading,
    /// The frequency/mode the Station last recorded for this rig.
    pub recorded: Option<&'a RigSetting>,
    /// Last receive-audio energy on the crew's channel above the caller's
    /// threshold, Unix seconds.
    pub last_voice_activity_unix: Option<i64>,
    /// The rig's busy/DCD indication where the control protocol has one.
    pub busy_indication: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BorrowPolicy {
    /// Crew-channel activity this recent postpones the window (rule 1).
    pub voice_lookback: Duration,
}

/// The outcome of the pre-window checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    /// Borrow the radio. Restore to `restore_to` afterwards (rule 5).
    Borrow {
        restore_to: RigSetting,
    },
    Skip(Skip),
}

/// Rules 1, 2, 3 and 6, checked in that order of cheapness: calendar, rig
/// answering, crew override, voice activity, busy indication. Any doubt
/// skips the window.
pub fn before_window(
    policy: &BorrowPolicy,
    facts: &BeforeWindow<'_>,
    calendar: &QuietCalendar,
) -> Decision {
    if calendar.blocks(&facts.window) {
        return Decision::Skip(Skip::QuietCalendar);
    }
    let found = match &facts.reading {
        RigReading::Answered(setting) => setting.clone(),
        RigReading::NotAnswering => return Decision::Skip(Skip::RadioNotAnswering),
    };
    match facts.recorded {
        None => return Decision::Skip(Skip::NoRecordedSetting { found }),
        Some(recorded) if *recorded != found => {
            return Decision::Skip(Skip::CrewChangedSetting {
                recorded: recorded.clone(),
                found,
            })
        }
        Some(_) => {}
    }
    if let Some(at) = facts.last_voice_activity_unix {
        // Activity stamped in the future (clock step) counts as now.
        let ago = facts.now_unix.saturating_sub(at).max(0) as u64;
        if Duration::from_secs(ago) < policy.voice_lookback {
            return Decision::Skip(Skip::RecentVoiceActivity { seconds_ago: ago });
        }
    }
    if facts.busy_indication == Some(true) {
        return Decision::Skip(Skip::ChannelBusy);
    }
    Decision::Borrow { restore_to: found }
}

/// Why a borrowed window ended early.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Abort {
    /// Rule 2: the crew retuned the rig during the window.
    CrewOverride { found: RigSetting },
    /// The rig stopped answering during the window.
    RadioNotAnswering,
    /// The caller hit an error of its own (modem, session, software).
    Error,
}

/// What the caller must do to the rig when a window ends.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Release {
    /// Rule 5: set the rig back to this frequency and mode, and record it
    /// as the Station's setting for the next window's crew-override check.
    RestoreTo(RigSetting),
    /// Rule 2: the crew has the radio. Do not touch it until the next
    /// window; record `crew_setting` as last seen.
    LeaveForCrew { crew_setting: RigSetting },
}

/// One borrowed window, from tuning to the data channel until release.
#[derive(Debug)]
pub struct BorrowSession {
    restore_to: RigSetting,
    data_channel: RigSetting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Continue,
    Ended(Abort, Release),
}

impl BorrowSession {
    /// Start a session from a `Decision::Borrow`. The caller then tunes the
    /// rig to `data_channel`.
    pub fn start(restore_to: RigSetting, data_channel: RigSetting) -> Self {
        Self {
            restore_to,
            data_channel,
        }
    }

    /// Check a reading taken during the window. Anything other than the
    /// data channel the Station set is the crew's doing (rule 2).
    pub fn check(&self, reading: &RigReading) -> Step {
        match reading {
            RigReading::Answered(setting) if *setting == self.data_channel => Step::Continue,
            RigReading::Answered(setting) => Step::Ended(
                Abort::CrewOverride {
                    found: setting.clone(),
                },
                Release::LeaveForCrew {
                    crew_setting: setting.clone(),
                },
            ),
            RigReading::NotAnswering => Step::Ended(
                Abort::RadioNotAnswering,
                Release::RestoreTo(self.restore_to.clone()),
            ),
        }
    }

    /// Rule 4: transmit only when Mercury reports the data channel clear.
    /// `None` (Mercury cannot say) is not clear.
    pub fn may_transmit(&self, mercury_channel_busy: Option<bool>) -> bool {
        mercury_channel_busy == Some(false)
    }

    /// Normal end of the window (rule 5).
    pub fn finish(self) -> Release {
        Release::RestoreTo(self.restore_to)
    }

    /// The caller's own error ends the window; still restore (rule 5).
    pub fn fail(self) -> (Abort, Release) {
        (Abort::Error, Release::RestoreTo(self.restore_to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    fn rig(hz: u64, mode: &str) -> RigSetting {
        RigSetting {
            frequency_hz: hz,
            mode: mode.to_string(),
        }
    }

    fn crew() -> RigSetting {
        rig(8_294_000, "USB")
    }

    fn data() -> RigSetting {
        rig(7_102_000, "USB")
    }

    fn policy() -> BorrowPolicy {
        BorrowPolicy {
            voice_lookback: Duration::from_secs(600),
        }
    }

    fn window(start_unix: i64, minutes: i64) -> UtcSpan {
        UtcSpan {
            start_unix,
            end_unix: start_unix + minutes * 60,
        }
    }

    fn facts(recorded: Option<&RigSetting>) -> BeforeWindow<'_> {
        BeforeWindow {
            now_unix: 10 * DAY + 3_600,
            window: window(10 * DAY + 3_600, 10),
            reading: RigReading::Answered(crew()),
            recorded,
            last_voice_activity_unix: None,
            busy_indication: Some(false),
        }
    }

    #[test]
    fn clear_conditions_borrow_and_remember_what_to_restore() {
        let recorded = crew();
        assert_eq!(
            before_window(&policy(), &facts(Some(&recorded)), &QuietCalendar::new()),
            Decision::Borrow { restore_to: crew() }
        );
    }

    #[test]
    fn rule3_quiet_calendar_blocks_overlapping_windows_only() {
        let recorded = crew();
        let mut cal = QuietCalendar::new();
        // Daily net 01:05-01:30 UTC; the window is 01:00-01:10.
        cal.add_daily(65, 90).unwrap();
        assert_eq!(
            before_window(&policy(), &facts(Some(&recorded)), &cal),
            Decision::Skip(Skip::QuietCalendar)
        );
        // A window that ends exactly when the net starts is fine.
        let mut f = facts(Some(&recorded));
        f.window = window(10 * DAY + 3_600 - 300, 5);
        assert!(matches!(
            before_window(&policy(), &f, &cal),
            Decision::Borrow { .. }
        ));
    }

    #[test]
    fn rule3_daily_entries_run_past_midnight() {
        let mut cal = QuietCalendar::new();
        cal.add_daily(23 * 60 + 30, 15).unwrap(); // 23:30-00:15
        assert!(cal.blocks(&window(5 * DAY + 10 * 60, 5))); // 00:10 next day
        assert!(cal.blocks(&window(5 * DAY - 10 * 60, 5))); // 23:50
        assert!(!cal.blocks(&window(5 * DAY + 15 * 60, 5))); // 00:15
        assert!(!cal.blocks(&window(5 * DAY + 12 * 3_600, 60)));
        assert_eq!(cal.add_daily(10, 10), Err(CalendarError::EmptySpan));
        assert_eq!(cal.add_daily(0, 1441), Err(CalendarError::MinuteOutOfRange));
        assert!(cal.add_daily(1380, 1440).is_ok());
    }

    #[test]
    fn rule3_one_off_entries() {
        let mut cal = QuietCalendar::new();
        cal.add_once(window(1_000_000, 30)).unwrap();
        assert!(cal.blocks(&window(1_000_000 + 29 * 60, 10)));
        assert!(!cal.blocks(&window(1_000_000 + 30 * 60, 10)));
        assert_eq!(
            cal.add_once(UtcSpan {
                start_unix: 5,
                end_unix: 5
            }),
            Err(CalendarError::EmptySpan)
        );
    }

    #[test]
    fn rule6_radio_off_defers_with_a_reason_and_no_power_action() {
        let recorded = crew();
        let mut f = facts(Some(&recorded));
        f.reading = RigReading::NotAnswering;
        assert_eq!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Skip(Skip::RadioNotAnswering)
        );
    }

    #[test]
    fn rule2_crew_retune_before_the_window_skips_it() {
        let recorded = rig(4_146_000, "USB");
        assert_eq!(
            before_window(&policy(), &facts(Some(&recorded)), &QuietCalendar::new()),
            Decision::Skip(Skip::CrewChangedSetting {
                recorded: rig(4_146_000, "USB"),
                found: crew()
            })
        );
        // Mode alone counts as a change.
        let recorded = rig(8_294_000, "LSB");
        assert!(matches!(
            before_window(&policy(), &facts(Some(&recorded)), &QuietCalendar::new()),
            Decision::Skip(Skip::CrewChangedSetting { .. })
        ));
    }

    #[test]
    fn rule2_nothing_recorded_yet_skips_and_records() {
        assert_eq!(
            before_window(&policy(), &facts(None), &QuietCalendar::new()),
            Decision::Skip(Skip::NoRecordedSetting { found: crew() })
        );
    }

    #[test]
    fn rule1_recent_voice_or_busy_postpones() {
        let recorded = crew();
        let mut f = facts(Some(&recorded));
        f.last_voice_activity_unix = Some(f.now_unix - 599);
        assert_eq!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Skip(Skip::RecentVoiceActivity { seconds_ago: 599 })
        );
        f.last_voice_activity_unix = Some(f.now_unix - 600);
        assert!(matches!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Borrow { .. }
        ));
        // Activity stamped after "now" (clock step) is treated as now.
        f.last_voice_activity_unix = Some(f.now_unix + 3_600);
        assert_eq!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Skip(Skip::RecentVoiceActivity { seconds_ago: 0 })
        );
        f.last_voice_activity_unix = None;
        f.busy_indication = Some(true);
        assert_eq!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Skip(Skip::ChannelBusy)
        );
        // No busy indication available is not a reason to skip; the rig
        // simply has none (rule 1: "where the control protocol provides it").
        f.busy_indication = None;
        assert!(matches!(
            before_window(&policy(), &f, &QuietCalendar::new()),
            Decision::Borrow { .. }
        ));
    }

    #[test]
    fn rule2_crew_retune_during_the_window_aborts_without_retuning() {
        let session = BorrowSession::start(crew(), data());
        assert_eq!(session.check(&RigReading::Answered(data())), Step::Continue);
        let theirs = rig(2_182_000, "USB");
        assert_eq!(
            session.check(&RigReading::Answered(theirs.clone())),
            Step::Ended(
                Abort::CrewOverride {
                    found: theirs.clone()
                },
                Release::LeaveForCrew {
                    crew_setting: theirs
                }
            )
        );
    }

    #[test]
    fn rule5_every_other_exit_restores() {
        let session = BorrowSession::start(crew(), data());
        assert_eq!(
            session.check(&RigReading::NotAnswering),
            Step::Ended(Abort::RadioNotAnswering, Release::RestoreTo(crew()))
        );
        assert_eq!(session.finish(), Release::RestoreTo(crew()));
        let session = BorrowSession::start(crew(), data());
        assert_eq!(session.fail(), (Abort::Error, Release::RestoreTo(crew())));
    }

    #[test]
    fn rule4_transmit_only_on_a_clear_data_channel() {
        let session = BorrowSession::start(crew(), data());
        assert!(session.may_transmit(Some(false)));
        assert!(!session.may_transmit(Some(true)));
        assert!(!session.may_transmit(None));
    }
}
