# Can Mercury carry the grid? (#764)

**SIMULATOR ONLY. Never on-air evidence.** S0 simulator, pinned Mercury `2433fa0d`, Watterson channel per link direction, collisions as summed audio. Profiles: `good` = CCIR good at 15 dB, `poor` = CCIR poor at 3 dB (the weak signal).

Results labelled **MODEL** come from `model.py`, not from Mercury. Everything else is a Mercury run in S0.

## Verdict per limit

| Limit | 5 | 10 | 20 | 40 | Verdict |
|---|---|---|---|---|---|
| A new Station knows 95 % of those in range within 10 min (active query) | pass | pass | pass | good: 84 % of runs; poor: 44 % of runs | **FAIL at 40** (MODEL) |
| 95 % of 40 answers heard within 10 min | pass | pass | pass | good: 86.5 % of runs; poor: 34.5 % of runs | **FAIL at 40** (MODEL) |
| Grid messages use ≤ 10 % of airtime at 40 | – | – | – | presence every 600 s: 24.7 %; every 1500 s: 9.9 % plus 4 to 5 % per join | **FAIL** when combined with the discovery limit |
| 99 % delivery with retries when Stations are hidden | (by hidden senders, not Stations; see AC 4) | | | | **FAIL at 3+ hidden senders** (MODEL, and 1 kept Mercury run) |

Hidden Stations, 3 retries: 2 hidden senders pass on Mercury in the 2 kept runs at good (100 % each). 3 hidden senders deliver 97.8 % in the 1 kept Mercury run (poor), which is 1 lost message of 45. In the MODEL, 5 hidden senders deliver 84 % (good) and 72 % (poor).

"% of runs" is the share of all model runs that met the limit, timed-out runs included. 200 seeds for answers, 50 for discovery and hidden. Mean and p95 times are only over the runs that finished, so the tables give how many those are.

**The short answer:** one-hop Mercury station messages carry a grid of 5 to 20 Stations within all four limits except hidden Stations. At 40 they miss the time limits, and the airtime limit and the discovery limit can't both be met. Hidden Stations break the 99 % limit from three senders up, even with 3 retries.

## How the grid was sent

Every grid message is a Mercury station message: KISS `0x03` on the broadcast port, frame header `0xE0`, mode DATAC16, 13 bytes of payload. Each takes about **3.7 s** on air in these runs. Every running Mercury decodes it. Mercury waits for a clear channel before sending, up to about 10 s, and then sends anyway. The wait stays on.

- **Presence:** `P` + id, every period ±10 %.
- **Query:** `Q` + round + 11-byte bitmap of the Stations already heard. Each Station that is missing from the bitmap answers once (`A` + id), in a random slot of 4.8 s within a window of N slots. The caller asks again after the window until it has all answers or 10 minutes pass.
- **Hidden:** senders that can't hear each other send `M` to one receiver, which answers each decoded message with a receipt `K`. With no receipt in 12 s, the sender retries after a random backoff of 0 to 3 slots.

Harness: `gridlab.py`. Tests: `answers.py`, `discovery.py`, `hidden.py`, `poll.py`. Model: `model.py`. Results: `results/`.

## AC 1. Discovery from nothing

A new Station joins after one presence period and either only listens (passive) or also sends a query (active).

| MODEL, share of runs meeting the limit | 5 | 10 | 20 | 40 |
|---|---|---|---|---|
| active, presence every 1500 s, good | 100 % | 100 % | 100 % | 84 % |
| active, presence every 1500 s, poor | 100 % | 100 % | 98 % | 44 % |
| passive, presence every 600 s, good | 90 % | 68 % | 56 % | 14 % |
| passive, presence every 600 s, poor | 42 % | 26 % | 18 % | 0 % |

Passive discovery fails even at 5 Stations. Every Station must beacon within 10 min, and some beacons are lost. A grid that meets this limit needs the query.

Mercury, 4 Stations plus the new one, presence every 120 s (short, so a run fits in S0), seed 1:

| Mode | Profile | Knew all 4 after | Queries | Grid airtime over the run | Late blocks |
|---|---|---|---|---|---|
| passive | good | 112 s | 0 | 12.7 % | 0 (rerun; the first run had 7) |
| passive | poor | 112 s | 0 | 12.7 % | 0 |
| active | good | 50 s | 2 | 28.2 % | 0 |
| active | poor | 40.5 s | 2 | 29.9 % | 0 |

Each passive run took one presence period, as expected. Each active run was done in 2 queries. This is one seed per row. More seeds are left for a follow-up, because each run takes about 15 min of wall time here.

## AC 2. Many answers

