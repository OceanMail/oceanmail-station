# S0 no-radio channel simulator

Stage S0 of the transport measurement plan (`OceanMail/oceanmail-research`, `transport-measurement-2026-12-04/MEASUREMENT-PLAN.md`). It compares mail transports on top of the same pinned Mercury build, over a simulated HF channel, with no radio.

**Everything this produces is a simulator result.** Every result file carries `"evidence_level": "SIMULATOR"` and `"not_on_air": true`. Nothing here is on-air, bench-RF or field evidence, and nothing here may be quoted as such. S0 cannot decide BEMPIC reactivation or any transport replacement; the plan reserves that for real links (S2).

## How the channel works

```
transport A ─ TCP ─ [counting proxy] ─ Mercury A (-x sock) ┐
                                                           ├─ s0sim.py: 20 ms lockstep blocks,
transport B ─ TCP ─ [counting proxy] ─ Mercury B (-x sock) ┘  one Watterson channel per direction
```

- **Mercury `-x sock`** is Mercury's own framed, virtual-clock lockstep bench transport (`audioio/sock_wire.h` at the pin). The simulator owns time: each Mercury instance only advances when it is handed a 20 ms audio block. `s0sim.py` paces virtual time to wall clock (1×) because UUCP, NNCP and the other transports above Mercury run on wall-clock timers. Every run records `late_blocks` / `max_late_ms`; a run that fell behind real time is visible, not hidden.
- **Channel model:** Mercury's `utils/watterson_test` (Watterson multipath + Gaussian Doppler + AWGN, CCIR 520 / ITU-R F.1487 presets), one process per direction with its own fading seed, so forward and reverse paths fade independently.
- **Profiles** (`s0lib.PROFILES`): `good` = CCIR Good (0.5 ms, 0.1 Hz) at 15 dB in-burst SNR3k; `moderate` = CCIR Moderate (1 ms, 0.5 Hz) at 8 dB; `poor` = CCIR Poor (2 ms, 1 Hz) at 3 dB; `awgn-clean` for plumbing checks. SNR is set through `--No`: with Mercury's default drive level, in-burst SNR3k = −No − 10.6 dB (calibrated 2026-12-05 from the channel model's own SNR3k report, corrected for duty cycle as Mercury's `socksim_test.go` does).
- **Airtime ground truth:** every block in which a Mercury instance reports PTT on is counted as that station's airtime, measured in the simulator, outside Mercury. Channel occupancy (first key-up to last key-down of a hop) comes from the same keying log.
- **Byte counts:** a counting proxy sits between each transport and its Mercury TNC (control + data port), so every arm is measured at the same boundary.
- **Dropouts:** `blackout <link|all> <seconds>` on the sim control socket feeds silence into the channel(s); the far end hears only noise. Used for the forced-drop resume test.
- **Multi-hop:** nodes are joined by a list of links; a node hears every neighbour that is keyed. Short chains run each hop as its own simulated HF link. The 64-hop capacity test (`chain64.py`) runs on plain loopback TCP with no radio, as the plan specifies.

## Arms

