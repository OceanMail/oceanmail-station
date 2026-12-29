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
//! An Emergency pass (ADR-030 decision 15, station #841) has its own check,
//! [`before_emergency`]: rules 1, 2, 4 and 6, but not rule 3, and rule 4
//! listens for a bounded time and then sends. On a shared radio (R1, R2)
//! with no voice reading nothing keys; a radio of the Station's own (R3,
//! R4) carries no crew voice and passes rules 1 and 2.
//! [`claim_for_emergency`] fixes the order: the check, then the radio
//! claim, then the pass.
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

/// Whether the radio also carries the crew's voice traffic (ADR-012
/// radio profiles).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RadioShare {
    /// R1 and R2: the boat's own SSB, shared with the crew. The voice rules
    /// apply, and they fail closed.
    Shared,
    /// R3 and R4: a radio of the Station's own that carries no crew voice,
    /// so the voice rules (1 and 2) pass.
    Own,
}

/// What the receive-audio monitor on the crew's channel says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoiceMonitor {
    /// No reading: no monitor, or it gave nothing. On a shared radio
    /// nothing keys (station #841).
    NoReading,
    /// The monitor works and has heard nothing above its threshold.
    Quiet,
    /// The last activity above the threshold, Unix seconds.
    HeardAt(i64),
}

/// Inputs gathered just before an Emergency pass (ADR-030 decision 15).
#[derive(Clone, Debug)]
pub struct BeforeEmergency<'a> {
    pub now_unix: i64,
    pub radio: RadioShare,
    pub reading: RigReading,
    /// The frequency/mode the Station last recorded for this rig.
    pub recorded: Option<&'a RigSetting>,
    pub voice: VoiceMonitor,
    /// The rig's busy/DCD indication where the control protocol has one.
    pub busy_indication: Option<bool>,
    /// Mercury's busy report for the channel the pass goes out on; `None`
    /// when it cannot say (rule 4).
    pub mercury_channel_busy: Option<bool>,
    /// How long this pass has already listened for a clear channel.
    pub listened: Duration,
}

/// Tuning for [`before_emergency`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EmergencyPolicy {
    /// Crew-channel activity this recent holds the pass (rule 1).
    pub voice_lookback: Duration,
    /// Rule 4: the longest a pass listens for a clear channel before it
    /// sends anyway, as Mercury bounds its station messages.
    pub listen_bound: Duration,
}

/// Rule 4's bound in the #823 write-up: about 10 seconds.
pub const EMERGENCY_LISTEN_BOUND: Duration = Duration::from_secs(10);

/// Why an Emergency pass does not key now. Every reason is for the log and
/// the helm, as with [`Skip`]. A skipped pass is tried again at the next
/// pass; nothing here gives up on the Emergency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmergencySkip {
    /// Rule 6: the rig did not answer; the Station never powers it on.
    RadioNotAnswering,
    /// Rule 2: the rig is not where the Station last recorded it: the crew
    /// is using it.
    CrewChangedSetting {
        recorded: RigSetting,
        found: RigSetting,
    },
    /// Rule 2, first sighting: nothing recorded to compare with. The caller
    /// records `found`, and the next pass can go.
    NoRecordedSetting { found: RigSetting },
    /// Rule 1 on a shared radio with no voice reading: fail closed.
    NoVoiceReading,
    /// Rule 1: crew-channel activity within the look-back.
    RecentVoiceActivity { seconds_ago: u64 },
    /// Rule 1: the rig's own busy/DCD indication.
    ChannelBusy,
}

/// Why [`claim_for_emergency`] did not start a pass.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EmergencyHold {
    /// Rule 4: the channel is not clear yet. Check again within `left`;
    /// once the bound has passed, the pass goes.
    Listen {
        left: Duration,
    },
    Skip(EmergencySkip),
}