| | 2 | 4 | 5 | 10 | 20 | 40 |
|---|---|---|---|---|---|---|
| Mercury, good, all heard after (per seed) | 52.7, 12.2, 34.8 s | 44.2, 54.1 s | 63.5, 73.2, 73.1 s (6 Stations) | | | |
| Mercury, poor, all heard after (per seed) | 52.8, 12.5, 34.8 s | 44.2, 113.5, 53.8 s | 100.6, 73.3, 73.1 s (6 Stations) | | | |
| MODEL, good, mean / p95 time to hear all (runs that heard all) | 26 / 58 s (200 of 200) | 54 / 87 s (200) | 71 / 128 s (200) | 144 / 224 s (200) | 309 / 416 s (200) | 556 / 595 s (106 of 200); 86.5 % of all runs meet the limit |
| MODEL, poor, mean / p95 (runs that heard all) | 34 / 80 s (200) | 75 / 146 s (200) | 96 / 170 s (200) | 192 / 285 s (200) | 395 / 520 s (188 of 200) | 568 / 571 s (7 of 200); 34.5 % of all runs meet the limit |

Every Mercury run heard all answers, in 1 to 4 queries. All runs in this table have 0 late blocks (good 2 Stations seeds 2 and 3, and poor 4 Stations seed 1, are reruns). At 4 Stations the MODEL means (good 54 s, poor 75 s) are close to Mercury's (good 44 and 54 s; poor 44, 114 and 54 s).

Time grows linearly with N, because the answers queue for one channel at 3.7 s each plus slot spacing. At 40, the answers alone fill 148 s of air, and every lost answer costs another round.

**Collisions are real.** In one Mercury run, two answers keyed 30 ms apart. The clear-channel wait can't stop that, because neither Station had decoded the other yet. Both were lost at the caller. A third Station decoded one of them (capture), so whether a collision is lost depends on who listens.

## AC 3. Grid overhead

Presence alone takes N × 3.7 s per period on one shared channel (analytic):

| Period | 5 | 10 | 20 | 40 |
|---|---|---|---|---|
| 300 s | 6.2 % | 12.3 % | 24.7 % | 49.3 % |
| 600 s | 3.1 % | 6.2 % | 12.3 % | 24.7 % |
| 1500 s | 1.2 % | 2.5 % | 4.9 % | 9.9 % |
| 3600 s | 0.5 % | 1.0 % | 2.1 % | 4.1 % |

Each join with a query adds about N answers, plus queries and repeats. At 40 that is about **257 s** of air (MODEL mean, p95 292 s, good; about 70 frames over 3 rounds). Measured in the MODEL over the 35 min around one join at 40 Stations (presence every 1500 s), grid traffic took **22 %** of the air.

So at 40, presence needs a period of at least 1480 s to stay under 10 %. That period is too slow for passive discovery (AC 1), and the queries that make discovery fast push the total back over 10 % whenever a Station joins.

## AC 4. Hidden Stations

Mercury, 15 messages per sender per run, sent within 2 s of each other. Only runs with 0 late blocks are kept (SIM-5). "late" marks a run that fell behind real time; it is left out, and its rerun at a slower pace (`GRID_SPEED` 0.4) is still to come.

| Profile | Senders | Retries | Delivered with receipt, seed 1 | Seed 2 |
|---|---|---|---|---|
| good | 2 | 0 | 23.3 % | late |
| good | 2 | 3 | 100 % (rerun) | 100 % (rerun) |
| good | 3 | 0 | late | late |
| good | 3 | 3 | late | late |
| poor | 2 | 0 | late | late |
| poor | 2 | 3 | late | late |
| poor | 3 | 0 | 2.2 % | late |
| poor | 3 | 3 | **97.8 %** | not run |

The left-out runs, for the record (`results/mercury-hidden.jsonl`), gave the same picture: 100 % with 3 retries at 2 senders, 97.8 to 100 % at 3, and 0 to 23 % without retries.

MODEL, 20 messages per sender, 50 seeds, mean delivered (share of runs at ≥ 99 %):

| Retries | Profile | 2 | 3 | 5 | 10 |
|---|---|---|---|---|---|
| 0 | good | 25 % (0 %) | 12 % (0 %) | 7 % (0 %) | 3 % (0 %) |
| 3 | good | 99.3 % (80 %) | 97.7 % (36 %) | 83.6 % (0 %) | 40.0 % (0 %) |
| 5 | good | 100 % (100 %) | 99.9 % (94 %) | 97.4 % (30 %) | 60.3 % (0 %) |
| 0 | poor | 21 % (0 %) | 10 % (0 %) | 5 % (0 %) | 2 % (0 %) |
| 3 | poor | 96.6 % (34 %) | 91.0 % (0 %) | 71.8 % (0 %) | 33.1 % (0 %) |
| 5 | poor | 99.8 % (94 %) | 98.9 % (60 %) | 92.2 % (2 %) | 50.1 % (0 %) |

