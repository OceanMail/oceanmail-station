# Borrowing the shared SSB (ADR-012 section 4)

`src/radio_borrow.rs` holds the decision rules for radio profiles R1 and R2,
where the Station borrows the boat's one marine SSB for a window. ADR-012:
"Each must be enforced in software and tested." It is the decision half
only: it never opens the radio (that is `rigctld`, ADR-012 section 7), is not
called by the daemon yet, and is not RF permission. STATIC/UNIT evidence.

| ADR-012 rule | Where | What happens |
| --- | --- | --- |
| 1. Voice-busy check | `before_window` | Crew-channel activity within `BorrowPolicy::voice_lookback`, or the rig's busy/DCD indication, postpones the window. No busy indication available is not by itself a reason to skip. |
| 2. Crew override wins | `before_window`, `BorrowSession::check` | A rig not where the Station last recorded it skips the window. With nothing recorded yet, the first sighting is recorded and that window is skipped. A change during the window aborts and releases **without retuning** (`Release::LeaveForCrew`). |
| 3. Quiet calendar | `QuietCalendar` | Owner-entered daily (UTC, may run past midnight) and one-off times; a window that overlaps any of them is never borrowed. |
| 4. Listen before transmit | `BorrowSession::may_transmit` | Only when Mercury reports the data channel clear; "cannot say" is not clear. |
| 5. Restore | `BorrowSession::finish`, `fail`, `check` | Normal end, the caller's errors and a rig that stops answering all return `Release::RestoreTo` the recorded setting. The only exit without a restore is a crew override, where restoring would undo the crew's own choice. |
| 6. No power control | `before_window` | A rig that does not answer defers the window with `Skip::RadioNotAnswering` for the UI; there is no power-on action. |

Every `Skip` reason is meant for the owner's UI as well as the log.

Reading of rule 2 and rule 5 together: ADR-012 says to "abort safely,
release, and do not retune until the next window" on a crew change, and to
restore "at the end of every window, including after aborts and errors".
Restoring after a crew retune would retune the radio out from under the
crew, so the crew-override abort is the one exit that does not restore.

Open: the voice-activity threshold and look-back, the busy/DCD source per
rig, and how the Station records its baseline between windows are tuning
and integration work. Window timing is ADR-012 section 5, not this module.