/// Rules 1, 2, 4 and 6 before an Emergency pass (station #841, ADR-030
/// decision 15). Rule 3, the quiet calendar, does not apply: an Emergency
/// may go out in a net or weather time, so this takes no calendar.
///
/// Checked in this order: rig answering (6), then on a shared radio the
/// crew override (2) and the voice rules (1), then listen before transmit
/// (4). `Ok` means the pass may key, on the rig setting it gives.
pub fn before_emergency(
    policy: &EmergencyPolicy,
    facts: &BeforeEmergency<'_>,
) -> Result<RigSetting, EmergencyHold> {
    let skip = |s| Err(EmergencyHold::Skip(s));
    let found = match &facts.reading {
        RigReading::Answered(setting) => setting,
        RigReading::NotAnswering => return skip(EmergencySkip::RadioNotAnswering),
    };
    if facts.radio == RadioShare::Shared {
        match facts.recorded {
            None => {
                return skip(EmergencySkip::NoRecordedSetting {
                    found: found.clone(),
                })
            }
            Some(recorded) if recorded != found => {
                return skip(EmergencySkip::CrewChangedSetting {
                    recorded: recorded.clone(),
                    found: found.clone(),
                })
            }
            Some(_) => {}
        }
        match facts.voice {
            VoiceMonitor::NoReading => return skip(EmergencySkip::NoVoiceReading),
            VoiceMonitor::Quiet => {}
            VoiceMonitor::HeardAt(at) => {
                // Activity stamped in the future (clock step) counts as now.
                let ago = facts.now_unix.saturating_sub(at).max(0) as u64;
                if Duration::from_secs(ago) < policy.voice_lookback {
                    return skip(EmergencySkip::RecentVoiceActivity { seconds_ago: ago });
                }
            }
        }
        if facts.busy_indication == Some(true) {
            return skip(EmergencySkip::ChannelBusy);
        }
    }
    if facts.mercury_channel_busy != Some(false) && facts.listened < policy.listen_bound {
        return Err(EmergencyHold::Listen {
            left: policy.listen_bound - facts.listened,
        });
    }
    Ok(found.clone())
}

/// The Station's radio claim (station #688), as [`claim_for_emergency`]
/// sees it: the daemon's claim, or a test double.
pub trait RadioClaim {
    /// Set the claim: a running OCP session ends `Preempted`, and no call
    /// or answer starts while it is held.
    fn set(&mut self);
}

/// One Emergency pass that may key. Only [`claim_for_emergency`] makes one,
/// after the checks passed and the claim was set, so a pass cannot start
/// any other way. The caller tunes the rig to `data_channel`, sends
/// (`CQFRAME`, then the FEC pass), releases the claim, and does what the
/// pass's [`Release`] says to the rig.
///
/// On a shared radio it is a [`BorrowSession`]: the crew's setting at the
/// check is what rule 5 restores, and a setting other than `data_channel`
/// during the pass is the crew's (rule 2), so it is left to them. On a
/// radio of the Station's own no setting is the crew's, so only a rig that
/// stops answering ends the pass early.
#[derive(Debug)]
pub struct EmergencyPass {
    radio: RadioShare,
    session: BorrowSession,
}

impl EmergencyPass {
    /// Check a reading taken during the pass. `Ended` ends it: the next
    /// pass goes through [`claim_for_emergency`] again.
    pub fn check(&self, reading: &RigReading) -> Step {
        match (self.radio, reading) {
            (RadioShare::Own, RigReading::Answered(_)) => Step::Continue,
            _ => self.session.check(reading),
        }
    }

    /// The pass was sent: restore the setting found at the check (rule 5).
    pub fn finish(self) -> Release {
        self.session.finish()
    }

    /// The caller's own error ends the pass; still restore (rule 5).
    pub fn fail(self) -> (Abort, Release) {
        self.session.fail()
    }
}