| Script | Arm | What runs above Mercury |
|---|---|---|
| `arm_c1.py` | C1 (today's 0.2 path) | `uux` → Rhizomatica Taylor UUCP fork (protocol `y`, packet 512, as in the Phase 1 lab) → HERMES `uucpd`/`uuport` (pinned + tracked lab patch). Each node in its own IPC + mount + PID namespace, like the Phase 1 containers. The PID namespace matters: `uucpd` runs `killall uucico` when it tears down a broken session, which on a shared host also ends every other node's and every parallel run's sessions. |
| `arm_nncp.py` | E3 / C2 reference (NNCP) | `nncp-exec` → `nncp-call` over a pipe address into `mercury_tnc.py` → Mercury; responder `nncp-daemon -ucspi`; `nncp-toss`. Band 2 only (no plaintext mode). |
| `arm_m0.py` | M0, Mercury floor (not a candidate) | The same compressed bytes C1 sends, as one raw stream over one Mercury session. No framing, custody or resume. Shows how much airtime is Mercury's own. |
| `arm_c4.py` + `ocp.py` | C4, OCP 0.1 prototype (ADR-014, proposed) | OceanMail Custody Protocol prototype on Mercury's TCP interface: hello with version negotiation, offer/want by content fingerprint with from-offset resume, item stream, custody records, durable fingerprint-keyed store. No retransmission of its own. Wire format: `oceanmail-project` `docs/specifications/ocp-draft.md`. Relays forward what they took custody of. |
| `chain64.py` | Hop capacity | UUCP bang path / NNCP via list over 64 loopback hops. |

NNCP over HF needs three changes from LAN defaults, all recorded per run: `NNCPDEADLINE` (NNCP's documented override of its 10 s per-step deadline), `onlinedeadline` longer than an HF round trip, and a **lab-only patched NNCP build** (`patches/nncp-8.10.0-s0-pingtimeout.patch`), because stock NNCP 8.10.0 declares a session dead after 2 × `PingTimeout`, a hard-coded 1-minute constant, without a received byte, which a half-duplex HF link routinely exceeds while the far end transmits. Build it from the distribution source package (`apt-get source nncp`, apply the patch, `dpkg-buildpackage -b`; the binaries land in `_build/bin`) and install them to `/usr/local/lib/oceanmail-s0/nncp-patched/`. `arm_nncp.py --nncp-build stock` runs the unpatched distribution binaries.

Not run, on purpose:

- **HERMES `uuxcomp` / Postfix glue** is not executed. The Station does not package the mail compression path yet, and S0 measures the transport, not the mail glue. C1 uses `corpus.uuxcomp_like()`, a size model of uuxcomp's documented transform at the pin (header allowlist, then xz preset 9e with CRC64). `omsink` is a lab stand-in for `crmail` that decompresses and stores the message.
- **The thin layer (C4/E5)** needs its ADR first (`oceanmail-project` ADR-014, proposed). M0 is the floor that layer would sit just above.
- **BEMPIC (C3)** is a requirements plan, not code, and is built only if the thin layer leaves a measured gap.

## Corpus

`corpus.py`, version `s0-corpus-1`, deterministic per seed, synthetic `*.invalid` addresses only: `small` (~1.8 KB with typical Internet header cruft), `medium` (~10 KB quoted reply), `attach` (~100 KB, 72 KiB incompressible attachment in base64), `burst20` (20 small mails queued together).

## Running

Needs root (namespaces, bind mounts, installing the UUCP fork). On Debian/Ubuntu:

```sh
sudo lab/s0-sim/setup.sh $HOME/s0-upstream && . $HOME/s0-upstream/s0.env   # builds the pinned toolchain
sudo -E python3 lab/s0-sim/arm_c1.py --profile good --workload small --out /tmp/r.json
sudo -E python3 lab/s0-sim/run_matrix.py --arms c1,m0 --reps 3 --parallel 4 --out-dir results/
sudo -E python3 lab/s0-sim/chain64.py --transport uucp --hops 64 --out chain.json
python3 lab/s0-sim/summarize.py results/ --md summary.md --csv summary.csv
```

Each run lives in `/tmp/s0runs/<run_id>/` (sim keying log, Mercury logs, UUCP/NNCP logs, TNC control transcripts) and writes one JSON result.

## Limits of S0 (read before quoting numbers)

- Simulated channel, simulated time base, one host. No real PTT/turnaround timing, no real radio, no propagation outside the Watterson model, no impulsive noise.
- Mercury's `-x sock` path is reproducible to about one 20 ms block in the data phase (Mercury's own measurement in `tests/integration/socksim_test.go`).
- Store-and-forward multi-hop runs hop after hop; real relays would also contend for the channel.
- Windows/macOS native status is recorded statically (what each arm's components need), not by running Windows/macOS builds here.

## OCP 0.2 (Rust only)

`arm_c4.py --impl rust` runs the Station's Rust `oceanmail-ocp` on both sides
and negotiates OCP 0.2 (`--max-version 0.1` forces 0.1). `--return-workload W`
(one hop) puts workload W in N1's outbox: each call carries mail both ways
(two-way exchange, project issue #42), and the result adds `return_completion`.
The Python prototype `ocp.py` stays at 0.1. CI: `s0-sim.yml` smoke runs a
two-way good/small run on PRs; dispatch `job=c4-v02` for poor-channel,
forced-drop and two-way runs. SIMULATOR evidence only.