Without retries, hidden senders lose 77 to 100 % of their messages, because their frames overlap at the receiver. With 3 retries, 2 hidden senders meet the limit on Mercury. 3 senders miss it on Mercury and in the MODEL. More retries help only up to about 3 senders, and each retry costs another 3.7 s of air.

## AC 5. Addressed-only

Two Mercury Stations: p0 calls p1 (`CONNECT`), sends 13 bytes, p1 answers with 13 bytes, p0 disconnects. 4 polls per run, seeds 1 and 2, both profiles:

- **Each poll, good:** connected after 7.7 s every time, 42 to 45 s from `CONNECT` to `DISCONNECTED` including a 15 s hold, and **28 to 31 s of air**.
- **Each poll, poor:** connected after 7.7 to 7.8 s every time, 39 to 50 s, and **29 to 40 s of air**, because Mercury repeats frames. One poor run has 2 late blocks.
- All 16 polls connected.
- **A call to a Station that isn't there:** 215 s until Mercury gives up, with **74 s of air**.

Compared with broadcast:

| | Broadcast grid (MODEL, 40, good) | Addressed-only (Mercury cost × 40) |
|---|---|---|
| Learn about 40 Stations | 556 s mean; 86.5 % of runs in 10 min | about 40 × 29 s ≈ 19 min, if all are there |
| Air per sweep | about 257 s (MODEL mean, p95 292 s) | about 40 × 30 s ≈ 20 min |
| Cost of a Station that's gone | none | 215 s and 74 s of air each |
| Hidden Stations | collide, 97.8 % with 3 retries at 3 senders | the ARQ session handles it |

#781 (#765) measured addressed calls in turn independently: 34 to 56 s of channel time per Station, and about 65 s more for each Station with `LISTEN OFF`. That agrees with these runs.

Addressed-only fails limits 1 to 3 at 40 by a wide margin. It can't find a Station it doesn't already know. Its one strength is hidden Stations, because a session holds the channel.

## What the simulator can't show

- **One channel, one hop.** Every Station shares one frequency and either hears another or doesn't. There is no band choice, no propagation that changes over the day, no partial hearing, no multi-hop and no relay.
- **Other users of the channel.** The simulator has no other traffic, no QRM and no non-Mercury stations. Real overhead and collisions will be higher.
- **Real radios.** No PTT delay, no AGC, no radio turnaround, no frequency error.
- **Size.** Mercury ran with up to 5 Stations on this 4-core host, paced slower than real time (`GRID_SPEED` 0.5, reruns 0.4). 10, 20 and 40 Stations are MODEL only. The model is fitted to Mercury in three places: frame time 3.7 s, decode probability (good 1.0, poor 0.9) and capture (0.23 when two frames overlap, fitted to the 2-sender hidden runs). At poor it is more optimistic than Mercury without retries (3 senders: MODEL 10 %, Mercury 0 to 2 %) and less optimistic with them (2 senders: MODEL 96.6 %, Mercury 100 %). Each Station's frames are sent one after another, and a receiver decides on a frame only at its end, once every frame overlapping it is placed (in every test, sends, timeouts, carrier sense and reception run on one clock, and a Station senses the channel when it would key).
- **Late blocks.** SIM-5 discards a run with late blocks, and so does every table here. The first runs that fell behind are in `results/mercury-*.jsonl` with their counts. Their reruns at a slower pace are in `results/mercury-*-rerun.jsonl`. The capture value was fitted to the 2-sender runs before any were left out. The one kept 2-sender run without retries (good, 23.3 %) is close to the MODEL's 25 %.
- **Small samples.** 15 messages per sender per Mercury run, 2 seeds. One lost message is 2.2 % at 3 senders.

## Reproduce

```sh
bash lab/s0-sim/setup.sh /root/s0-upstream    # then export what it prints
export GRID_OUT=/tmp/grid GRID_SPEED=0.5
python3 lab/s0-sim/grid/answers.py good 4 1 1
python3 lab/s0-sim/grid/discovery.py good 4 1 2 active 120 420
python3 lab/s0-sim/grid/hidden.py poor 3 1 3 15 3
python3 lab/s0-sim/grid/poll.py good 1 4 4
python3 lab/s0-sim/grid/model.py answers --n 5 10 20 40 --profile good --seeds 200
```

Each Mercury script prints one JSON line with `evidence_level: SIMULATOR` and `late_blocks`.
