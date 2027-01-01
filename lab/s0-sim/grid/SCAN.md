# Scanning the data channels (#873)

**Simulator only, never on-air evidence.** S0 at Mercury's pinned build (2433fa0d), `GRID_SPEED` 0.4, 20 calls per case. Runs that fell behind real time (SIM-5) were run again at 0.3 and are left out of every table here; their rows stay in the results file with `late_blocks` above 0.

## Answer

**Use the fast scan: 1 s on each channel, stop on Mercury's `PENDING`, and send `LISTEN ON` only once the retune is over.** With that, an idle scanner on 5 channels heard 100 % of repeated `CQFRAME` callers within the limit on all four profiles and three seeds, and lost no scan time to false stops, also with voice on the channels.

Two limits still fail:
- **An addressed `CALL`** was heard within the limit in 70 to 90 % of cases with every fast scan tried, and 55 to 60 % with the slow scan. Mercury's `CALL` schedule has only 2 short DATAC16 frames (4 with `RETRIES 8`) before its long MFSK frames, which a scanner that arrives late never decodes.
- **A 1 s retune** put the same fast scan at 50 % (`good`) and 75 % (`poor`) within the limit.

| Limit (Commodore's starting values) | Fast 1 s `PENDING` with settle, 0.2 s retune | Result |
|---|---|---|
| CQ: 95 % heard within 60 s, `good` and `moderate`, 5 channels | 100 % on seeds 1 to 3; p95 24 to 34 s | **pass** |
| CQ: 90 % heard within 120 s, `poor` and `tier01`, 5 channels | 100 % on seeds 1 to 3; p95 24 to 54 s | **pass** |
| CALL: same limits | 85 % `good`, 75 % `poor` (with `RETRIES 8`: 70 % `good`, 90 % `poor`) | **fail** |
| False stops cost at most 10 % of scan time | 0 % on all four profiles, with voice spells | **pass** |
| CQ with a 1 s retune | 50 % `good`, 75 % `poor` | **fail** |

## Values to start with

| Setting | Value | Why |
|---|---|---|
| Dwell | 1 s per channel | 0.5 s gave more false stops without settle and no gain with it |
| Stop signal | `PENDING` (decoder locked) | `BUSY ON` was close (2 % false stops with settle); energy stops on voice |
| Settle | `LISTEN OFF`, retune, wait retune time + 0.1 s, `LISTEN ON` | Without it, the step from retune silence to noise locked a decoder about once per 40 to 50 hops |
| Hold after a stop | 12 s, or until `CANCELPENDING` | Two DATAC16 frames; long enough to decode a CQ or CALL that started the stop |
| Caller, CQ | `CQFRAME` every 10 s | 95 % of callers heard within 3 to 6 repeats (11 to 22 s of airtime) with 5 channels |
| Caller, CALL to a scanner | Mercury's default schedule; no setting found that passes | `RETRIES 8` helped on `poor` (75 to 90 %) and hurt on `good` (85 to 70 %). Leaving out the 500 Hz MFSK CALLs (`arq:call_mfsk500=false`) was not tested |

## What was run

`scansim.py` gives each simulated node a channel and feeds a retuning node silence for the retune time (`SCAN_RETUNE_FILL=noise` feeds its own noise instead). `scan.py` drives Mercury as a scanning host would. `scan_table.py` makes the tables below from the results file `scan-results-2026-12-31.jsonl`.

- Profiles `good`, `moderate`, `poor`, `tier01`; 5 channels everywhere, 3 channels for the slow scan (CQ, all four profiles) and the fast `PENDING` scan with settle (`good`, `poor`).
- Scans: on the channel (baseline); slow (5 s dwell, no stop); fast 0.5 s and 1 s with `BUSY ON` (`BUSYDETECT` and `BUSYRESEED` on), an energy step of 1, 3 and 6 dB over the noise floor, or `PENDING`.
- Retune 0.2 s everywhere, 1 s for the slow scan and the fast `PENDING` scan with settle.
- Seeds 1 to 3 for the recommended scan; seed 1 elsewhere.
- Idle runs: 600 s with no caller, with and without speech-like spells on the channels (`scansim.Voice`: pitch harmonics under moving formants, 4 Hz syllables and pauses).
- Busy channel: two Stations in repeated 4000-byte sessions on channel 0 for 600 s while the scanner scans.

## 1. Time to be heard (CQ, 5 channels, 0.2 s retune, seed 1)

Share of 20 callers heard within the limit; median and p95 seconds from the first key-up to the decoded call sign.

| Scan | good | moderate | poor | tier01 |
|---|---|---|---|---|
| on the channel | 100 % (3.5 / 3.5) | 100 % (3.5 / 3.5) | 100 % (3.5 / 3.5) | 100 % (3.5 / 3.5) |
| slow 5 s | 100 % (24 / 44) | 100 % (14 / 44) | 100 % (24 / 34) | 100 % (24 / 44) |
| fast 1 s `PENDING`, **settle** | 100 % (14 / 24) | 100 % (14 / 34) | 100 % (14 / 24) | 100 % (14 / 34) |
| fast 1 s `PENDING` | 75 % (14 / 114) | 85 % (14 / 104) | 90 % (14 / 124) | 90 % (44 / 134) |
| fast 0.5 s `PENDING`, settle | 100 % (14 / 44) | | | |
| fast 0.5 s `PENDING` | 55 % (44 / 134) | 55 % (44 / 194) | 75 % (34 / 184) | 70 % (44 / 184) |
| fast 1 s `BUSY ON`, settle | 100 % (14 / 24) | 100 % (14 / 24) | | |
| fast 1 s `BUSY ON` | 80 % (24 / 84) | 70 % (24 / 104) | 100 % (24 / 94) | 90 % (24 / 124) |
| fast 0.5 s `BUSY ON` | 50 % (44 / 144) | 55 % (54 / 184) | 75 % (34 / 184) | 75 %, 3 never heard |
| fast 0.5 s energy 3 dB, settle | 100 % (14 / 14) | | 100 % (14 / 24) | |
| fast 0.5 s energy 3 dB | 100 % (14 / 34) | 100 % (14 / 24) | 100 % (14 / 64) | 100 % (14 / 54) |
| fast 1 s energy 3 dB | 100 % (14 / 34) | | | |
| fast 0.5 s energy 1 dB | 100 % (14 / 24) | 100 % (14 / 34) | 100 % (24 / 44) | 100 % (14 / 54) |
| fast 1 s energy 1 dB | 90 % (14 / 64) | 95 % (14 / 54) | 100 % (24 / 64) | 100 % (24 / 64) |

The 1 dB energy step finds callers quickly because it stops almost everywhere (section 4).

**Seeds and channels, fast 1 s `PENDING` with settle:** seeds 2 and 3 were 100 % within the limit on all four profiles, p95 24 to 54 s. With 3 channels, p95 was 14 s on `good` and 24 s on `poor`. The slow scan with 3 channels: 100 % on all four profiles, p95 24 s (`good`, `moderate`, `poor`) and 44 s (`tier01`).

**1 s retune:** fast 1 s `PENDING` with settle fell to 50 % on `good` (median 54 s, p95 134 s) and 75 % on `poor` (p95 134 s). The slow scan stayed at 95 % (`good`) and 100 % (`poor`). A likely cause, not tested: a hop cycle of 5 × 2.1 s = 10.5 s is close to the 10 s CQ repeat, so the scanner keeps arriving on the caller's channel between frames. A caller that varies its CQ interval may avoid it; that is a follow-up, not a result.

## 1. Time to be heard (CALL)

Mercury's own `CALL` schedule unless `RETRIES 8` is named. A caller gives up after its schedule: 5 key-ups and 74 s of airtime by default.

Share heard within the limit, and in brackets how many of 20 were heard at all.

| Scan | good | moderate | poor | tier01 |
|---|---|---|---|---|
| on the channel | 100 % (20), median 3.5 s | 100 % (20) | 100 % (20) | 100 % (20) |
| slow 5 s | 60 % (12) | 55 % (11) | 60 % (12) | |
| fast 1 s `PENDING`, settle | 85 % (17) | | 75 % (15) | |
| fast 1 s `PENDING`, settle, `RETRIES 8` | 70 % (17) | | 90 % (18) | |
| fast 0.5 s energy 3 dB | 75 % (15) | | 85 % (17) | |

With `RETRIES 8` on `good`, 3 of the 17 callers were heard only after 60 s (at 71, 108 and 294 s), so it did worse than the default schedule there. Heard callers had a median of 15 s. Nearly every hit was on a DATAC16 `CALL`.

## 2. Repeats and airtime for 95 % success

CQ, fast 1 s `PENDING` with settle: 3 to 6 `CQFRAME`s (11 to 22 s of airtime) on all four profiles and seeds; with 3 channels 2 (7 s) on `good` and 3 (11 s) on `poor`. The slow scan needed 4 to 5 (15 to 18 s). On the channel: 1 (3.5 s).

`CALL`: no scan reached 95 %, so there is no figure.

## 3. Missed calls

Every CQ caller was heard in the end, apart from the fast 0.5 s `BUSY ON` scan (1 never stopped on `poor`, 3 on `tier01`).

| CALL misses (of 20) | never stopped | stopped, no decode |
|---|---|---|
| slow 5 s, `good` / `moderate` / `poor` | 2 / 3 / 4 | 6 / 6 / 4 |
| fast 1 s `PENDING` settle, `good` / `poor` | 3 / 5 | 0 / 0 |
| same with `RETRIES 8`, `good` / `poor` | 0 / 0 | 3 / 2 |
| fast 0.5 s energy 3 dB, `good` / `poor` | 0 / 0 | 5 / 3 |

"Stopped, no decode" is a scanner that arrived during an MFSK `CALL`: it gets `PENDING` at most and never decodes it.

## 4. False stops

Share of scan time lost in 600 s with no caller.

| Scan | good | moderate | poor | tier01 |
|---|---|---|---|---|
| on the channel, `PENDING` or `BUSY ON` | 0 % | 0 % | 0 % | 0 % |
| on the channel, energy 1 dB | 49 % | 60 % | 60 % | 50 % |
| on the channel, energy 3 dB or 6 dB | 0 % | | 0 % | |
| fast 1 s `PENDING`, **settle**, voice | 0 % | 0 % | 0 % | 0 % |
| same, 1 s retune, voice | 0 % | | | |
| fast 1 s `PENDING` | 41 % | 36 % | 30 % | 49 % |
| fast 0.5 s `PENDING` | 47 % | 44 % | 58 % | 49 % |
| fast 1 s `BUSY ON`, settle (also with voice) | 2 % | | | |
| fast 1 s `BUSY ON` | 43 % | 35 % | 35 % | 38 % |
| fast 0.5 s `BUSY ON` | 49 % | 54 % | 57 % | 43 % |
| fast 0.5 s energy 3 dB, settle, voice | 24 %, all on voice | | | |
| fast 0.5 s energy 3 dB, voice | 58 % | | 56 % | |
| fast 1 s energy 3 dB, voice | 50 % | | | |
| fast 1 s energy 1 dB | 71 % | 71 % | 72 % | 71 % |
| fast 0.5 s energy 1 dB | 83 % | 81 % | 81 % | 80 % |
| slow 5 s, settle | 0 % | | | |
| slow 5 s, voice | 8 % | 14 % | 8 % | 16 % |

Without the settle step, every `PENDING` and `BUSY ON` false stop came after a hop: with no hops they never fired. Feeding the scanner its own noise through the retune (`SCAN_RETUNE_FILL=noise`) removed them too (0 % for slow, fast 1 s `PENDING` and fast 0.5 s energy 3 dB, `good`). Voice spells never stopped a `PENDING` or `BUSY ON` scan.

The rows that lose time were run a second time after a fix to how `scan.py` counts the last hold of a run. Shares moved by up to 23 points between the two runs (the simulator's noise and fading differ from run to run), so read them as rough; each is still far above the 10 % limit, and the 0 % rows did not change.

## 5. Answering

Every `CALL` the scanner decoded was answered (`CONNECTED`) before the caller gave up, in every case, apart from one on the slow scan on `good` (12 heard, 11 answered).

## 6. A busy channel

Two Stations ran sessions on channel 0 for about 95 % of 600 s. Fast 1 s `PENDING` with settle:

| | good | poor |
|---|---|---|
| stops on the busy channel | 7 | 5 |
| time held there | 92 s (15 %) | 72 s (12 %) |
| longest hold | 17 s | 18 s |
| stops that learned a call sign | 1 | 0 |
| stops that heard any frame | 3 | 2 |
| false stops elsewhere | 0 | 1 |
| scanner key-ups | 0 | 0 |

The scanner learns that the channel is in use (`MONITOR` shows `ACCEPT`, `DISCONNECT` and other frame types), but it learns who is there only when it lands on a `CALL` at the start of a session, which carries the call signs. It moves on when the 12 s hold ends with no new `PENDING`, or after `CANCELPENDING`. It never transmitted.

The other scans, same 600 s:

| | stops on busy | held | call signs learned | false stops elsewhere |
|---|---|---|---|---|
| slow 5 s, `good` | 3 | 36 s | 1 | 3 |
| slow 5 s, `poor` | 6 | 107 s | 1 | 2 |
| fast 0.5 s energy 3 dB, `good` | 15 | 197 s | 1 | 15 |
| fast 0.5 s energy 3 dB, `poor` | 19 | 269 s | 1 | 18 |

The energy scan stops on the session again and again, and spends 33 % (`good`) to 45 % (`poor`) of its time there. These are the second runs of each busy-channel case; the first runs gave the same picture (fast `PENDING` with settle 10 % to 19 % of the time held, energy 30 % to 55 %).

## What the simulator can't show

- **What a real radio's retune sounds like.** The simulator gives silence (or noise). A real radio may give a click, an AGC swing or nothing; the settle step is meant for all three, but only a radio can show it.
- **The real retune time.** Not measured on any radio; 0.2 s passes, 1 s fails for the fast scan here.
- **Real band noise, QRM and voice.** The voice signal is synthetic speech-like audio in spells; real voice, CW, digital modes and impulse noise may trip `PENDING` or `BUSY ON` more often.
- **More than one caller, or callers and sessions on several channels at once.**
- **Watterson profiles only**, at one SNR per profile.

## Not run or left out

- Not run: slow `CALL` on `tier01`, slow `CALL` with 3 channels, and slow `CALL` with `RETRIES 8`. One such run takes more than 2 h of wall time at `GRID_SPEED` 0.4, longer than this host could keep a job running, and the slow scan already fails the `CALL` limit on three profiles.
- Seeds 2 and 3 only for the recommended scan.
- 5 runs fell behind real time at `GRID_SPEED` 0.4 (`late_blocks` 1 to 15) and were run again at 0.3 with none late. The late rows stay in the results file and are left out of every table.
