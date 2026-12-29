# Reaching many Stations over Mercury (station #765, OCP Q92)

**SIMULATOR ONLY.** Every number here comes from the S0 simulator (`s0sim.py`, Watterson channel) with Mercury at the pin `2433fa0d`. Nothing here is on-air evidence. Runs that fell behind real time (`late_blocks > 0`) are discarded under SIM-5 and not counted. The code findings cite Mercury's source at the pin, not only its docs.

Signal levels (S0 profiles): `good` 15 dB, `moderate` 8 dB, `poor` 3 dB, `tier01` 0 dB on a CCIR-poor fading channel.

## How it was run

`one2many_sweep.py METHOD PROFILE SEED SLOT` starts four Mercury stations on one simulated channel. Every pair is a link. A sends, and the other three listen:

| Station | State |
|---|---|
| B | `LISTEN ON` (waiting for calls) |
| C | `LISTEN OFF` (not taking calls) |
| D | `LISTEN ON` and `MONITOR ON` |
| E, F (with `--busy` only) | in a session with each other, E sending about 24 kB |

The methods:

| Method | What A sends |
|---|---|
| `cq` | `CQFRAME STA 2300`: a call-sign announcement on DATAC16 |
| `bcast` | one KISS message (cmd `0x02`) at the listen mode, DATAC3: 123 usable bytes |
| `station8` | a station message (KISS `0x03`, type `0x07`) on DATAC16 (`BEACONMODE 8`): 13 usable bytes |
| `station11` | a station message on MFSK (`BEACONMODE 11`): 97 usable bytes |
| `emerg` | a 2 KiB Emergency message as 17 KISS messages |
| `fec` | 2 KiB as OCP broadcast FEC (#372): K = 20 shards of T = 104 bytes plus R = 10 repair shards, each one KISS message of 18 + 104 = 122 bytes. A listener rebuilds the message from any 20 distinct shards. The shards are counted, not decoded: the OCP encoder is not run. T is 104, not 105, because `ocp/src/fec.rs` takes only an even shard size, so an OCP FEC frame cannot fill the 123-byte message |
| `addr` | a short addressed session to each Station in turn: `CONNECT`, 100 bytes, `DISCONNECT`. With `--bytes 2048 --peers B` it is the Emergency message over one session |

The runs:

- **Main sweep:** 7 methods × 4 signal levels × seeds 1-4. Results are in `one2many-results-2026-12-23.jsonl`, discarded runs included. Each method and level kept 2 to 4 seeds.
- **Emergency over a session:** 4 levels × 3 kept seeds, in `one2many-emergency-session-2026-12-23.jsonl`. Each call records `delivered_s` (from `CONNECT` to the last byte at the receiver) and `s` (the whole call, to the end of a 4 s quiet wait after `DISCONNECTED`).
- **Busy channel:** 20 runs with `--busy`, in `one2many-busy-2026-12-23.jsonl`. Only 4 kept up with real time: six stations are too many for this 4-core machine.
- **MONITOR CPU:** 4 runs of `one2many_monitor_cpu.py`, 3 of them kept, in `one2many-monitor-cpu-2026-12-23.jsonl`.
- **Tables:** `one2many_summary.py FILE` prints the tables from the kept runs.

On a 4-core machine, two runs at once fell behind real time. One run at a time under `nice -n -15` kept up, as `../README.md` says.

## 1. Usable bytes, airtime and share received

The share is the kept seeds in which B (`LISTEN ON`) got the whole message. A's airtime is the simulator's own count.

| Method | Usable bytes | A airtime | good | moderate | poor | tier01 (0 dB) |
|---|---|---|---|---|---|---|
| `cq` | call sign (up to 15 characters) | 3.7 s | 4/4 | 4/4 | 4/4 | 4/4 |
| `station8` (DATAC16) | 13 | 3.7 s | 4/4 | 4/4 | 4/4 | 4/4 |
| `station11` (MFSK) | 97 | 13.5 s | 4/4 | 4/4 | 4/4 | 4/4 |
| `bcast` (DATAC3) | 123 | 3.8 s | 4/4 | 4/4 | 4/4 | 3/4 |
| `emerg`, 17 messages | 2048 | 64.9 s | 4/4 | 2/2 | 2/3 (94-100 % of frames) | 0/4 (71-88 % of frames) |
| `fec`, 20 + 10 shards | 2080 | 114.6 s | 3/3 | 3/3 | 4/4 (93-97 % of shards) | 4/4 (77-93 % of shards, 20 needed of 30) |
| `addr`, 100 bytes to each | 100 per Station | 14.7 / 16.3 / 20.2 / 23.7 s per Station (mean) | 3/3 | 4/4 | 4/4 | 3/3 |

Per listener (B, C and D) the full tables are in the summary output. D (`MONITOR ON`) got the same as B, except that it rebuilt the 17-message Emergency more often at `poor` (3/3).

## 2. Which listeners hear it

| Method | `LISTEN ON` (B) | `LISTEN OFF` (C) | In a session (E, F) | Transmitting |
|---|---|---|---|---|
| `cq` | yes | yes (16/16) | no, by the code (see below) | no |
| `station8` (DATAC16) | yes | yes (15/16) | no, by the code | no |
| `station11` (MFSK) | yes | **no (0/16)** | no, by the code | no |
| `bcast`, `emerg`, `fec` (listen mode) | yes | yes | no: E and F got nothing in the kept busy run | no |
| `addr` | answers | **never answers (0/14)**; each call costs A 20.9 s of airtime and about 65 s | busy: it cannot answer | no |

From the code:

- **`LISTEN OFF` and MFSK.** Mercury feeds its MFSK decoders only while it listens for calls (`modem.c` 3403-3420 and 3595-3602). A `LISTEN OFF` Station therefore misses station messages on MFSK and MFSK500. DATAC16 is the control decoder's mode and is always decoded. The listen-mode payload decoder runs whatever the `LISTEN` state.
- **Frame size.** A broadcast frame whose size is not the receiver's listen-mode frame is dropped (`modem.c` 2461). All Stations must share one listen mode, DATAC3 by default.
- **In a session.** Every in-session frame carries the session's CRC seed, and the decoders apply it, so a plain-CRC frame (broadcast, CQ, station message) fails CRC and is dropped. In one kept busy run, E (sending in the session) still reported the CQ. I could not explain that from the code, so treat "a Station in a session misses it" as likely but not proven.
- **Transmitting.** Mercury is half duplex: a Station that is keyed hears nothing.

## 3. Does Mercury wait for a clear channel?

From the code at the pin:

| Frame | Waits? | For how long | Then |
|---|---|---|---|
| `CQFRAME` | no | queued at once (`arq.c` 1089-1114) | sent |
| KISS broadcast (`0x00`-`0x02`) | no channel check | waits only behind queued ARQ frames and a waiting station message | sent |
| Station message (`0x07`) | yes: until no session or carousel is up, then while a decoder is on an arriving frame (`arq_channel_heard`), or while the busy detector says busy when it is on | at most `ARQ_CHANNEL_DEFER_MS` 500 × `ARQ_CHANNEL_DEFER_MAX` 20, about 10 s (`modem.c` 3191-3215) | sent anyway, logged "the channel stayed busy" |
| Addressed `CALL` | yes, while a decoder holds sync on an arriving frame (not the energy detector) | at most one floor frame plus 5 s of decode, about 19 s at BW2300 (`arq_fsm.c` `call_must_wait`) | keyed anyway; the CALL retries on its own schedule |

The busy detector (`BUSYDETECT`) is off by default. The decoder check cannot hear a Station whose signal is too weak to sync on (the hidden-transmitter case, `arq_fsm.c` 660-680).

In the kept busy runs, A's CQ and KISS broadcast went out while E was sending. B missed the CQ at `good` and missed the broadcast at `moderate` (1 kept run each).

## 4. An Emergency message of up to 2 KiB

| How | good | moderate | poor | tier01 (0 dB) |
|---|---|---|---|---|
| One session to one Station (`addr --bytes 2048`), from `CONNECT` to the last byte received | 27-40 s | 34-70 s | 121-162 s | 148-173 s |
| The same, whole call including the disconnect (channel time) and A's airtime | 40-53 s (A 18-24 s) | 49-83 s (25-48 s) | 140-176 s (83-90 s) | 175-188 s (105-111 s) |
| 17 KISS messages, one-to-many | 65 s; all got it | 65 s; all got it | 65 s; 2 of 3 seeds | 65 s; never whole (71-88 % of frames) |
| OCP FEC, 20 + 10 shards of 104 bytes, one-to-many | 115 s; rebuilt | 115 s; rebuilt | 115 s; rebuilt | 115 s; rebuilt at every listener (4/4) |

The session gives a receipt and adapts its speed, but it reaches one Station. The plain broadcast is lost on a fading 0 dB channel. FEC costs 1.76 times the airtime of the plain broadcast and was the only one-to-many method that delivered 2 KiB at 0 dB. All three get through only on a channel with nobody else transmitting: in the busy runs no listener got the whole 17-message Emergency, but none of those runs kept up with real time, so they are not counted.

## 5. MONITOR: what a listener learns, and its CPU cost

From an overheard addressed call, a `MONITOR ON` Station sees the `CALL`, `ACCEPT` and `DISCONNECT` frames, so it learns both call signs, the bandwidth and when the session starts and ends. It also sees CQ and broadcast frames. It does not see the session's data: in-session frames carry the session's CRC seed, which the monitor decoders do not apply (`docs/TNC.md`, MONITOR). In the sweep, D reported 30 `MONITOR` lines for 30 FEC shards.

CPU, as a share of one core of this machine (Intel Xeon at 2.1 GHz), over 60 s. The kept runs are `good` seed 1 and `moderate` seeds 2 and 3. `moderate` seed 1 fell behind real time and is left out (SIM-5):

| | idle channel | a broadcast every 5 s |
|---|---|---|
| `LISTEN ON`, `MONITOR OFF` (B) | 9.5-10.6 % | 15.7-20.0 % |
| `LISTEN OFF` (C) | 8.8-9.7 % | 7.2-7.8 % |
| `LISTEN ON`, `MONITOR ON` (D) | 32.7-35.6 % | 37.7-40.0 % |

So `MONITOR ON` costs about 23 to 25 % of this x86 core, about 3.4 times `MONITOR OFF`. Mercury's own docs measured 12 % rising to 51-56 % of an x86 core, and call that 1.3-1.5 Raspberry Pi 4 cores. **A CM5 was not measured.** Its Cortex-A76 cores are roughly 2-3 times as fast as a Pi 4 core (published benchmarks, not measured here), so by the docs' ratio `MONITOR ON` would take about half to three quarters of one CM5 core. That estimate needs a measurement on a CM5 before anyone relies on it.

## 6. Sender's call sign and a signature

- **`CQFRAME`** carries the call sign (up to 15 characters) and the bandwidth, and nothing else. There is no room for a signature.
- **KISS broadcast** frames carry no call sign: Mercury adds only 3 bytes of framing. The sender must put its call sign in the payload.
- **Station message:** Mercury reads only the type byte. The layout is the host's. DATAC16 has 13 usable bytes, so a call sign fits but a signature does not. MFSK has 97 usable bytes, so a call sign and a 64-byte Ed25519 signature fit with about 23 bytes to spare.
- **Signatures:** Mercury signs nothing on broadcast, and OCP FEC shards have no authentication (AUTH-7). Mercury's broadcast encryption (`bcast_aead`, XChaCha20-Poly1305, 41 bytes per object) is encryption with a group key, not a signature, and it is not for amateur use.

Airtime cost of an Ed25519 signature (64 bytes) plus a call sign:

| Carrier | Cost |
|---|---|
| One 123-byte broadcast message | 64 of 123 bytes, so half the frame |
| A signed 2 KiB object as 17 messages | one more message: +3.8 s, +6 % |
| A signed 2 KiB object as FEC (K = 20, T = 104) | one more shard (K = 21): +3.8 s, +3 % |
| A station message on MFSK | fits in the one 13.5 s frame |

Signing one object, rather than each frame, is the cheap way.

## 7. One row per method, and recommendations

| Method | Usable bytes | A airtime | Delivered at 0 dB | `LISTEN OFF` hears | Waits for a clear channel | Carries the call sign | Legal (Anders) |
|---|---|---|---|---|---|---|---|
| `CQFRAME` | call sign | 3.7 s | 4/4 | yes | no | yes | |
| Station message, DATAC16 | 13 | 3.7 s | 4/4 | yes | up to about 10 s | in the payload only | |
| Station message, MFSK | 97 | 13.5 s | 4/4 | **no** | up to about 10 s | in the payload only | |
| KISS broadcast, DATAC3 | 123 per message | 3.8 s per message | 3/4 | yes | no | in the payload only | |
| OCP broadcast FEC (#372) | 2080 for 30 shards | 114.6 s | 4/4 rebuilt | yes | no | in the payload only | |
| Addressed call to each Station | 100 per call | 14.7-23.7 s per Station, plus the answers | 3/3 | **never answers** | yes, about 19 s at most | yes | |

Recommendations (simulator evidence only):

- **Discovery:** `CQFRAME`. It is the shortest frame, every Station not in a session decodes it whatever its `LISTEN` state, and it carries the call sign. Add a DATAC16 station message if 13 bytes of status are needed.
- **Grid status:** a short signed status as one KISS broadcast message, or as a station message on MFSK if only listening Stations need it. A status longer than one frame goes as OCP FEC. Send it at announced times, because neither KISS broadcast nor `CQFRAME` waits for a clear channel.
- **Emergency:** an addressed session to a Station known to be in range when there is one, because only a session gives a receipt. One-to-many, use OCP FEC, not plain messages. FEC was the only broadcast that got 2 KiB through at 0 dB. Precede it with a `CQFRAME` and repeat it while no receipt arrives.

## 8. OCP broadcast send from the Station binary (station #840)

The `fec` rows above counted shards; the OCP encoder was not run. #840 sends the real thing: `oceanmail-ocp broadcast-send` (lab mode only, `OCEANMAIL_LAB_MODE=1`) sets `MYCALL`, then per pass one `CQFRAME STA 2300` on the control port and the item's OCP FEC frames (ocp-draft §10.3) as KISS `0x00` frames on the broadcast port. The first pass sends the K originals, then `--repairs` repair frames. Each later pass sends repair indices that no earlier pass used, below the repair window W (§10.5), and wraps to repair index 0 once all W have gone. Each listener runs `oceanmail-ocp broadcast-listen` on its Mercury's broadcast port and writes the item it rebuilds, checked against its fingerprint.

```sh
sudo -E python3 lab/s0-sim/grid/arm_broadcast.py --ocp-bin target/release/oceanmail-ocp \
    --profile tier01 --seed 1 --out results/broadcast-tier01-s1.json
python3 lab/s0-sim/grid/arm_broadcast.py --table results
```

`arm_broadcast.py` uses the stations of section 1: A sends; B (`LISTEN ON`), C (`LISTEN OFF`) and D (`LISTEN ON`, `MONITOR ON`) listen. The item is 2 KiB (2048 random bytes, seeded), T = 104, so K = 20 and W = 992. When the channel is quiet and a listener lacks the item, A sends the next pass (`--start-pass`), up to `--max-passes`. A listener's `heard_cq` says whether its Mercury reported A's `CQFRAME`. Measured 2026-12-29, Mercury v1.9.27 (`2433fa0d`), one run at a time under `nice -n -15`. Rows, discarded runs included: `broadcast-840-2026-12-29.jsonl`. **SIMULATOR results only, never on-air evidence:**

20 originals and 10 repairs in the first pass (`--repairs 10`):

| Level (SIMULATOR) | Runs | Listeners that rebuilt it | After pass 1 / 2 / 3+ | CQFRAME heard | A's airtime, s: min / max |
|---|---|---|---|---|---|
| good | 3 | 9 of 9 | 9 / 0 / 0 | 9 of 9 | 118 / 118 |
| moderate | 3 | 9 of 9 | 9 / 0 / 0 | 9 of 9 | 118 / 118 |
| poor | 3 | 9 of 9 | 9 / 0 / 0 | 9 of 9 | 118 / 118 |
| tier01 | 3 | 9 of 9 | 9 / 0 / 0 | 9 of 9 | 118 / 118 |

To make the later passes do the work, tier01 again with 2 repairs a pass (`--repairs 2 --max-passes 6`):

| Level (SIMULATOR) | Runs | Listeners that rebuilt it | After pass 1 / 2 / 3+ | CQFRAME heard | A's airtime, s: min / max |
|---|---|---|---|---|---|
| tier01 | 3 | 7 of 9 | 3 / 1 / 3 | 9 of 9 | 110 / 144 |

What the runs show:
- **Every listener rebuilt the 2 KiB item in one pass at every level**, with 30 frames and 118 s of A's airtime, as the counted `fec` row in section 4 predicted (115 s). Each listener had it 84 to 118 s after the pass began, after 20 to 30 of its frames.
- **Later passes carry new indices that complete a listener.** With 2 repairs a pass at tier01, four listeners finished only after pass 2 to 6: a repeated index would have been a duplicate and changed nothing (§10.4 rule 6). In one run (seed 3) B and C still lacked the item after 6 passes, 32 frames: at 0 dB a listener misses many frames, and 2 repairs a pass is far less than the 10 of the first table. The pass policy (how many repairs per pass) is the band's, and out of scope here (§10.5).
- **Every listener heard the `CQFRAME`**, C with `LISTEN OFF` included, so a pass names its sender first.
- **5 runs were discarded** (`late_blocks` > 0: poor seed 3 and tier01 seed 1 twice each, and tier01 2-repair seed 1 once) and run again. They are in the rows file, marked `discard`.

## Anders's questions

### 1. Addressed calls in turn against one broadcast

This is extrapolated from the measured time per Station, with every Station answering. Time is channel time, from connect to the end of the disconnect. The airtime figure is A's airtime only.

| Stations | good | moderate | poor | tier01 (0 dB) |
|---|---|---|---|---|
| 5 | 2.8 min (A 1.2 min) | 2.9 min (1.4) | 3.9 min (1.7) | 4.7 min (2.0) |
| 10 | 5.6 min (2.4) | 5.7 min (2.7) | 7.9 min (3.4) | 9.3 min (3.9) |
| 20 | 11.2 min (4.9) | 11.5 min (5.4) | 15.8 min (6.7) | 18.6 min (7.9) |
| 40 | 22.4 min (9.8) | 22.9 min (10.9) | 31.5 min (13.4) | 37.3 min (15.8) |
| One broadcast, any number | 3.8 s, 4/4 | 3.8 s, 4/4 | 3.8 s, 4/4 | 3.8 s, 3/4 |

- **Delivery:** every answering Station got its 100 bytes (28 of 28 kept calls to B and D). Each Station that does not answer (`LISTEN OFF`, out of range, or busy) adds about 65 s and 21 s of A's airtime before the caller gives up.
- **A larger grid status** makes the gap wider: 2 KiB over a session took 40-188 s per Station (section 4).
- **The broadcast's limits:** one broadcast reaches only the Stations that are not in a session and not transmitting at that moment, and it gives no receipt.

### 2. Learning who is in range from the gateway's check-in list

Partly. A check-in list tells a boat who reached the gateway, not who the boat itself can hear. In the simulator, every Station in a 4-station grid heard every other one, so this run cannot measure the difference. Nothing in the station code builds a check-in list yet (`docs/STATION_ARCHITECTURE.md` calls single-radio check-in work to be validated).

A boat can learn whom it hears without calling blind. Every Station decodes `CQFRAME` and the DATAC16 station message even with `LISTEN OFF`. A boat that has heard a Station's CQ or station message knows that Station reaches it, and the decoder's SNR report says how well. A safe rule is to call only Stations that are both on the gateway's list and heard directly in the last N hours.

### 3. Holding an Emergency forward until a person at the helm confirms it

Technically yes. A confirmation gate before the first forward does not change the cancel rule.

In `relay5.py` (`relay5-results-2026-12-23.jsonl`), rule B (hold, retry, cancel only on a receipt) delivered in 24 of 24 runs. Rule A (cancel on hearing another relay's forward) delivered in 3 of 6. A person's confirmation is a local step with no airtime. It only delays the first forward by however long the person takes. Receipts still cancel, because rule B cancels on the receipt whenever it arrives, before or after the confirmation.

Two costs:

- While the relay waits for the person, a receipt that comes via another relay must still cancel the held copy, so the hold must listen for receipts.
- An unattended relay adds nothing, so an Emergency that reaches only unattended relays waits. This was not simulated: `relay5.py` is not in this issue's files.

### 4. A useful Part 97 on-air test of `CQFRAME` and the station message

Technically, yes:

- **`CQFRAME`** is sent on the control mode, DATAC16 (187 Hz occupied, `docs/MODES.md`), whatever its bandwidth argument (`arq.c` 1109; a build with `ARQ_TX_MFSK_ONLY` sends it on the MFSK floor instead). It fits under 500 Hz both under operator control and in automatic operation.
- **The station message on DATAC16** (`BEACONMODE 8`, 187 Hz) fits under 500 Hz. On MFSK500 (`BEACONMODE 12`, 500 Hz) it is at the limit. On MFSK (`BEACONMODE 11`, 1000 Hz) it is over 500 Hz, so it is only for operator control or the 97.221(b) segments.
- **The KISS broadcast** at the default DATAC3 listen mode occupies 562 Hz, which is over 500 Hz. DATAC4 (250 Hz, 51 usable bytes) as every Station's listen mode would fit.
- **Encoding:** neither frame is encrypted. `[crypto]` is off by default and covers ARQ sessions only. The formats are published: `arq_protocol_build_cq` in Mercury's source, and the host's station-message layout. Whether a published binary format "obscures meaning" is for the legal column.

A useful test sends `CQFRAME` and a DATAC16 station message from one Station under operator control. Listeners at known distances log the decodes and SNR, which answers items 1 and 2 on air. The same frames in automatic operation stay under 500 Hz.

### 5. Mercury at 2300 Hz in the Alaska 2309 kHz channel as J2D at 150 W

Every Mercury mode is centred on 1500 Hz audio. At BW2300 the widest modes occupy 375-2562 Hz of audio (`docs/MODES.md`), so 2.2 kHz inside a 3 kHz SSB channel, as J2D (SSB, suppressed carrier, data).

Traffic 3 kHz away does not overlap the occupied band. How much a 150 W transmitter splatters into it depends on drive and linearity: OFDM has a high peak-to-average ratio, and ALC overdrive widens it. That is a transmitter measurement this simulator cannot make. Whether 2309 kHz is the carrier or the centre of the channel decides where the 375-2562 Hz lands, and that is for the legal column.

### 6. A 2 KiB Emergency message at 5167.5 kHz in a 3 kHz voice channel

In BW2300, which fits a 3 kHz voice channel as above, the times are from section 4:

| | good | moderate | poor | 0 dB fading |
|---|---|---|---|---|
| One session, from `CONNECT` to the last byte received | 27-40 s | 34-70 s | 121-162 s | 148-173 s |
| One-to-many as FEC | 115 s, rebuilt at every level | | | |

These are simulator figures at a fixed SNR. A real 150 W PEP path in Alaska has its own SNR and fading.

## What this does not answer

- Any on-air behaviour. Everything here is the simulator.
- CPU on a CM5 (section 5 scales x86 numbers).
- The busy channel, beyond 4 kept runs: six stations fell behind real time on this machine.
- More than four Stations: section "Anders 1" extrapolates.
- The legal column.
