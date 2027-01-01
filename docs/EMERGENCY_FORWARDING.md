# Forwarding Emergency messages

`src/emergency_forward.rs` decides when a Station repeats an Emergency message it heard (station #842, [#823](https://github.com/OceanMail/oceanmail-station/issues/823) slice E6; oceanmail-project ADR-030 decisions 12 to 14 and ADR-031). It is the decision half only: no radio, no clock, no I/O. Nothing in the daemon calls it yet.

**In plain words.** When a Station hears an Emergency message, it shows it at the helm and passes it to the Wharf over the Internet at once. By radio, it waits a short random time first, so that not everybody talks at the same moment. If it hears another Station pass the message on, it waits to see whether an answer comes back. Only a receipt from the Wharf makes it stop: the other Station may have shouted into a place where nobody hears it.

## When it goes by radio

| Situation | What the Station does |
|---|---|
| The relay lock says yes | forwards, and repeats until a receipt comes |
| The relay lock says no | asks at the helm once, and waits; a receipt still cancels it |
| The signer's key is unknown | asks for a tap **for that message**. An Attended setting, a timed tap or a lifted lock doesn't count |
| The signature is wrong for a known key | drops it, for the log |
| Another Station forwards it | holds its own copy, then sends it if no receipt came |
| The channel is busy | holds, but not for traffic that goes on for more than 3 minutes |
| The emergency is handled | stops; the message that says so still travels, and a later message starts again |

"Handled" is a message from a known signer: "authorities contacted" from anyone, or a false alarm or a cancel from the boat itself. Nobody else can call off a boat's emergency.

## The numbers

All are in `Policy::default()`, and all are tuning values.

| Value | Default |
|---|---|
| First forward, with Internet or the best reach | about 0.5 s |
| First forward, others | 1 to 4 slots of 4.8 s; up to one slot per Station heard, at most 40 |
| After another Station's forward | 30 s and 1 to 8 slots |
| Longest hold past its time | 30 min |
| Repeats without a receipt | after 2, 5, 10 and then every 20 min, each with up to 12 slots added; and after a rendezvous window starts |
| Unknown signer | ask for a tap |
| Gives up without a receipt | after 24 h |
| Remembers a message, so that it doesn't start again | 7 days |

The 24-hour end, the 30-minute hold limit and the 3-minute busy limit are proposals of this module; ADR-030 leaves wait times and repeat rates open.

## Evidence

UNIT only. `src/emergency_forward/tests.rs` has a small model of a shared channel, in which overlapping signals are lost. It is not Mercury and not on-air evidence.

- The three relays of `lab/s0-sim/grid/relay5.py`, one of which can't reach the destination and always goes first: delivered in all 400 runs, with one-frame messages and with 115 s FEC passes, relays hearing each other or not. The slowest took under 30 minutes, after repeated collisions. Cancelling on another's forward lost the message in the same model.
- 40 Stations that all hear each other: delivered in all 20 runs, with at most 10 transmissions in a run.
- **The busy report matters.** Without it, two forwards that collide are heard by nobody as a forward, and the other Stations keep joining in. Early runs of the 40-Station case had up to 122 transmissions. Mercury's `BUSYDETECT` is off by default, so the wiring (#846) must turn it on or find another busy reading.

## Not here

- Passing receipts on so that the sender hears of them (#844).
- A limit on how far a message travels (open in ADR-030).
- State across a restart: the Station starts again from what it then hears.
- Keying a radio (#846).