/// The fixed order of ADR-030 decision 15 (station #841):
/// [`before_emergency`], then set the radio claim, then send on
/// `data_channel`. The claim is set only when the checks pass, and then
/// once.
pub fn claim_for_emergency(
    policy: &EmergencyPolicy,
    facts: &BeforeEmergency<'_>,
    data_channel: &RigSetting,
    claim: &mut impl RadioClaim,
) -> Result<EmergencyPass, EmergencyHold> {
    let restore_to = before_emergency(policy, facts)?;
    claim.set();
    Ok(EmergencyPass {
        radio: facts.radio,
        session: BorrowSession::start(restore_to, data_channel.clone()),
    })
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

    // Station #841: the Emergency check before the radio claim.

    fn emergency_policy() -> EmergencyPolicy {
        EmergencyPolicy {
            voice_lookback: Duration::from_secs(600),
            listen_bound: EMERGENCY_LISTEN_BOUND,
        }
    }

    fn emergency(recorded: Option<&RigSetting>) -> BeforeEmergency<'_> {
        BeforeEmergency {
            now_unix: 10 * DAY + 3_600,
            radio: RadioShare::Shared,
            reading: RigReading::Answered(crew()),
            recorded,
            voice: VoiceMonitor::Quiet,
            busy_indication: Some(false),
            mercury_channel_busy: Some(false),
            listened: Duration::ZERO,
        }
    }

    fn check(f: &BeforeEmergency<'_>) -> Result<RigSetting, EmergencyHold> {
        before_emergency(&emergency_policy(), f)
    }

    fn skipped(s: EmergencySkip) -> Result<RigSetting, EmergencyHold> {
        Err(EmergencyHold::Skip(s))
    }

    #[test]
    fn a_clear_shared_radio_sends_on_its_setting() {
        assert_eq!(check(&emergency(Some(&crew()))), Ok(crew()));
    }

    /// Done-when 1: every skip reason, each with all else clear.
    #[test]
    fn every_emergency_skip_reason() {
        let recorded = crew();
        let mut f = emergency(Some(&recorded));
        f.reading = RigReading::NotAnswering;
        assert_eq!(check(&f), skipped(EmergencySkip::RadioNotAnswering));

        let f = emergency(None);
        assert_eq!(
            check(&f),
            skipped(EmergencySkip::NoRecordedSetting { found: crew() })
        );

        let mut f = emergency(Some(&recorded));
        f.reading = RigReading::Answered(data());
        assert_eq!(
            check(&f),
            skipped(EmergencySkip::CrewChangedSetting {
                recorded: crew(),
                found: data()
            })
        );

        let mut f = emergency(Some(&recorded));
        f.voice = VoiceMonitor::HeardAt(f.now_unix - 599);
        assert_eq!(
            check(&f),
            skipped(EmergencySkip::RecentVoiceActivity { seconds_ago: 599 })
        );
        f.voice = VoiceMonitor::HeardAt(f.now_unix - 600);
        assert_eq!(check(&f), Ok(crew()), "outside the look-back");
        f.voice = VoiceMonitor::HeardAt(f.now_unix + 30);
        assert_eq!(
            check(&f),
            skipped(EmergencySkip::RecentVoiceActivity { seconds_ago: 0 }),
            "activity in the future counts as now"
        );

        let mut f = emergency(Some(&recorded));
        f.busy_indication = Some(true);
        assert_eq!(check(&f), skipped(EmergencySkip::ChannelBusy));
        f.busy_indication = None;
        assert_eq!(check(&f), Ok(crew()), "no busy indication is not busy");
    }

    /// Done-when 3: on R1 or R2 with no voice reading, nothing keys, even
    /// past the listen bound with a clear data channel.
    #[test]
    fn no_voice_reading_on_a_shared_radio_keys_nothing() {
        let recorded = crew();
        let mut f = emergency(Some(&recorded));
        f.voice = VoiceMonitor::NoReading;
        f.listened = Duration::from_secs(3_600);
        assert_eq!(check(&f), skipped(EmergencySkip::NoVoiceReading));
        let mut claim = Claim::default();
        assert!(claim_for_emergency(&emergency_policy(), &f, &em(), &mut claim).is_err());
        assert_eq!(claim.sets, 0);
    }

    /// R3 and R4 carry no crew voice: the voice rules pass there, and a rig
    /// that does not answer still skips (rule 6).
    #[test]
    fn an_own_radio_passes_the_voice_rules() {
        let mut f = emergency(None);
        f.radio = RadioShare::Own;
        f.voice = VoiceMonitor::NoReading;
        f.busy_indication = Some(true);
        f.reading = RigReading::Answered(data());
        assert_eq!(check(&f), Ok(data()));
        f.voice = VoiceMonitor::HeardAt(f.now_unix);
        assert_eq!(check(&f), Ok(data()));
        f.reading = RigReading::NotAnswering;
        assert_eq!(check(&f), skipped(EmergencySkip::RadioNotAnswering));
    }

    /// Done-when 2: a quiet-calendar entry that keeps a borrowed window
    /// off the air does not hold an Emergency at the same time.
    #[test]
    fn the_quiet_calendar_does_not_block_an_emergency() {
        let recorded = crew();
        let f = emergency(Some(&recorded));
        let mut calendar = QuietCalendar::new();
        calendar.add_daily(0, 24 * 60).unwrap();
        let mut w = facts(Some(&recorded));
        w.now_unix = f.now_unix;
        w.window = window(f.now_unix, 10);
        assert_eq!(
            before_window(&policy(), &w, &calendar),
            Decision::Skip(Skip::QuietCalendar)
        );
        assert_eq!(check(&f), Ok(crew()));
    }

    /// Rule 4: a busy or unknown data channel holds the pass for the rest
    /// of the bound; at the bound it goes.
    #[test]
    fn listen_before_transmit_is_bounded() {
        let recorded = crew();
        for busy in [Some(true), None] {
            let mut f = emergency(Some(&recorded));
            f.mercury_channel_busy = busy;
            assert_eq!(
                check(&f),
                Err(EmergencyHold::Listen {
                    left: EMERGENCY_LISTEN_BOUND
                })
            );
            f.listened = Duration::from_secs(4);
            assert_eq!(
                check(&f),
                Err(EmergencyHold::Listen {
                    left: Duration::from_secs(6)
                })
            );
            f.listened = EMERGENCY_LISTEN_BOUND;
            assert_eq!(check(&f), Ok(crew()), "{busy:?}");
        }
        // The voice rules are not bounded: past the bound a voice user
        // still holds the pass.
        let mut f = emergency(Some(&recorded));
        f.listened = Duration::from_secs(3_600);
        f.busy_indication = Some(true);
        assert_eq!(check(&f), skipped(EmergencySkip::ChannelBusy));
    }

    /// A test double for the radio claim: counts the sets.
    #[derive(Default)]
    struct Claim {
        sets: u32,
    }

    impl RadioClaim for Claim {
        fn set(&mut self) {
            self.sets += 1;
        }
    }

    /// Done-when 4: the claim is never set before the check passes, and is
    /// set once when it does.
    #[test]
    fn the_claim_is_set_only_after_the_check_passes() {
        let recorded = crew();
        let held: Vec<BeforeEmergency<'_>> = vec![
            BeforeEmergency {
                reading: RigReading::NotAnswering,
                ..emergency(Some(&recorded))
            },
            emergency(None),
            BeforeEmergency {
                reading: RigReading::Answered(data()),
                ..emergency(Some(&recorded))
            },
            BeforeEmergency {
                voice: VoiceMonitor::NoReading,
                ..emergency(Some(&recorded))
            },
            BeforeEmergency {
                voice: VoiceMonitor::HeardAt(10 * DAY + 3_600),
                ..emergency(Some(&recorded))
            },
            BeforeEmergency {
                busy_indication: Some(true),
                ..emergency(Some(&recorded))
            },
            BeforeEmergency {
                mercury_channel_busy: None,
                ..emergency(Some(&recorded))
            },
        ];
        for f in &held {
            let mut claim = Claim::default();
            let got = claim_for_emergency(&emergency_policy(), f, &em(), &mut claim);
            assert_eq!(got.unwrap_err(), check(f).unwrap_err());
            assert_eq!(claim.sets, 0, "{f:?}");
        }
        let mut claim = Claim::default();
        let pass = claim_for_emergency(
            &emergency_policy(),
            &emergency(Some(&recorded)),
            &em(),
            &mut claim,
        );
        assert!(pass.is_ok());
        assert_eq!(claim.sets, 1);
    }

    /// The channel an Emergency pass goes out on in these tests.
    fn em() -> RigSetting {
        rig(4_125_000, "USB")
    }

    /// Adama on #864: on a shared radio the pass tunes to the data channel
    /// and, sent or failed, restores the crew's setting found at the check
    /// (rule 5). The Station's own retune is not an override.
    #[test]
    fn a_pass_on_a_shared_radio_restores_the_crew_setting() {
        let recorded = crew();
        let f = emergency(Some(&recorded));
        let mut claim = Claim::default();
        let pass = claim_for_emergency(&emergency_policy(), &f, &em(), &mut claim).unwrap();
        assert_eq!(pass.check(&RigReading::Answered(em())), Step::Continue);
        assert_eq!(pass.finish(), Release::RestoreTo(crew()));
        let pass = claim_for_emergency(&emergency_policy(), &f, &em(), &mut claim).unwrap();
        assert_eq!(pass.fail(), (Abort::Error, Release::RestoreTo(crew())));
        let pass = claim_for_emergency(&emergency_policy(), &f, &em(), &mut claim).unwrap();
        assert_eq!(
            pass.check(&RigReading::NotAnswering),
            Step::Ended(Abort::RadioNotAnswering, Release::RestoreTo(crew()))
        );
    }

    /// A crew retune mid-pass aborts it and leaves the rig to the crew
    /// (rule 2); the next pass runs the check again and does not key while
    /// the crew has the radio.
    #[test]
    fn a_crew_retune_mid_pass_aborts_and_the_next_pass_checks_again() {
        let recorded = crew();
        let mut claim = Claim::default();
        let pass = claim_for_emergency(
            &emergency_policy(),
            &emergency(Some(&recorded)),
            &em(),
            &mut claim,
        )
        .unwrap();
        assert_eq!(
            pass.check(&RigReading::Answered(data())),
            Step::Ended(
                Abort::CrewOverride { found: data() },
                Release::LeaveForCrew {
                    crew_setting: data()
                }
            )
        );
        drop(pass);
        let next = BeforeEmergency {
            reading: RigReading::Answered(data()),
            ..emergency(Some(&recorded))
        };
        assert!(claim_for_emergency(&emergency_policy(), &next, &em(), &mut claim).is_err());
        assert_eq!(claim.sets, 1, "the next pass did not set the claim again");

        // On a radio of the Station's own, no setting is the crew's: only
        // a rig that stops answering ends the pass, and it restores.
        let own = BeforeEmergency {
            radio: RadioShare::Own,
            ..emergency(Some(&recorded))
        };
        let pass = claim_for_emergency(&emergency_policy(), &own, &em(), &mut claim).unwrap();
        assert_eq!(pass.check(&RigReading::Answered(data())), Step::Continue);
        assert_eq!(
            pass.check(&RigReading::NotAnswering),
            Step::Ended(Abort::RadioNotAnswering, Release::RestoreTo(crew()))
        );
        assert_eq!(pass.finish(), Release::RestoreTo(crew()));
    }
}
