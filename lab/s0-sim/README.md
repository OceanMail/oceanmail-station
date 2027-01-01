# S0 no-radio channel simulator

Stage S0 of the transport measurement plan (`OceanMail/oceanmail-research`, `transport-measurement-2026-12-04/MEASUREMENT-PLAN.md`). It compares mail transports on top of the same pinned Mercury build, over a simulated HF channel, with no radio.

**Everything this produces is a simulator result.** Every result file carries `"evidence_level": "SIMULATOR"` and `"not_on_air": true`. Nothing here is on-air, bench-RF or field evidence, and nothing here may be quoted as such. S0 cannot decide BEMPIC reactivation or any transport replacement; the plan reserves that for real links (S2).

## How the channel works

```
transport A ─ TCP ─ [counting proxy] ─ Mercury A (-x sock) ┐
                                                           ├─ s0sim.py: 20 ms lockstep blocks,
transport B ─ TCP ─ [counting proxy] ─ Mercury B (-x sock) ┘  one Watterson channel per direction
```

- **Mercury `-x sock`** is Mercury's own framed, virtual-clock lockstep bench transport (`audioio/sock_wire.h` at the pin). The simulator owns time: each Mercury instance only advances when it is handed a 20 ms audio block. `s0sim.py` paces virtual time to wall clock (1×) because the transport above Mercury (OCP) runs on wall-clock timers. Every run records `late_blocks` / `max_late_ms`; a run that fell behind real time is visible, not hidden. `summarize.py` discards any run with `late_blocks > 0` from the CSV and tables and lists it under "Discarded runs" (pre-RF gate SIM-5). The CI CMP-4 check (the `c4-v02` job's `cmp4` rows) applies the same rule through `summarize.sim5_refusals` before it compares the two runs of a seed: it fails with `run N: late_blocks K, discarded under SIM-5, run it again` if either run fell behind, and warns `late_blocks unknown` for a run that has no value (station #719).
- **Channel model:** Mercury's `utils/watterson_test` (Watterson multipath + Gaussian Doppler + AWGN, CCIR 520 / ITU-R F.1487 presets), one process per direction with its own fading seed, so forward and reverse paths fade independently.
- **Profiles** (`s0lib.PROFILES`): `good` = CCIR Good (0.5 ms, 0.1 Hz) at 15 dB in-burst SNR3k; `moderate` = CCIR Moderate (1 ms, 0.5 Hz) at 8 dB; `poor` = CCIR Poor (2 ms, 1 Hz) at 3 dB; `tier01` = CCIR Poor at 0 dB, for ADR-007 Tier 0-1 runs (below); `tier1` = CCIR Moderate at 5 dB, for ADR-007 Tier 1 runs (below); `awgn-clean` for plumbing checks. SNR is set through `--No`: with Mercury's default drive level, in-burst SNR3k = −No − 10.6 dB (calibrated 2026-12-05 from the channel model's own SNR3k report, corrected for duty cycle as Mercury's `socksim_test.go` does).
- **Airtime ground truth:** every block in which a Mercury instance reports PTT on is counted as that station's airtime, measured in the simulator, outside Mercury. Channel occupancy (first key-up to last key-down of a hop) comes from the same keying log.
- **Byte counts:** a counting proxy sits between each transport and its Mercury TNC (control + data port), so every arm is measured at the same boundary.
- **Dropouts:** `blackout <link|all> <seconds>` on the sim control socket feeds silence into the channel(s); the far end hears only noise. Used for the forced-drop resume test.
- **Re-sent bytes (station #114):** arm C4 captures every byte Mercury hands each node on its data port, one file per data connection, and `ocp_rx.py` replays them. `resent_item_bytes_received` counts ITEM bytes a node got at offsets of an item it had already received; `receiver_items` gives it per node with `partial_frame_bytes` (the bytes of a frame cut off by link loss) and `parse_errors` (if any, the total is `null`). The item data in a cut-off ITEM did reach the receiver, so it counts as received (`cut_item_bytes_received`), and the same bytes received again later count as re-sent (station #556). `resent_after_cut_bytes` is the part of the re-sent count that fell on such a cut tail. A 0.2 receiver stores those bytes and resumes after them, so the count stays 0. A 0.3 receiver reads an ITEM whole, so its resume sends them again: up to one ITEM message (8 KiB) per cut. Before #556 the count read 0 for 0.3 runs that re-sent these bytes. Results written before #556 are not rewritten. Capturing costs one extra `write` and `flush` per chunk the proxy forwards from Mercury (one `recv` of up to 64 KiB), on that connection's pump thread, before the chunk is passed on. Only arm C4 turns captures on (station #250). A capture that does not parse (a frame type OCP does not have, or a length varint past 63 bits) counts as one `parse_errors` for that capture and never stops the run. `captures()` is read after the session ends. `tnc_write_excess_bytes` (named `resume_waste_bytes` in results written before station #114, which are not rewritten) is what the sender wrote to its TNC beyond the object bytes; it includes bytes Mercury discarded from its transmit buffer on link loss, which never went on air, so it is not a re-send count. Airtime spent on bytes the receiver already held is not measured: the simulator times keying per block, not per byte.
- **PROGRESS cost (station #329, spec §7.3):** in OCP 0.2 the receiving side sends PROGRESS every `--progress-s` (300 s by default) while an item is coming in. Arm C4 records it per run in `progress`: `caller_sent`/`caller_received` and `responder_sent`/`responder_received`, summed from the Rust binary's per-session log lines (`progress_tx`, `progress_rx`; `null` for a Python side, which speaks 0.1 and has no PROGRESS), and `caller_sessions`/`responder_sessions`, how many such lines were summed (0 for a Python side); `frames_on_link` and `bytes_on_link`, the PROGRESS frames that reached a node and their bytes with type and length (from the same captures as the re-sent bytes, all nodes; `null` if a capture did not parse); and `extra_reverse_turns_max`, the PROGRESS messages sent. That last one is an upper bound on the link turnarounds PROGRESS cost: the interval is much longer than one Mercury turn, so each PROGRESS costs at most one turn, and one that goes out with other traffic from its side (CUSTODY, a returned ITEM) costs none, which the bound does not subtract. The bound is `null`, never a sum that counts a missing side as 0, when a side that runs the Rust binary logged no session summary, or when one side received more PROGRESS than the other side's summaries say it sent, or, when both sides run the Rust binary, when the session counts show a missing summary: more caller sessions with the responder's HELLO (`caller_hello_sessions`) than responder sessions with the caller's HELLO (`responder_hello_sessions`), or more responder sessions (OCP 0.2 and later) that got the caller's WANT (`responder_want_sessions`, an `items@` or later timeline mark) than caller sessions with the HELLO; `missing_summaries` says which (station #135, #543). The last two checks catch a summary missing for a session whose PROGRESS never reached the other side (all lost in a drop), which the PROGRESS counts cannot see. They are inequalities, not equality, because a drop during HELLO legitimately leaves the sides at different points: the responder records the version once it has the caller's HELLO, before its reply is known to have arrived (the caller's OFFER rides with its HELLO, so only the WANT proves the reply arrived; 0.1 has no WANT and is not counted there), and a connect only one side saw leaves a summary (with `version None`) on that side alone. The counts are per run, not per hop, so on a multi-hop run two opposite misses on different hops could cancel. `summarize.py` adds all of these to the CSV as `progress_<field>` columns (`PROGRESS_FIELDS`, plus `progress_missing_summaries` joined with `; `; the capture `parse_errors` count stays in the result only) and lists the sent counts, link frames, bytes and turns per run in a PROGRESS table, where an unknown bound reads `unknown` with the reason.
- **Radio turnarounds (station #331, gate OCP-5):** arm C4 counts OCP's turns per call in `turnarounds` (one block per hop, `N0-N1`), from the TNC control transcripts (`tnc-<node>-ctl.log`). Mercury reports its transmit buffer as `BUFFER n`; a side starts a turn when its buffer rises from 0, and a session's `turnarounds` are the runs of such starts by the same side, from the caller's `CONNECTED` to its `DISCONNECTED`: the arrows of `ocp-draft` §4 and §7.2, five for a whole session. Mercury's own ARQ turns inside one write are not counted, and a side that writes again before its buffer has drained starts no new turn, so the count can only be low. Each session also carries the Rust caller's `end`, `version` and `progress` (PROGRESS frames it sent and received in that session). A session is checked when it ran OCP 0.2 or later and ended `complete` (no drop): `check` is `PASS` at five or fewer and `FAIL` above five, but only when the transcripts establish the count. Otherwise it is `INSUFFICIENT`, with the `reason`, and never `PASS` (station #139): the responder's transcript is missing or shows no session during the call, one side's turns are not seen, a Rust caller session has no call in the caller's transcript, or the session is over five with a PROGRESS frame whose turn is not found. **PROGRESS turns (station #646):** the Rust session timeline marks each PROGRESS send (`progress@<s>`, seconds after that side's TNC `CONNECTED` line), the caller's in its sender log and the responder's in its `listener.log`. Each session lists its PROGRESS frames in `progress_turns`: `at` (seconds after the caller's `CONNECTED`), `side`, `turn` (the run it went out in, from 1), `own_turn` and `progress_only`. A frame is in the turn of its side's `BUFFER` rise from 0 within 2 s after the send (0.5 s before it allowed for the mark's rounding); it opened that turn (`own_turn`) when the rise starts a run. Sent while its side's buffer still held bytes, it rides in that side's current turn. Otherwise its turn is not found (`turn` null), as for a frame the summary counts but the timeline does not mark (a binary from before #646) or a responder PROGRESS with no responder summary. An opened turn is `progress_only` when the side enters no other phase from the send until the next run starts: while a side receives ITEMs it writes nothing but PROGRESS, so such a turn carries PROGRESS alone. A phase entered within 0.5 s of the next run's start may fall on either side of it, so that turn is not decided (`progress_only` null) and counts as a PROGRESS frame with no turn. The rule (ocp-draft §7.2 and §7.3): §7.2's five turnarounds are the session's own, and §7.3 prices PROGRESS separately ("each PROGRESS costs a short reverse turn", counted in the PROGRESS table above). So `turnarounds_without_progress` takes the PROGRESS-only turns out (the other side's runs on either side of one join), and that is the count checked against five: a session over five with PROGRESS is `PASS` when the PROGRESS-only turns explain the extra runs, `FAIL` when they do not, and `INSUFFICIENT` only while a PROGRESS frame has no turn. `max_checked` and the CSV's `turnarounds_max` are that count; the turnaround table shows both when they differ. **BUFFER blips (station #676):** with added one-way delay Mercury sometimes reports `BUFFER 1` and `BUFFER 0` in the same millisecond, for example `1797859514.696 down BUFFER 1` then `1797859514.696 down BUFFER 0` in `tnc-N1-ctl.log` of the #646 10 s run (`moderate` `small`, seed 1). That is not an OCP write. Every OCP frame has at least a type byte and a length byte, so it is 2 bytes or more, and PROGRESS is 6. Both receivers' captures in all ten 10 s runs parse as OCP frames with no error (`parse_errors` 0), which a stray byte in the stream would break. The #646 runs had 83 such blips at 10 s, 1 at 2 s and 0 at 0 s. So a rise below 2 bytes (`MIN_OCP_FRAME`) whose next report is `BUFFER 0` at most 1 logged millisecond later (`BLIP_MS`) starts no turn. s0lib stamps each transcript line with its own clock reading to 1 ms, so the two lines of one blip are 0 or 1 ms apart. The #676 CI runs had 155 at 0 ms, 6 at 1 ms and none further apart. The gap is rounded to whole milliseconds, so the result does not depend on float error in the epoch. A 2-byte rise counts, and so does a 1-byte rise that stays longer. Each session keeps the count with blips in `turnarounds_raw`, next to `blips` (how many were left out), so old and new results compare. The turnaround table adds `; N with M BUFFER blip(s)` when the two counts differ. On the #646 transcripts this leaves 0 s and 2 s unchanged and turns every decided 10 s session from six to five. `summarize.py` adds `turnarounds_checked`, `turnarounds_failed`, `turnarounds_insufficient` and `turnarounds_max` to the CSV, lists every session in a turnaround table and ends it with one line for OCP-5: `FAIL` if any session is over five, `PASS` only if every checked session was decided, else `INSUFFICIENT EVIDENCE`.
- **Resume check (station #328, gate OCP-3 (a)):** runs of OCP (arm C4) on `poor` with the `attach` workload and two seeded blackouts (`--blackouts 2`) get a table of their own in `summarize.py`, one row per seed. A run passes when every item reached CUSTODY 0 within three sessions (`sessions` is the first attempt after which no item was left; `--attempts` must stay at its default of 3 or more), with both planned blackouts fired, exactly one CUSTODY 0 record per item, every item resumed mid-item in a later session (a run whose blackouts did not end a session tests no resume and fails), every item in the final store under its own fingerprint, and 0 item bytes the receiver got twice (`resent_item_bytes_received`; a capture that does not parse fails the run, since the count is unknown). The table ends with one line: `PASS` when seeds 1 to 10 each have a passing kept run, `FAIL` when any run fails, and `INSUFFICIENT` when a seed has no kept run. A failing run is named with its run directory (`/tmp/s0runs/<run_id>/`), and a run in the scenario that was discarded for falling behind real time (SIM-5) is named too: run it again. To run the scenario, one seed per call: `sudo -E python3 lab/s0-sim/arm_c4.py --impl rust --ocp-bin target/release/oceanmail-ocp --profile poor --workload attach --blackouts 2 --blackout-s 900 --attempts 4 --seed N --out results/ocp3a-sN.json`, then `python3 lab/s0-sim/summarize.py results`. A 900 s blackout ends the Mercury session (a 240 s one does not), and `--attempts 4` leaves room for a session that fails for another reason, which the check then counts. `--slot K` gives parallel runs their own ports. On a 4-core machine two runs at once fell behind real time (SIM-5), and so did some single runs. One run at a time under `nice -n -15` kept up.
- **Reported own TX (station #715, OCP Q81):** each Rust session's summary line (`oceanmail-ocp send` and `listen`) carries `tx_ms` (`none` when the TNC sent no PTT line) and `ptt_keydowns`, its own TX time as the session reported it, summed from Mercury's `PTT ON`/`PTT OFF` lines. Arm C4 records them in `tx_check`: per node with a Rust session, the sessions, the summed `reported_tx_s` and `ptt_keydowns`, the simulator's `airtime_s` for that node over the whole run, and the difference in seconds and %. A node is `flagged` when the difference is over 2 % (`TX_CHECK_LIMIT_PCT`) or a session reported no PTT figure; the block names the run directory. `summarize.py` lists every node in a table, flagged ones bold with their run directories, and `summarize.py RESULTS_DIR --tx-annotations`, a step of the `c4-rust` job, prints a `::warning` per flagged node (a `::notice` when none is), which does not fail the job. A dial that never connects (`send` exit 3) logs no figure, so its keydowns show as a shortfall. `ptt_airtime.py DIR...` is the method script of the #689 brief: it sums each node's PTT intervals in the `ctl-*-ctl.log` artifacts and compares them with the same sim figure. On c4-rust run 50890885140 it gives the brief's numbers: 84 station-runs, mean absolute error 0.20 s (0.30 %), max 0.70 s (1.34 %). SIMULATOR evidence, no RF claim.
- **Peer authentication cost (station #312, ADR-026):** `arm_c4.py --impl rust --peer-auth off|prefer|require` gives every node lab link keys (`keys-N<i>` in the run directory: its own pair, made by an empty-queue `oceanmail-ocp send`, and every other node's public key) and runs both Rust sides with that policy. `require` negotiates OCP 0.3 (`--max-version` defaults to 0.3 with `--peer-auth`); `off` is the same run without authentication (0.2). An off and a require run pair up only when every scenario setting matches (`summarize.PAIR_SETTINGS`: profile, workload, seed, hops, forced drop with its blackout length and hop, seeded blackouts, profile changes, delay, item format, implementation; station #576). A run with no single counterpart is listed as not paired, never compared. The result's `peer_auth` block has, per side (caller, responder): 0.3 sessions, `handshake_bytes` (the HELLO's handshake fields plus its 2-byte 0.3 version entry) and per session, `tags` and `tag_bytes` (16 per authenticated message), the ITEM tag overhead in % of ITEM frame bytes, and the auth bytes as % of all bytes that side sent; next to ADR-026's estimates (~50 B per side, 16 B per message). The bytes come from the same receive captures as the re-sent bytes (`ocp_rx.auth_cost` reads 0.3 streams: tags after each authenticated frame, the caller's HELLO and OFFER untagged, ERROR never tagged); the negotiated version and the responder's authenticated/unauthenticated count come from the Rust session lines. Airtime is the simulator's, as for every arm. `summarize.py` lists the cost per run and an off-vs-require table (completion, return completion, airtime, mid-item resumes, attempts). There is no Python 0.3: `--peer-auth` needs `--impl rust`.
- **Multi-hop:** nodes are joined by a list of links; a node hears every neighbour that is keyed. Short chains run each hop as its own simulated HF link.

## ADR-007 Tier 0-1 and Tier 1 profiles (`tier01`, `tier1`)

`tier01` (station #213, gate SIM-1) is for runs that need the link in ADR-007 capacity Tier 0 or 1, a delivered rate below 0.3 kbps (`TierThresholds::adr007_initial()`: Tier 1 from 0.1 kbps, Tier 2 from 0.3 kbps). It keeps CCIR Poor fading and drops the in-burst SNR3k to 0 dB, so Mercury stays in its most robust modes. Use it like any other profile, for example for SCH-3 runs:

```sh
sudo -E python3 lab/s0-sim/arm_c4.py --impl rust --profile tier01 --workload small --out /tmp/t01.json
```

`tier1` (station #356) is for runs that need the link in Tier 1 (0.1 to 0.3 kbps). It uses CCIR Moderate fading at 5 dB in-burst SNR3k, between `poor` and `moderate`.

Delivered rate for a hop = the receiver's TNC data-port bytes (`hop_results[].tnc_bytes.<rx>.down`) x 8 / the hop's `virtual_s`. That is bytes Mercury handed up, so it includes OCP framing. The hop's time includes the call set-up and every turnaround, so the rate depends on the item size as well as on the profile: a small item (about 650 bytes on the link) is mostly set-up time and stays in Tier 0 on every profile, `good` included (78 bps, seed 1).

Measured, c4-rust (`--impl rust`), one hop, seeds 1-3, Mercury v1.9.27 (`2433fa0d`), 2026-12-16. **SIMULATOR results only, never on-air evidence:**

| Profile | Workload | Rate per seed (bps) | Range | ADR-007 tier |
|---|---|---|---|---|
| `tier01` | small | 37.8, 34.4, 33.9 | 34-38 | 0 |
| `tier01` | medium | 93.0, 89.4, 80.8 | 81-93 | 0 |
| `tier1` | small | 48.5, 56.0, 52.8 | 48-56 | 0 |
| `tier1` | medium | 142.2, 166.2, 137.5 | 137-166 | 1 |

Medium repeats closely: `tier1` medium seed 1 gave 142.2, 142.4 and 142.6 bps over three runs on two hosts. Small does not: `tier1` small seed 1 gave 48.5 bps on one host and 20.1 bps on another (one attempt each, the hop took 107 s and 257 s), so small rates vary run to run, always in Tier 0. For a Tier 1 link use `tier1` with `medium` (or larger) items; for Tier 0 use `tier01`. Re-measure both after any Mercury pin change, because the rate comes from Mercury's mode choice at these SNRs, not from the profiles themselves.

## Arms

| Script | Arm | What runs above Mercury |
|---|---|---|
| `arm_m0.py` | M0, Mercury floor (not a candidate) | The same compressed bytes C4 sends, as one raw stream over one Mercury session. No framing, custody or resume. Shows how much airtime is Mercury's own. |
| `arm_c4.py` + `ocp.py` | C4, OCP 0.1 prototype (ADR-014, proposed) | OceanMail Custody Protocol prototype on Mercury's TCP interface: hello with version negotiation, offer/want by content fingerprint with from-offset resume, item stream, custody records, durable fingerprint-keyed store. No retransmission of its own. Wire format: `oceanmail-project` `docs/specifications/ocp-draft.md`. Relays forward what they took custody of. |
| `arm_preempt.py` | Radio claim preempt (station #690, not a candidate) | Two Rust `oceanmail-ocp station` processes in lab mode. The #688 lab hook (`SIGUSR1`) claims the radio on the caller while an item is in flight and is released after `DISCONNECTED`. See "Radio claim preempt" below. |


Not run, on purpose:

- **Mail compression / Postfix glue** is not executed. S0 measures the transport, not the mail glue. Objects use `corpus.uuxcomp_like()`, a size model of a header allowlist then xz preset 9e with CRC64 (named after the HERMES transform it was first modelled on).
- **BEMPIC (C3)** is a requirements plan, not code, and is built only if the thin layer leaves a measured gap.

## Corpus

`corpus.py`, version `s0-corpus-1`, deterministic per seed, synthetic `*.invalid` addresses only: `small` (~1.8 KB with typical Internet header cruft), `medium` (~10 KB quoted reply), `attach` (~100 KB, 72 KiB incompressible attachment in base64), `burst20` (20 small mails queued together).

Item bytes over the corpus (gate CMP-1, CMP-2, CMP-7) need no channel and no root: `summarize.py --items --ocp-bin target/release/oceanmail-ocp --seeds 1-5 --md items.md` measures the Station binary's `enqueue`. The S0 workflow's `smoke` job runs it on every pull request and on the daily `main` run, puts the table in the job summary and in `items/` of the `s0-smoke-results` artifact, and fails only if an item does not round-trip (CMP-1). CMP-2 and CMP-7 are reported, not enforced (station #548).

CMP-2 (within 105% of `uuxcomp_like`) is judged on the v2 item less its envelope lines, `from` and each `rcpt`. The magic line and the empty line after the header stay. A UUCP job carries its sender and recipients outside the compressed body too, so counting them on the Station side only would measure the comparison, not the Station (gate owner's ruling A on station #550). The like-for-like column uses the same v2 bytes. Both ratios with the whole item are still reported as "with envelope", and the byte split table shows the envelope in its own column. No item format change.

## Running

Needs root. On Debian/Ubuntu:

```sh
sudo lab/s0-sim/setup.sh $HOME/s0-upstream && . $HOME/s0-upstream/s0.env   # builds the pinned toolchain
sudo -E python3 lab/s0-sim/arm_c4.py --profile good --workload small --out /tmp/r.json
sudo -E python3 lab/s0-sim/run_matrix.py --arms c4,m0 --reps 3 --parallel 4 --out-dir results/
python3 lab/s0-sim/summarize.py results/ --md summary.md --csv summary.csv
```

In CI every S0 job (`smoke`, `matrix`, `c4-poor-attach`, `c4-drops`, `call-cost`, `contention`) also runs `annotate.py RESULTS_DIR --job NAME`, which prints one `::notice` per result row (completion or calls connected, airtime, late_blocks, run id), titled by job, scenario and seed (station #357). Read them without the log or artifacts from `GET /repos/OceanMail/oceanmail-station/check-runs/<id>/annotations`. GitHub keeps 10 notices per step, so past nine rows the tenth is a summary of the rest (count, completion range, late_blocks total, run ids). The `c4-rust` job prints its own notices instead: the delivered rate per hop, the peer-auth cost and, for a run with Rust sides, the PROGRESS cost (`s0 progress <run>`: every `progress` field above, station #392).

Each run lives in `/tmp/s0runs/<run_id>/` (sim keying log, Mercury logs, OCP logs, TNC control transcripts) and writes one JSON result.

## Limits of S0 (read before quoting numbers)

- Simulated channel, simulated time base, one host. No real PTT/turnaround timing, no real radio, no propagation outside the Watterson model, no impulsive noise.
- Mercury's `-x sock` path is reproducible to about one 20 ms block in the data phase (Mercury's own measurement in `tests/integration/socksim_test.go`).
- Store-and-forward multi-hop runs hop after hop; real relays would also contend for the channel.
- Windows/macOS native status is recorded statically (what each arm's components need), not by running Windows/macOS builds here.

## OCP 0.2 (Rust only)

`arm_c4.py --impl rust` runs the Station's Rust `oceanmail-ocp` on both sides
and negotiates OCP 0.2 (`--max-version 0.1` forces 0.1). `--return-workload W`
puts workload W in the far end's outbox (N1 on one hop): each call carries mail
both ways (two-way exchange, project issue #42), and the result adds
`return_completion`.
The Python prototype `ocp.py` stays at 0.1. CI: `s0-sim.yml` smoke runs a
two-way good/small run on PRs; dispatch `job=c4-v02` for poor-channel,
forced-drop and two-way runs. SIMULATOR evidence only.

Wait before a resumed ITEM (station #330, ocp-draft 7.5): the turnaround
counts above also give, per call, the start of each run of turns in seconds
after the caller's CONNECTED (`turn_starts`). For each mid-item resume on the
watched hop (`resume_points`: the first hop, or `--drop-hop`'s), `resume_wait` gives the seconds from CONNECTED to
the caller's ITEM turn (its first turn after the responder's WANT), the
turnarounds before it, and `saving_max_s`: the time from the caller's first
turn to that one, the most a speculative resume (ITEM sent from a remembered
offset in the first turn, without waiting for WANT) could save. Times are when
the caller started writing, from Mercury's BUFFER reports, not when the bytes
arrived. Calls and capture sessions are matched in order; a run where their
counts differ is named in the summary and given no wait. A write can fall
between two BUFFER reports, so the ITEM turn is named only when the caller's
opening turn and at least four turns were seen; otherwise the resume is listed
with no wait. A missed report in a call that carries more items after the
resumed one can still go unnoticed. `summarize.py` lists
each resume and a per-profile median and max. Measurement only: no wire change.

Result (S0, `attach`, one hop, 2 blackouts of 900 s, seeds 1-3, Rust;
[run 50337171108](https://github.com/OceanMail/oceanmail-station/actions/runs/50337171108),
moderate rerun [50391013670](https://github.com/OceanMail/oceanmail-station/actions/runs/50391013670), because
all three moderate runs of the first were discarded under SIM-5 (late_blocks 10, 4 and 24); SIMULATOR):
every resume waited 2 turnarounds for WANT. A speculative resume could save at most
21.5 s median / 21.9 s max on `good` (6 resumes), 20.6 / 36.3 s on `moderate` (4; seed 3 discarded, SIM-5), and 25.9 / 39.8 s on `poor` (6).

Multi-hop two-way (station #203, gate G-6, pre-RF gate row GRID-1): with
`--hops N` and `--return-workload W`, the return mail starts at the far end
and comes back one hop per call. Every call is made by the node nearer N0
(`arm_c4.leg_plan`): N0→N1, N1→N2, ... for the outbound mail, where the last
call also pulls the return mail one hop, then N(N-2)→N(N-1) down to N0→N1 for
the return mail. A relay offers on what it holds: the outbound mail from its
store, the return mail from its inbox, and it keeps both copies. A relay stops
listening while it calls (Mercury serves one TNC client) and listens again
before it is called. `--drop-hop H` moves the `--drop-at` or `--blackouts`
plan onto hop H's call, timed on that hop's receiver: `--drop-hop 1` on a
3-hop chain blacks out the middle hop. The blackout is of the whole channel,
and only that call is running. `tnc_write_excess_bytes` is then counted on that
call's sender during that call. `resume_points` reads that hop's receiver over
the whole run: on a two-way chain that includes the return items it pulled
on its own call onward, so `mid_item_resumes` can list return items too
(`cmp4_check` looks at the outbound items only).

The result adds `return_hop_results` (the return calls, in the same shape as
`hop_results`), `custody_received`/`custody_given` per call (status-0 records
the caller wrote in that call), `relay_copies` (verified copies at each relay)
and `multihop_check`: `PASS` when every item and return item arrived under
its fingerprint, every relay kept a verified copy of both, and every call
recorded custody for each item it moved. For the G-6 run, dispatch

```
job=c4-rust  c4_impls=["rust"]  c4_scenarios=["good medium 3 0.5 small"]
c4_seeds=1 2 3  c4_args=--drop-hop 1
```

Profile change during a run (station #216, gate SIM-4): `arm_c4.py
--profile-change poor@0.3,good@0.7` starts on `--profile` and switches every
link to `poor` once the first hop's receiver has been handed 30% of the object
bytes, then back at 70% (shares counted as for `--blackouts`; each change
needs a higher share and another profile). s0sim's control command `profile
NAME [No]` does the switch between two 20 ms blocks: watterson_test takes its
preset and No on the command line, so each channel model is restarted with a
fresh seed (the same every run), and the fading state starts again at the
change. A blackout in progress carries on. The result records the plan in
`profile_schedule`, what fired in `profile_changes`, and the sim's block for
each in `profile_changes_sim`; the run id gets `-pc-poor30-good70`. If spelling the plan out would make the run directory's control socket path longer than AF_UNIX allows (107 bytes), the run id gets `-pc` and 10 hex digits of the plan's SHA-256 instead; `profile_schedule` in the result still gives the plan.
`summarize.py` keeps these runs out of the clean-run tables and lists them in
their own table, with `profile_plan` and `profile_changes_fired` in the CSV.
Gate OCP-3 (b), 5 seeds: `job=c4-rust` with
`c4_scenarios=["good attach 1 -"]`, `c4_seeds=1 2 3 4 5` and
`c4_args=--profile-change poor@0.3,good@0.7`. SIMULATOR evidence only.
`summarize.py` gives these runs (one hop, `attach`, no blackout, profile
`good` → `poor` → `good`) a per-seed table of their own (station #275), with
the OCP-3 (a) thresholds: every item at CUSTODY 0 within three sessions,
one CUSTODY 0 record per item, fingerprint unchanged and 0 item bytes the
receiver got twice. Both planned changes must have fired, and no session
may end on the idle guard on either side (`guard_timeouts`). With no
blackout planned, the frames only stop for the whole guard if the link
broke, so any guard timeout fails. A mid-item resume is not required:
nothing is planned to end a session. The table ends with one line:
`PASS` when seeds 1 to 5 each have a passing kept run, `FAIL` when any run
fails (named with its run directory), and `INSUFFICIENT` when a seed has no
kept run (a SIM-5 discard is named: run it again).

The job fails on an OCP-3 FAIL (station #623). `summarize.py --gate-ocp3`
exits 1 when the OCP-3 (a) or (b) line reads `FAIL`, and writes the OCP-3
tables to stderr. `INSUFFICIENT`, `PASS` and no run in either scenario
exit 0: a missing seed is not a failure of the code under test. The
`c4-rust` job runs it on each cell's results, after the runs. It puts the
report in the job summary, and a FAIL fails the job. The run directories
are removed after each seed, so the summary points to the job's artifact,
where the OCP logs are under `logs-c4-*` and the TNC control lines under
`ctl-c4-*`. A Python side counts no guard timeouts, so an OCP-3 (b) cell
run with `python` on either side fails. Dispatch (b) with
`c4_impls=["rust"]`.

CMP-7, v2 against v1 item bytes (station #567): `arm_c4.py --item-format
mail-v1` sends `OCEANMAIL-MAIL 1` items (the message as it is) with the same
header as `--item-format mail-v2`, so only the body differs. Run the same
scenarios and seeds once with each. `summarize.py` then adds a CMP-7 table
per arm, profile and workload: the mean bytes of the items delivered in
clean runs (no drop, blackouts, profile change or delay), from `cmp4_check`, for v1 and v2,
the drop, and PASS when v2 is at least 30% smaller. The CSV gains
`item_format`, `delivered_items` and `delivered_item_bytes`, and the
clean-run and mixed-workload tables list mail-item runs apart
(`C4-OCP-0.2 mail-v1`). A mixed-workload seed needs each of the four
workloads exactly once, so the CMP-7 runs alone give no mixed figure. For the
gate: `job=c4-rust`, `c4_scenarios=["moderate small 1 -", "moderate medium
1 -"]`, `c4_seeds=1 2 3 4 5`, once with `c4_args=--item-format mail-v1` and
once with `--item-format mail-v2`. SIMULATOR evidence only.

Added one-way delay (station #326, gate OCP-5): `arm_c4.py
--one-way-delay-s D` passes D to s0sim (`S0_ONE_WAY_DELAY_S`, gate SIM-2), so
every link carries an extra D seconds one way (whole 20 ms blocks, at most
60 s: a larger value is a usage error, station #794); the run
id gets `-owdD` and the result `one_way_delay_s` (the sim's own figure is
`sim_final.added_one_way_delay_s`). Every run records `guard_timeouts`: Rust
sessions per side that ended on the idle guard, from the session-summary
lines (None for a side without logs). `summarize.py` lists delay runs, next
to the 0 s runs of the same scenario, with completion both ways, guard
timeouts, PROGRESS sent and the item bytes a receiver got twice, and names
every run with re-sent bytes; delay runs stay out of the clean-run tables.
OCP-5's delay rows: three dispatches of `job=c4-rust` with
`c4_impls=["rust"]`, `c4_scenarios=["moderate small 1 - small", "moderate
medium 1 - medium"]`, `c4_seeds=1 2 3 4 5` and `c4_args` empty,
`--one-way-delay-s 2` and `--one-way-delay-s 10`. `arm_c4.py` always sets
`S0_ONE_WAY_DELAY_S` from `--one-way-delay-s` (default 0), so a value set in
the environment beforehand is ignored: use the flag. SIMULATOR evidence only.

Seeded blackouts (station #215, gate SIM-3): `arm_c4.py --blackouts N` replaces
`--drop-at`'s one blackout at a fixed point with N blackouts of every link
(`blackout all`), timed on the first hop's receiver, at points drawn from the seed (`s0lib.blackout_schedule`): shares of the bytes
the receiver has been handed, between 10% and 90% and at least 10% apart. The
same seed gives the same schedule on every machine. Each blackout lasts
`--blackout-s`, or a seeded whole number of seconds up to `--blackout-s-max`,
and the next one waits until it has ended. A 900 s blackout ends the Mercury
session (240 s does not: ARQ rides it out), so for resume across sessions, as
gate OCP-3 asks (poor, attach, 2 blackouts, 10 seeds), dispatch

```
job=c4-rust  c4_impls=["rust"]  c4_scenarios=["poor attach 1 -"]
c4_seeds=1 2 3 4 5 6 7 8 9 10  c4_args=--blackouts 2 --blackout-s 900 --attempts 4
```

Each 900 s blackout ends a session, so two of them use two attempts; `--attempts 4`
leaves room for one more link loss (the default 3 leaves exactly one call to finish).
The caller never calls again while a scheduled blackout runs.

The result has `blackout_schedule` (planned) and `drop.blackouts` (fired, with
the receiver's byte count and the sim's reply). A blackout planned past the
point where the run finished does not fire. `summarize.py` lists these runs in
their own table and leaves them out of the clean-run medians. SIMULATOR
evidence only: no row is on-air, bench-RF or field evidence.

Peer authentication (OCP 0.3, station #312): dispatch `job=c4-rust` with
`c4_impls=["rust"]`, `c4_peer_auth=["off", "require"]` and scenarios that
carry an optional fifth field, the return workload, for two-way runs, e.g.

```
c4_scenarios=["good small 1 -", "good attach 1 -", "poor small 1 -", "poor attach 1 -",
              "good small 1 - small", "poor attach 1 - small", "tier01 small 1 -", "poor attach 1 0.5"]
c4_seeds=1 2 3
```

then `summarize.py` over the results of both policies together.

## Calling and contention (S0 backlog)

`arm_calls.py` runs the two S0 backlog scenarios of the measurement plan
(section 5.5). SIMULATOR evidence only. Results use schema
`oceanmail-s0-calls-1`, not the arm result schema. `summarize.py` gives them
their own tables (connect-call cost and window contention) after the arm
tables, and leaves the arm CSV and tables as they were. Both tables show the
effective in-burst SNR3k, the `--snr-db` value marked "(set)" or else the
profile's. The SIM-5 rule applies
to them too: a calls result with `late_blocks > 0` is left out and listed under
"Discarded runs". A result file with any other schema is skipped, with one line
on stderr naming it.

```sh
sudo -E python3 lab/s0-sim/arm_calls.py call-cost --profile poor --snr-db -3 --calls 30 --out cc.json
sudo -E python3 lab/s0-sim/arm_calls.py contention --boats 4 --hidden --backoff-s 30 \
    --ocp-bin target/release/oceanmail-ocp --out ct.json
```

- **`call-cost`**: one boat calls one shore Station `--calls` times with
  Mercury's own connect call (raw TNC `CONNECT`, no mail, then `DISCONNECT`).
  Emits per call and in total: `miss_rate`, `connect_s_median` / `connect_s_p90`
  (virtual time from `CONNECT` to `CONNECTED`), and caller/shore airtime per
  connected and per missed call. `--snr-db` overrides the profile's in-burst
  SNR3k and keeps its multipath/Doppler preset, for the sweep below `poor`.
- **`contention`**: `--boats` N boats, each with one small mail, call one shore
  Station (`oceanmail-ocp listen`) inside one `--window-s` window (default
  300 s) with `oceanmail-ocp send`. `--hidden` gives each boat a link to the
  shore only, so boats cannot hear each other; without it every pair of boats
  is linked too. `--backoff-s B` adds a random start delay in 0..B and a random
  retry delay that doubles up to 8B; 0 means all boats call at once and redial
  1 s after a failure. Emits `completed_sessions_in_window`,
  `time_to_first_connect_s`, `wasted_airtime_s` (definitions are in the result's
  `definitions` object) and a per-boat attempt list.

Limits, beyond those below: a collision is two neighbours' channel outputs
summed at the listener, so capture effect follows the audio model only. Mercury
at this pin decides for itself whether to key while it hears a signal; the
harness adds no listen-before-transmit of its own. A failed `oceanmail-ocp
send` call returns only after the adapter's 120 s connect timeout, so a boat
gets few redials in a 300 s window. With 8 audible boats the simulator runs 72
channel processes and may fall behind real time; `late_blocks` and
`max_late_ms` show it. CI: dispatch `job=call-cost` or `job=contention` with
`calls_size=smoke` (default) or `full`.

## Radio claim preempt (station #690)

`arm_preempt.py` measures what the #688 radio claim does to a running
session. SIMULATOR evidence only. Results use schema
`oceanmail-s0-preempt-1`, which `annotate.py` turns into check-run notices
and `summarize.py` skips.

```sh
sudo -E python3 lab/s0-sim/arm_preempt.py --ocp-bin target/release/oceanmail-ocp \
    --profile poor --seed 1 --max-version 0.2 --out results/preempt-poor-s1.json
python3 lab/s0-sim/arm_preempt.py --table results
```

- **The run.** Station `n0` has one 16 KiB mail item (`--item-kb`) queued for
  `n1` and calls it. `--preempt-at` seconds (default 5) after `n1` first
  holds a stored partial of the item, the arm sends `SIGUSR1` to `n0` (the
  claim). When `n0`'s Mercury reports `DISCONNECTED`, it sends `SIGUSR2` (the
  release). `n0` calls again on its next poll (`--poll-s 5`), and the arm
  waits for custody.
- **Each row** gives the end and the phase `n0` named, and Mercury's last
  `BUFFER` before the claim. `hangup_commands` lists the commands `n0` sent
  to end the link after the claim: `ABORT` since #852 (twice if Mercury
  stays silent), `DISCONNECT` before it. The row gives the claim to the
  first of them, and to `DISCONNECTED`, in wall and in virtual time. It says
  whether `n1` handed the item to `sendmail` before the next call, the
  partial left, and how the next session got the item. A resume counts
  only on the air: the next session's first `ITEM` for the item starts at
  an offset above 0 that `n1` held, read from `n1`'s data capture
  (`resume_offset`, `resume_points`). A session that sends it from 0 with
  a partial on disk fails the run. `deliveries` counts
  `n1`'s hand-offs of that item, and 1 is wanted. `answered_sessions` is
  `n1`'s summary line for each session.
- **The phase is `custody`, not `items`.** The caller hands the whole item
  to Mercury at once, and Mercury takes up to 128 KiB into its ARQ buffer.
  So `items` lasts only as long as that write, and a claim made while the
  item is on the air finds the caller waiting for `CUSTODY`.
- **0.3.** The station mail path takes no link keys (`station` refuses
  `--lab-keys`, #381). So with `--max-version 0.3` it offers 0.3, and every
  session speaks 0.2. `negotiated_version` says which was spoken.
- **CI:** one `good` run in the smoke job, on pull requests that touch
  `ocp/` or `lab/s0-sim/`, as a check-run notice (#357).

Measured 2026-12-28, Mercury v1.9.27 (`2433fa0d`), station main at #824. 24
runs: four levels, seeds 1 to 3, `--max-version` 0.2 and 0.3. Every run
has `late_blocks` 0. Rows: `preempt-690-2026-12-28.jsonl`. **SIMULATOR
results only, never on-air evidence:**

| Level (SIMULATOR) | Runs | Claim to DISCONNECTED, s: min / median / max | Handed off before the next call | Resumed from a stored offset | Delivered twice (all runs) |
|---|---|---|---|---|---|
| good | 6 | 86 / 98 / 138 | 6 | 0 | 0 |
| moderate | 6 | 140 / 176 / 188 | 2 | 4 | 0 |
| poor | 6 | 160 / 182 / 200 | 0 | 6 | 0 |
| tier01 | 6 | 175 / 180 / 192 | 0 | 6 | 0 |

These 24 rows predate #852 and the on-air resume check. `n0` sent
`DISCONNECT`, and their `resume` says only that `n1` held a partial when the
next call began. "Handed off before the next call" counts `n1`'s hand-offs
to `sendmail` before `n0` dialled again, after `DISCONNECTED`.

**With `ABORT` (station #851).** Measured 2027-01-01, Mercury v1.9.27
(`2433fa0d`), station main at #890 (`2d89a2f`), `--max-version` 0.2,
`--preempt-at` 5. 12 runs are kept: four levels, seeds 1 to 3. One run
(moderate seed 1) had `late_blocks` 1 and was run again; both rows are in
`preempt-851-2027-01-01.jsonl`, and the late one is marked `discard`.
**SIMULATOR results only, never on-air evidence:**

| Level (SIMULATOR) | Runs | Claim to DISCONNECTED, s: min / median / max | Handed off before the next call | Resumed from a stored offset | Delivered twice (all runs) |
|---|---|---|---|---|---|
| good | 3 | 0.1 / 0.1 / 0.1 | 0 | 3 | 0 |
| moderate | 3 | 0.0 / 0.1 / 0.1 | 0 | 3 | 0 |
| poor | 3 | 0.0 / 0.0 / 0.0 | 0 | 3 | 0 |
| tier01 | 3 | 0.0 / 0.1 / 0.1 | 0 | 3 | 0 |

(`arm_preempt.py --table` rounds these to whole seconds, so it prints 0.)

What the runs show:
- **With `DISCONNECT` (#690), the claim did not free the radio in
  seconds.** Every run ends `Preempted`, and `n0` sends `DISCONNECT` at once
  (0.0 s). But Mercury answers `DISCONNECT` by first sending what its buffer
  holds: the whole item, 16,671 bytes, in every run. At `good` the item gets
  out, and `DISCONNECTED` follows 86 to 138 s after the claim. At `poor` and
  `tier01` Mercury reports `DISCONNECTED` 160 to 200 s after the claim, with
  the item not yet through. #816 §2 estimated 10 to 25 s.
- **With `ABORT` (#849, #851), it frees the radio at once.** In all 12 kept
  runs, `n0` sends one `ABORT` 0.0 s after the claim, and Mercury reports
  `DISCONNECTED` 0.0 to 0.1 s after the claim (0.02 to 0.12 s of sim time).
  No run needed the second `ABORT`. Mercury's last `BUFFER` before the
  claim still held the whole item (16,671 bytes) in every run, and `ABORT`
  dropped it: nothing was handed off before the next call.
- **The next session resumes on the air.** In every `ABORT` run, the next
  session's first `ITEM` for the item started at the offset `n1` had stored
  (88 bytes in 11 runs, 64 in one), read from `n1`'s data capture. `n1`
  handed the item to `sendmail` once. The claim lands 5 s after `n1` first
  holds a partial, so little of the item had arrived. The offsets show that
  the resume works, not how much a later claim would save.
- **No item was delivered twice**, with `DISCONNECT` or `ABORT`. With `DISCONNECT`, when the preempted session got the item
  across, the next session offered it again and `n1` gave custody without
  asking for it. When it did not, the next session asked for it and `n1`
  continued from the partial it had stored (`resume`), and handed it to
  `sendmail` once.
- **Wall and virtual time agree** within 0.04 s in every run, with `DISCONNECT` and with `ABORT`.

## Removed arms

Arm C1 (UUCP + HERMES uucpd), arm E3 (NNCP) and the UUCP/NNCP 64-hop loopback chain were removed when the Station moved to OCP only (both transports were dropped on 2026-12-07). Their results stay in `oceanmail-research` (`s0-results-2026-12-05/`) and in this repository's history.
