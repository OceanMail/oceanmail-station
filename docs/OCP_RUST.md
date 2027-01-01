# OCP in the Station (Rust, prototype): 0.1, 0.2 and 0.3

Status: **prototype (0.x).** `oceanmail-ocp station` (unit `oceanmail-ocp.service`) is the Station's only mail path since #93; UUCP was removed. The in-daemon responder below stays a lab switch, off by default. Wire format: `oceanmail-project` `docs/specifications/ocp-draft.md`.

**Versions.** Each side's HELLO lists every version it speaks, up to `--max-version` (default `0.3`), and the session runs at the highest one both list (ocp-draft §4). A peer that lists only 0.1, such as the Python S0 prototype `lab/s0-sim/ocp.py`, still gets a 0.1 session, one-way as before; `tests/ocp_python_interop.rs` checks that. What each later version adds is in the spec, not restated here:

- **0.2**: two-way exchange in one call (the responder offers its items back, and the caller pulls them in the same turns) and PROGRESS while receiving. [ocp-draft §7](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#7-ocp-02-two-way-exchange-progress).
- **0.3**: peer authentication (ADR-026). A side lists 0.3 only when it can authenticate: link keys, `--peer-auth` not `off`, and for a caller the peer's key. Without keys a session is 0.2 as before. [ocp-draft §9](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#9-ocp-03-peer-authentication); this page's part is [Peer authentication](#peer-authentication-adr-026) and [Link keys (lab)](#link-keys-lab).
- **0.3 broadcast FEC**: a codec, a shard store, and a receiver for Mercury's broadcast port (station #839); nothing sends broadcasts yet, and nothing in the daemon listens. [ocp-draft §10](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#10-ocp-03-broadcast-fec-draft); this page's part is [Broadcast FEC](#broadcast-fec-station-372).

Analogy: Mercury is the courier van that signs for every box; OCP is the packing list, the "send me these" note and the receipt slip.

## Layout

| Path | What |
|---|---|
| `ocp/src/wire.rs` | Encoding: varint, HELLO/OFFER/WANT/ITEM/END/CUSTODY/BYE/ERROR, fingerprint, frame reader with a 1 MiB body limit |
| `ocp/src/store.rs` | Durable responder store keyed by fingerprint; prototype-compatible payload files (`<fp>`, `<fp>.part`), with a `<fp>.meta` sidecar for relay classification |
| `ocp/src/session.rs` | Caller and responder state machines over any ordered reliable byte stream |
| `ocp/src/tnc.rs` | Mercury TCP TNC adapter (port of `mercury_tnc.py`), including link progress from falling `BUFFER` (station PR #46) |
| `ocp/src/lib.rs` | Daemon config switch (`OCEANMAIL_OCP`) and the daemon responder loop |
| `ocp/src/auth.rs` | OCP 0.3 peer-auth handshake (ADR-026); the session runs it when both HELLOs list 0.3 (#310) |
| `ocp/src/omail.rs` | OMail object 0.1.0, kind `mail`: deterministic CBOR encode and strict decode, lab only ([OMail objects (lab)](#omail-objects-lab)) |
| `ocp/src/keydir.rs` | Lab link keys for the handshake: made locally, lab mode only ([Link keys (lab)](#link-keys-lab)) |
| `src/bin/oceanmail-ocp.rs` | CLI: the Station mail path (`station`, `enqueue`) and the lab sessions with `ocp.py`-compatible arguments (`send`, `recv`, `listen`); see [Command line](#command-line-oceanmail-ocp) |
| `ocp/src/conformance.rs` | Every band, bounds and framing case of `lab/s0-sim/test_ocp.py`, run against the Rust responder and caller |
| `ocp/src/robustness.rs` | 1000 damaged sessions each for responder and caller (fixed seed): no panic, session ends, ERROR last, no unverified custody |
| `tests/ocp_python_interop.rs` | Rust ⇄ Python prototype over pipes, both directions, plus a 2-hop chain with a Rust relay (ignored by default; CI runs it) |
| `.github/workflows/ocp-rust.yml` | Interop job and an S0 arm C4 run with `--impl rust` beside the Python prototype |

## Behaviour beyond the Python prototype

- Band refusal: a HELLO, or an OFFER entry, for a band the responder does not accept, or an OFFER entry outside the HELLO band, gets `ERROR 3` and the session closes (same rule as the hardened prototype in station PR #48). The caller refuses to offer an item outside its session band.
- Bounds: WANT/ITEM/CUSTODY indices are checked against the OFFER, ranges and offsets against item size; a violation gets `ERROR 4` and the session closes. An unknown message type is `ERROR 4` (spec §2: unknown types are errors in 0.1). Oversized frames (> 1 MiB) are `ERROR 4` before any allocation.
- Sealing rule (ADR-014 rule 4, ADR-009): in a sealing deployment the caller refuses to offer an unsealed Band 2 item (nothing goes on the link), and the responder answers such an item with `CUSTODY 2` (refused) instead of wanting it.
- Duplicate fingerprints with identical OFFER metadata share a custody record. Repeated fingerprints with conflicting metadata are refused.
- An ITEM with no bytes is `ERROR 4`, as in the hardened prototype.
- Optional store size limit (`max_item_bytes`, CLI `--max-item-bytes`): an item over it that the responder does not already hold gets `CUSTODY 2` and is not wanted. Off by default. `oceanmail-ocp station --max-item-bytes N` applies it to both directions: items a peer sends on its call, and items the Station is offered back when it calls (`CallerConfig::max_item_bytes`). A refused item stays queued at its sender. The Station also limits what it holds inbound in total and per peer (station #187, [below](#inbound-spool-limits)).
- Inbound delivery policy in `oceanmail-ocp station` (station #134): see [Inbound delivery policy](#inbound-delivery-policy). The default is fail-closed.
- A zero-length item gets custody straight away (the prototype does the same after station PR #62).
- Caller guard: ends the session only after `guard` with neither a peer message nor link progress (PR #46). Responder: idle guard on peer messages (the prototype responder has none).
- Scheduler preemption (station #667): `LinkSignals.preempt` lets the Station's scheduler take the link back. The session ends `Preempted { phase }` and not `LinkClosed`. Everything else is as for a link drop: partial items stay in the store, no custody is given for them, and the next call resumes from the stored offset (OCP-1, OCP-2). Route backoff does not count it as a failed route (`ocp_scheduler::CallOutcome::Local`), and the exit code is 6. The `station` daemon sets it from the radio claim (station #688, below).
- Session report for accounting (station #667, for #7): both `CallerReport` and `ResponderReport` have `item_bytes_received` and `turns`. `item_bytes_received` is the item bytes written to this side's store this session, including those of an item that did not finish (at 0.3, only whole ITEMs are stored). `turns` counts runs of messages in one direction as this side saw them: a whole 0.2 two-way session is five (ocp-draft §7.2). These are this side's message runs, not Mercury's ARQ turns, so they can differ from the S0 count taken from the TNC transcripts (gate OCP-5). A PROGRESS sent while receiving ITEMs is a run of its own here.
- Own TX time (station #713, slice 1 of the #7 airtime brief): both reports have `tx_ms` and `ptt_keydowns`, summed from Mercury's `PTT ON` and `PTT OFF` control lines, which Mercury sends on every key and unkey whether or not it drives a radio. `tnc::Control` keeps the count and hands it to the session in `LinkSignals.ptt`, and the session reads it when it ends. The count covers the attempt, not just the time from `CONNECTED`. It starts at `LISTEN ON`, the floor, and a dial's `CONNECT` does not restart it. A listening Mercury keys only to answer a call, so before our first `CONNECT` the count holds nothing, or an inbound ACCEPT already under way, which is real airtime and is kept. A caller's CALL keydowns are in it, and so are those of attempts that failed before the one that connected. A responder's ACCEPT keydown is in it too. `tnc::listen` and `StationTnc::end_session` start a new count right after each session's teardown, so each inbound report has only its own keydowns. They start it before reopening the data port, so the ACCEPT of a call that arrives meanwhile is kept, and `end_session`'s `LISTEN ON` does not restart the count. The boundary is the `DISCONNECTED` line itself, kept when it is read. A reading after it gives the count at that line, and the restart keeps whatever came after it. So the next call's ACCEPT still counts for that call even when it arrives in the same read as `DISCONNECTED`. A session runs on the link of the `CONNECTED` line it was started on. Its meter is pinned to that link, not to the latest one read, because the control reader can run ahead. Its report reads that link's figure at its `DISCONNECTED`. So the report holds none of the next call's keydowns, even when they, or its `CONNECTED`, are read before the session ends. A dial that never connects returns its count in `Dial::Failed`, read before its `LISTEN ON` starts the next one. When an inbound call wins the race with our dial (`Dial::Inbound`), that session's report keeps our CALL keydowns. They are real airtime and appear in no other figure, so they are counted once. A keydown still open at `DISCONNECTED`, or when the session ends, is closed at that time. `tx_ms` is `None` when the TNC sent no PTT line on this control connection (an older Mercury, another TNC), and `Some(0)` with no keydowns when PTT lines work but nothing keyed in this count. This is our own TX only. The peer's TX is not measured here and is not guessed from wall time. Two limits are stated, not corrected for, and no fudge factor is applied:
  - The times are when the host read each line, after Mercury's async queue. In S0 this is about 0.3 % low.
  - A PTT line can be lost. A `PTT OFF` with no `PTT ON` adds a keydown and no time. A second `PTT ON` adds a keydown, and the time counts from it, because the earlier keydown's `PTT OFF` is missing. Both cases are logged. Nothing is guessed.

Relay sends use the stored band and sealed flag. The selected session band
filters stored items. Legacy payloads without metadata are retained and omitted
from relay offers until a matching inbound offer re-verifies the payload and
records its metadata.

The caller rejects duplicate WANT indices and overlapping ranges before sending
ITEM bytes. Accepted ITEM bytes are sent in bounded batches over the same
reliable stream.

## Command line (`oceanmail-ocp`)

The source header of `src/bin/oceanmail-ocp.rs` is the full usage text; the binary prints only `usage: oceanmail-ocp send|recv|listen [options]; see the source header`. Every option takes a value (`--name value`), except `--stdio`.

| Subcommand | Role | Used by |
|---|---|---|
| `station` | The Station's one TNC client: answers known peers and calls them, two-way | `oceanmail-ocp.service` (the mail path) |
| `enqueue SPOOL PEER SENDER RECIPIENT...` | Wrap one message from stdin as an OCP mail item in `SPOOL/out/PEER` | Postfix `ocp` transport (pipe) |
| `send` | One caller session | lab, S0 harness |
| `recv` | One responder session on stdin/stdout | lab, S0 harness (under `mercury_tnc.py listen`) |
| `listen` | Responder sessions forever on the Mercury TNC | lab |

**Options for every session subcommand** (`station`, `send`, `recv`, `listen`):

| Option | Default | Meaning |
|---|---|---|
| `--max-version 0.1\|0.2\|0.3` | `0.3` | highest version listed in our HELLO ([Versions](#ocp-in-the-station-rust-prototype-01-02-and-03)) |
| `--progress-s N` | `300` | 0.2 and later: PROGRESS interval while receiving |
| `--peer-auth off\|prefer\|require` | `prefer` | ADR-026 §4; `station` outside lab mode starts only with `require` ([Peer authentication](#peer-authentication-adr-026)) |
| `--lab-keys DIR` | none | `send`, `recv`, `listen` only: lab link keys, made in DIR on first use. `station` refuses it |
| `--band 0..3` | `1` | band in our HELLO |
| `--max-item-bytes N` | `0` (no limit) | `recv`, `listen`, `station` only: largest item taken in; a larger one gets `CUSTODY 2`. `station` applies it in both directions; `send --inbox` has no limit |

**`station`**:

| Option | Default | Meaning |
|---|---|---|
| `--spool SPOOL` | required | spool root ([Spool layout](#spool-layout)) |
| `--mycall NAME` | required | this Station's call sign |
| `--tnc-port P` | required | Mercury TNC control port (data = P + 1) |
| `--poll-s N` | `30` | how often it looks for queued mail and due pulls (at least 1) |
| `--pull-s N` | `3600` | call a peer with no queued mail this long after the last call, to pull; `0`: call only with mail |
| `--connect-attempts N` | `3` | connect tries per call |
| `--sendmail PATH` | `/usr/sbin/sendmail` | hand-off to Postfix ([Inbound delivery policy](#inbound-delivery-policy)) |
| `--stop-grace-s N` | `30` | on SIGTERM or SIGINT, how long a running session, or a running hand-off to Postfix, may finish; then the session ends as a link loss and the hand-off is abandoned and recorded as `handoff_in_doubt`. No new hand-off starts once a stop is requested (station #289) |
| `--stale-tmp-s N` | `3600` | at start, delete `enqueue` temp files (`.NAME.tmp`) in `SPOOL/out/PEER` older than this; at least `60`, as a smaller value could delete the temp file of an `enqueue` still running (station #795) |
| `--max-peer-items`, `--max-peer-bytes`, `--max-total-items`, `--max-total-bytes`, `--min-free-bytes`, `--max-relay-bytes` | see [Inbound spool limits](#inbound-spool-limits) | |
| `--station-conf FILE`, `--local-domains D,...`, `--accept-rcpt-domains D,...\|*`, `--peer-senders PEER=D+D,...` | see [Inbound delivery policy](#inbound-delivery-policy) | |
| `--omail-lab-keys DIR`, `--omail-wharf NAME` | see [Receiving](#receiving-lab) | lab mode only; unset |

At start, `station` logs one line with the settings it runs with, so the journal shows them without reading the unit or `/etc/default/oceanmail-ocp` (station #132):

```
[ocp-rs station 06:12:01] effective config: version=0.2.0 mycall=testa spool="/var/spool/oceanmail-ocp" tnc_port=8300 peers=testb,testc band=1 poll_s=30 pull_s=3600 max_item_bytes=off peer_auth=require lab_mode=off connect_attempts=3 state_db="/var/lib/oceanmail-station/station.db" approval_db=off
```

`peers` are the directories under `SPOOL/out` (`none` when there are none), `max_item_bytes=off` means no `--max-item-bytes`. `connect_attempts` is the number of connect tries a call makes: `--connect-attempts`, except that `0` still tries once and is logged as `1` (station #703). `state_db` and `approval_db` give the `--state-db` and `--approval-db` paths, quoted like `spool`, or `off` when not given (station #680). The line holds settings only: no link key, key file or message content.

Every session it runs is two-way when the peer speaks 0.2 or later: queued items go out, and the peer's offered items are pulled into `SPOOL/in`.

**`enqueue`** takes positional arguments only (Postfix expands `${recipient}` to one argument each). It queues the item atomically (a `.NAME.tmp` file, then a rename) and exits 75 (tempfail) on any I/O error.

**Item size limits (station #640).** The owner ruled on 2026-12-11 (#344): a 64 KiB default item, 64-256 KiB accepted with a warning, 256 KiB the maximum over radio, and anything larger Internet-only. All three are named defaults in one place in `oceanmail-ocp.rs` (`ITEM_DEFAULT_BYTES`, `ITEM_WARN_ABOVE_BYTES`, `ITEM_RADIO_MAX_BYTES`), in bytes as queued (after compression, the unit of `--max-item-bytes`). `enqueue` applies them at admission, and two settings in `/etc/default/oceanmail-ocp` tune them. `enqueue` reads the file itself, because Postfix's pipe runs it without the service's environment.

| Setting | Unset or empty | `0` | Over it |
|---|---|---|---|
| `OCP_ENQUEUE_WARN_ITEM_BYTES` | 65536 (64 KiB) | no warning | queued, with a `size_warning` record |
| `OCP_ENQUEUE_MAX_ITEM_BYTES` (station #135) | 262144 (256 KiB) | no limit | Internet-only: not queued, bounced, with an `internet_only` record |

Set `OCP_ENQUEUE_MAX_ITEM_BYTES` no larger than the smallest `--max-item-bytes` your peers use. Each record goes to `SPOOL/state/item-size.jsonl`, with `evidence`, `peer`, `sender`, `rcpts`, `item_bytes`, `limit_bytes`, the Postfix `queue_id` and the `message_id` when known, and `ts`. Postfix logs a pipe's output only when it fails, so the record is where a warning shows. A record that cannot be written is logged on stderr and never changes what happens to the mail. The Station has no Internet path of its own yet: an Internet-only item bounces to its sender, who can send it another way. The exit codes tell Postfix what to do:

| Case | Exit | Postfix |
|---|---|---|
| Item larger than the radio maximum | 69 (unavailable), output starting `5.3.4` | bounces to the sender with 5.3.4 (pipe(8) takes an enhanced status code at the start of the output over the exit code; sender-mail-status "Too large"), with `message too large for radio (OCP peer PEER): N bytes as an OCP item, radio maximum M; Internet-only` |
| Item larger than the warning size, within the radio maximum | 0 | queued; the warning is in `item-size.jsonl` |
| Bad value of either setting (not a whole number, including a trailing `# comment` on the line) or unreadable file | 75 (tempfail) | defers the mail until the setting is fixed |

The size check comes before the `SPOOL/out/PEER` check. The limit is the same for every peer, so an item over it bounces even when the peer is unknown. An unknown peer by itself defers (75). When ADR-022 sealing is built, the check moves after sealing and measures the sealed item.

**`send`** (one caller session): `--mycall A`, `--tnc-port P --peer B` or `--stdio`, `--state DIR` (custody in `DIR/custody-received.jsonl`), and either `--queue DIR --sent DIR` (offer every file in the queue, move those with custody to `--sent`) or `--from-store DIR` (a relay: offer every verified item in the store, which keeps them; ocp-draft §5). Also `--sealing 0|1` (default `0`), `--guard-s N` (default `900`), `--connect-attempts N` (default `3`). 0.2: `--inbox DIR` wants every item the responder offers back and stores it there (custody in `custody-given.jsonl`); without it the responder's offer is read but nothing is wanted. Exit codes: 0 every item got custody, 1 some did not, 2 link broke, guard or protocol error, 3 no session, 5 ERROR exchange (version, sealing, band), 6 preempted by the Station's scheduler (station #667: not a failure; partial items are kept and resume next call). `send` itself is never preempted; the `station` daemon logs the same codes as `call PEER: rc=N`.

**`recv`** (one responder session on stdin/stdout) and **`listen`** (forever, `--tnc-port P`): `--store DIR`, `--station NAME`, `--sealing 0|1` (default `0`), `--accept-bands 1,...` (default: the HELLO band), `--guard-s N` (default `900`). Custody given goes to `DIR/../custody-given.jsonl`. 0.2: `--outbox DIR --outbox-sent DIR2` offers every file in DIR back to the caller and moves those with custody to DIR2.

### Spool layout

`station` creates these under `--spool` (the packaged spool is `/var/spool/oceanmail/ocp`):

| Path | What |
|---|---|
| `out/PEER/` | items queued for PEER by `enqueue`; a directory here is what makes PEER a known peer. `.NAME.tmp` is an `enqueue` write in progress |
| `in/` | items pulled or received, and partial items being resumed (the item store) |
| `delivered/` | hand-off markers per fingerprint: `<fp>` (done), `<fp>.handed`, `<fp>.pending`, `<fp>.rejected` (set aside), `<fp>.from` (sending peer) and `<fp>.offered` (`PEER SIZE`); see [Inbound delivery policy](#inbound-delivery-policy) and [Inbound spool limits](#inbound-spool-limits) |
| `state/` | the JSON-lines evidence logs in [Station spool evidence records](#station-spool-evidence-records) |

## Daemon switch

| Variable | Default | Meaning |
|---|---|---|
| `OCEANMAIL_OCP` | `off` | `off` or `responder` |
| `OCEANMAIL_OCP_MYCALL` | none | required when on |
| `OCEANMAIL_OCP_SEALING` | none | `0`/`1`, required when on; never defaulted (fixed deployment setting) |
| `OCEANMAIL_OCP_TNC_PORT` | `8300` | Mercury TNC control port (data = +1) |
| `OCEANMAIL_OCP_STORE` | `<state dir>/ocp-store` | item store |
| `OCEANMAIL_OCP_BAND` | `1` | band in our HELLO |
| `OCEANMAIL_OCP_ACCEPT_BANDS` | the HELLO band | comma list |
| `OCEANMAIL_OCP_GUARD_SECONDS` | `900` | idle guard |
| `OCEANMAIL_OCP_MAX_ITEM_BYTES` | none | largest item taken into the store; a larger one not already held gets `CUSTODY 2`. Not the ADR-016 network size limits, which are set later from measurement |
| `OCEANMAIL_OCP_PEER_AUTH` | `prefer` | `off`, `prefer` or `require` ([Peer authentication](#peer-authentication-adr-026)); with OCP on and lab mode off only `require` starts |
| `OCEANMAIL_OCP_LAB` | `0` | `1` = lab mode; needed for `OCEANMAIL_OCP_LAB_KEYS` |
| `OCEANMAIL_OCP_LAB_KEYS` | none | lab link-key directory; set without lab mode, startup fails |

A bad value fails startup. With `responder`, items that get custody are **held in the store, not delivered** to any mailbox: the hand-off from OCP store to mail delivery, and what feeds the caller side's queue, are not decided yet. Mercury serves one TNC client, so do not run the in-daemon responder and `oceanmail-ocp.service` on the same modem.

## Peer authentication (ADR-026)

Station #311 (slice 3 of #208) adds the `peer_auth` setting, lab link keys and the `peer_auth` field in custody records. Station #310 (slice 2) puts OCP 0.3 in the session, with the byte layout from the project `ocp-draft` §9: the HELLO carries `key_id`, an ephemeral key and the KK handshake tag, and every later message except ERROR carries a 16-byte tag.

| `peer_auth` | Session |
|---|---|
| `off` | 0.3 not listed: no ephemeral sent, no check, 0.1/0.2 marked `unauthenticated` (lab and simulator only) |
| `prefer` (default) | authenticate when both HELLOs list 0.3, else 0.2 marked `unauthenticated`; lab mail only |
| `require` | a session that does not authenticate is refused |

A side lists 0.3 only with link keys and `peer_auth` not `off`; a caller also needs `CallerConfig::peer` (the Station it calls) and a valid key for it.

**Key-pinned refusal under `prefer` (owner-confirmed Q40, ADR-026 §4).** A side that lists 0.3 and holds a valid link key for the peer also refuses a session negotiated below 0.3, on every band. It answers with `ERROR 1`, nothing moves, and items stay queued. The caller pins to the Station it calls. The responder pins to `ResponderConfig::peer` when set (the Station sets it to the caller's callsign), otherwise to the HELLO's station. This closes the downgrade where an on-path relay strips 0.3 from both HELLOs. The wire reason is generic (`peer_auth prefer: peer must authenticate (0.3)`), so a peer that has not authenticated cannot learn which keys this Station holds. The refusing side's own report and log add the `<station>.pub` file, so a key left for a peer that no longer runs 0.3 can be removed. A peer with no key held, or only an expired one, still gets an unauthenticated 0.2 session under `prefer`. So does a side that does not list 0.3 itself (`off`, no keys, or a version cap below 0.3).

Under `require` a negotiated version below 0.3 is answered with `ERROR 1` (`peer_auth require: peer does not authenticate`) and the session closes, right after the version check and before the sealing and band checks. Nothing moves: the caller's items stay queued with no custody. At 0.3, both HELLOs listing 0.3 with one lacking the handshake fields, or any handshake or message tag that does not verify, is `ERROR 5`; an unknown or expired peer key (or a responder HELLO that names another Station or key id than the caller looked up) is `ERROR 6`. Nothing is retried in that session. The responder records `authenticated` only once the caller's first tagged message verifies, and makes no durable change for the OFFER before then. A replayed HELLO and OFFER stores nothing and records no metadata. It is still answered: `CUSTODY` for items already held, read-only, plus refusals and `WANT`. Those records reach the report's `custody_given` only once the OFFER is authenticated, so the Station appends nothing to `custody-given.jsonl` for a replay. An `Admit` callback is asked before authentication (the `WANT` depends on it), so whatever it persists must wait until the report says `authenticated`. `ResponderConfig::peer` binds authentication to the station being served: at 0.3 a HELLO naming another station gets `ERROR 6`. `oceanmail-ocp station` sets it to the caller's TNC callsign, which picks the outbox and the records. The Station's admission records (`delivered/<fp>.offered` and `inbound-refused.jsonl`) are held until the session ends and written only if it ran below 0.3 or authenticated; a 0.3 session that never authenticated writes neither, and logs one line saying how many it dropped, or nothing when there was nothing to drop, as for a session that ended before its OFFER (station #377, `admission_records_wait_for_0_3_authentication`; station #395). Because the `.offered` records are written only when the session ends, a crash after an item is admitted and before the session ends leaves its partial without one. Until the next offer of that item, the partial then counts at its current length rather than its offered size, and it counts against no peer's item and byte limits (only the totals), since the peers come from `.offered` records and custody givers.

The lab subcommands run 0.3 (station #381): `--max-version` defaults to 0.3, and `send` passes `--peer` (optional with `--stdio`) as `CallerConfig::peer`. 0.3 is listed only with `--lab-keys`, `--peer-auth` not `off`, and for `send` a valid key for `--peer` in the directory, so without keys a session is the 0.2 of before. When a side with keys does not get 0.3, it logs one line saying so: under `prefer` the session ran unauthenticated at 0.2, unless that side holds a valid key for the peer (Q40 above), and under `require` it was refused with `ERROR 1` (`tests/ocp_cli_v03.rs`). `oceanmail-ocp station` refuses lab keys, so the mail path stays at 0.2 until the Server key directory exists.

CLI: `--peer-auth off|prefer|require` on `send`, `recv`, `listen` and `station`. Daemon: `OCEANMAIL_OCP_PEER_AUTH`. A bad value fails startup. The default stays `prefer` until the S0 cost run (#312).

The daemon's responder starts outside lab mode only with `require` (station #340, ADR-026 §4: `off` is lab and simulator only, `prefer` lab mail only). With `OCEANMAIL_OCP=responder` and `OCEANMAIL_OCP_LAB` unset or `0`, a policy of `off` or `prefer`, the default included, fails startup with an error naming the setting. In lab mode (`OCEANMAIL_OCP_LAB=1`) all three start. `oceanmail-ocp station`, the packaged mail path, follows the same rule (station #278, the station half of #340), but its lab switch is the Station-wide `OCEANMAIL_LAB_MODE=1` (#188), not the daemon responder's `OCEANMAIL_OCP_LAB`: with `OCEANMAIL_LAB_MODE` unset, `--peer-auth off` or `prefer`, the command-line default included, exits before any spool or TNC work with `--peer-auth <policy>: outside lab mode the Station needs require (ADR-026 §4)`. It refuses rather than running as `require`, like the daemon, so a policy the operator did not choose never runs silently. With `OCEANMAIL_LAB_MODE=1` all three start; any other value of that variable fails start-up, as in the Station daemon (#188). The packaged `oceanmail-ocp.service` passes `--peer-auth ${OCP_PEER_AUTH}`, shipped as `require` and documented in `/etc/default/oceanmail-ocp`, and `ci-install-smoke.sh` fails if the shipped unit and defaults would run below `require` (`tests/ocp_station_peer_auth.rs`). `station` still refuses lab keys and there is no other link-key source yet, so `require` refuses every session: a packaged Station outside lab mode moves no OCP mail until non-lab link keys exist. The packaged mail e2e sets lab mode and `prefer`.

### Lab link keys

Primary's ruling (squad-ops #24): each lab run makes throwaway link keys on the machine that uses them. They are never committed, and Station refuses them outside lab mode. The operator steps, file formats, expiry and log lines are in [Link keys (lab)](#link-keys-lab).

### `peer_auth` in custody records

Every custody record in `custody-received.jsonl` and `custody-given.jsonl` (Station mode and the lab subcommands) carries `peer_auth`: `authenticated(<key id>)` or `unauthenticated` (ADR-026 §6). Records written before station #311 have no field and read as `unauthenticated`, as does a value that does not parse (`PeerAuthStatus::from_record`). Status text follows ADR-026 §6 (`PeerAuthStatus::custody_accepted_by`): "custody accepted by WKRP (authenticated)" or "custody accepted by a peer claiming WKRP (not authenticated)". The status API's evidence trail shows `peer_auth` and this wording on each custody record, by direction and status (station #277, [STATION_STATUS_API.md](STATION_STATUS_API.md)).

### Known limits at 0.3 (threat notes)

[ADR-026](https://github.com/OceanMail/oceanmail-project/blob/main/docs/decisions/ADR-026-ocp-peer-station-authentication.md) option B accepts two limits on purpose. They are not bugs. Both were noted in the crypto review of [station #367](https://github.com/OceanMail/oceanmail-station/pull/367), which put the 0.3 HELLO and tags in the session, and are tracked in station #376.

- **Anyone on the channel can end a 0.3 session with a forged ERROR.** ERROR carries no tag ([ocp-draft §9.4](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md#94-tags-and-errors)), so a third station that can transmit on the frequency can send one, and the session ends. Nothing durable comes of it: a receiver never records custody from an ERROR, custody settled earlier in the session stays settled, and every item without `CUSTODY 0` stays queued for the next call. It is accepted because a side may need to send ERROR before it has `Split()` keys, and because ending a session is something jamming the frequency can do anyway. A tag on ERROR would not stop a jammer.
- **A replayed caller HELLO and OFFER gets the responder's first flight.** KK message 1 has no replay protection (Noise §7.7; ADR-026 §2), so a recorded first flight passes the handshake tag. The responder answers with its HELLO, `CUSTODY` for items it already holds complete (read-only), refusals, `WANT` and its own OFFER. That is metadata: which fingerprints the responder holds, and the sizes, bands and flags of what it offers back. All of it crosses the air in clear text in every session anyway, because OCP does not encrypt (ADR-009). No content moves: the responder sends no ITEM, and stores or records nothing for the OFFER, until the caller's first tagged message verifies. A replayer cannot produce that message, so the session ends there. ADR-026 §2 rejected the alternative, holding the OFFER for one more turnaround, because it costs seconds per session on HF. Tests: `replayed_message_1_fails_at_first_transport_message` (`ocp/src/auth.rs`), `v0_3_replayed_hello_offer_changes_nothing_durable` and `v0_3_injected_replayed_reordered_and_reflected_messages_end_the_session` (`ocp/src/tests.rs`).

### A cut ITEM costs up to one ITEM message at 0.3 (station #556)

At 0.3 a receiver checks an ITEM's tag before any of its bytes reach durable storage, so an ITEM is read whole ([ocp-draft §9](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/ocp-draft.md)). When the link drops inside an ITEM, the bytes of that ITEM already received are dropped. The resume starts at the last whole ITEM and sends them again. At 0.2 the receiver stores a cut ITEM's bytes as they arrive, and the resume starts right after them. So a cut costs at most one ITEM message at 0.3 (`wire::ITEM_CHUNK`, 8 KiB, less one byte), and nothing at 0.2. On an item smaller than one ITEM message, it starts again from 0. The S0 runs on #542 measured 1560 to 6601 bytes per cut. The tag is what bounds this cost. Smaller ITEM messages would lose less per cut, but each one costs 16 bytes of tag: about 0.8% at 2 KiB, against about 0.2% at 8 KiB. The ITEM size is a protocol choice and is not changed here. In S0, `ocp_rx.resent_item_bytes` counts these bytes as re-sent (`resent_after_cut_bytes`, lab/s0-sim/README.md).

## Link keys (lab)

The operator page for OCP 0.3 link keys until the Server-signed key directory exists (server #21, no wire change when it does). Each statement names the test that shows it: `cargo test -p oceanmail-ocp <name>` for the `ocp` crate, `cargo test --bin oceanmail-ocp <name>` for the CLI's own tests, and `cargo test --test ocp_cli_v03 <name>` for the two-CLI session test.

Analogy: before the harbour office prints call sign cards, each boat in a practice run writes its own card, hands copies round, and throws them away after the run.

### Where the directory lives

- One directory per Station, named with `--lab-keys DIR` on `send`, `recv` and `listen`, or `OCEANMAIL_OCP_LAB_KEYS` with `OCEANMAIL_OCP_LAB=1` for the daemon. These are lab mode. Outside lab mode, the keys are refused: `oceanmail-ocp station` refuses `--lab-keys`, and the daemon fails startup if `OCEANMAIL_OCP_LAB_KEYS` is set without `OCEANMAIL_OCP_LAB=1` (`refused_outside_lab_mode`, `station_peer_auth_and_no_lab_keys`, `config_peer_auth_and_lab_keys`).
- The directory is made if it does not exist. Keep it outside the repository and in a per-user location (for example `~/ocp-lab/<station>`): on Windows the secret file's permissions are not checked, so the directory's own access rights are the only protection.

### Files and modes

```text
<station>.pub                         <station>.secret (mode 0600)
oceanmail-ocp lab link key 1          oceanmail-ocp lab link secret 1
station WKRP                          station WKRP
key_id lab-<16 hex>                   secret <64 hex>
public <64 hex>
not_after <unix seconds>
```

- `<station>.secret` is our own secret half, written first, mode 0600. On Unix one that group or others can read (any of the bits `0o077`) is refused, and the error names the file and the `chmod 600 -- '<path>'` that fixes it, quoted for a POSIX shell so that a space, a single quote or a leading `-` in the path is safe; a path that is not UTF-8 gets no command (`secret_file_mode_is_checked`, `the_suggested_chmod_names_exactly_the_file`, station #865). The secret never appears in logs, errors or `Debug` output (`secret_never_in_debug_or_errors`).
- `<station>.pub` is our published half. Every other `*.pub` in the directory is a peer's published key.
- `key_id` is `lab-` and the first 8 bytes of SHA-256 over the public key, in hex. A file whose `key_id` does not match its key, whose name does not match its `station`, or that does not parse fails startup (`bad_peer_files_are_errors`). Station names are letters, digits, `-` and `_` (`station_names_are_file_safe`).
- `not_after` is one week after the key was made. An expired peer key counts as unknown: the session ends with `ERROR 6` (`peers_are_found_and_expiry_is_checked`, `v0_3_unknown_or_expired_peer_key`).
- Key files are written to a temp file (`NAME.pub.tmp.<pid>.<n>`), synced and hard-linked into place, so a write that fails part way leaves no empty or truncated `.pub` or `.secret`, and a key file is never replaced, even by a second start at the same moment (`lab_key_writes_leave_no_partial_key_file`, `simultaneous_first_starts_keep_one_whole_key`). A temp file left by a crash is never read and can be deleted.
- A `.pub` may hold several key records for its Station, for a rotation (below).

### Make a lab pair

`lab-keygen` makes a pair without starting a Station (station #339). It runs only with `OCEANMAIL_OCP_LAB=1`, prints the public entry for the peers and never the secret, and refuses if `DIR/STATION.secret` already exists, or if `DIR/STATION.pub` is there without its secret. A Station start refuses that too, before writing anything, so move the `.pub` aside first (`keygen_is_lab_only_never_replaces_and_returns_only_the_public_entry`; two Stations set up this way authenticate in `two_stations_set_up_with_keygen_authenticate`):

```sh
OCEANMAIL_OCP_LAB=1 cargo run -p oceanmail-ocp --example lab-keygen -- ~/ocp-lab/N0 N0
OCEANMAIL_OCP_LAB=1 cargo run -p oceanmail-ocp --example lab-keygen -- ~/ocp-lab/N1 N1
cp ~/ocp-lab/N0/N0.pub ~/ocp-lab/N1/
cp ~/ocp-lab/N1/N1.pub ~/ocp-lab/N0/
ls -l ~/ocp-lab/N0      # N0.pub, N0.secret (-rw-------), N1.pub
```

A lab subcommand also makes the pair the first time it opens the directory, and reloads the same key after that (`generates_once_and_reloads_the_same_key`). With an empty queue, `send --stdio` makes the pair and exits 0 without calling anyone:

```sh
mkdir -p ~/ocp-lab/empty
oceanmail-ocp send --stdio --mycall N0 --lab-keys ~/ocp-lab/N0 \
  --queue ~/ocp-lab/empty --sent ~/ocp-lab/sent --state ~/ocp-lab/state
```

On two machines, make each pair on its own machine and copy only the `.pub` files across. Never copy a `.secret`.

### Run a 0.3 session

A session runs at 0.3 when both HELLOs list it. A side lists 0.3 only with link keys and `peer_auth` not `off`; a caller also needs the Station it calls (`CallerConfig::peer`) and a valid key for it. Both sides then end `authenticated(<key id>)` (`v0_3_session_authenticates_both_ways`).

The lab subcommands run 0.3 by default (station #381). Give both sides `--lab-keys` and the caller `--peer`; over the Mercury TNC:

```sh
# N1, the responder
oceanmail-ocp listen --tnc-port 8300 --station N1 --store ~/ocp-lab/n1-store \
  --lab-keys ~/ocp-lab/N1
# N0, the caller
oceanmail-ocp send --tnc-port 8300 --peer N1 --mycall N0 --lab-keys ~/ocp-lab/N0 \
  --queue ~/ocp-lab/queue --sent ~/ocp-lab/sent --state ~/ocp-lab/state
```

Each side's custody records then say `authenticated(lab-…)` (`two_clis_with_lab_keys_run_an_authenticated_0_3_session`, which joins `send --stdio` and `recv` with pipes instead of a TNC). Without keys on one side the session runs at 0.2 and the side with keys logs why, unless it holds a valid key for the peer, which makes it refuse under `prefer` too (Q40); under `require` a side without keys is refused (the other tests in `tests/ocp_cli_v03.rs`). The session tests and the fixed-key transcripts run without a TNC:

```sh
cargo test -p oceanmail-ocp v0_3_                     # whole 0.3 sessions, good and tampered
cargo test -p oceanmail-ocp ocp_0_3_session_vectors   # fixed-key transcripts (station #338)
cargo test --test ocp_cli_v03                         # the CLI cases above
```

### Expiry and a missing `.pub`

Our own key is checked every time the directory is opened:

| Finds | Does | Test |
|---|---|---|
| Own key past `not_after` | Renames the pair to `NAME.pub.expired-<date>` and `NAME.secret.expired-<date>` (UTC date; `.2`, `.3` if taken), makes a fresh pair, and logs line 1 below. Copy the new `NAME.pub` to the peers. | `own_lab_key_past_not_after_is_remade`, `own_lab_key_expiry_same_day_and_no_secret_in_errors` |
| `NAME.secret` alone, next to a `NAME.pub.expired-<date>` with the same key (a crash between the two renames) | Finishes moving the secret aside, makes a fresh pair, logs line 3. | `own_lab_key_retire_interrupted_between_renames_is_finished` |
| `NAME.secret` alone otherwise (the `.pub` write failed or the file was removed) | Rebuilds `NAME.pub` from the secret, with `not_after` one week after the secret file's modification time (when the secret was made, unless the directory was copied without keeping modification times), and logs line 2. | `missing_own_pub_is_rebuilt_from_the_secret` |
| `NAME.pub` that does not match `NAME.secret` | Refuses to start, naming the file. | `mismatched_own_pub_is_still_refused` |
| No `NAME.secret` and no `NAME.pub` | Makes a fresh pair, no log line. | `generates_once_and_reloads_the_same_key` |
| `NAME.pub` without `NAME.secret` | Refuses to start before writing anything (`NAME.pub: exists without NAME.secret; a lab key is never replaced`). Move the `.pub` aside first. | `keygen_is_lab_only_never_replaces_and_returns_only_the_public_entry` |

**Why remake an expired key instead of refusing to start:** lab keys are throwaway and load only in lab mode, so refusing would only add a delete-and-restart step. Without either, a lab Station running for more than a week would present a key every peer rejects as `unknown peer key (expired)`. The old pair is kept so a run can still be checked against it.

### Log lines

All on stderr, one line each, never with the secret. In line 1 the first date is the old key's `not_after` and the file name carries the date it was moved aside:

```text
1  OCP lab link key for N0 expired 2026-12-19: kept as DIR/N0.secret.expired-2026-12-20; new key lab-<16 hex> valid until 2026-12-27 (copy N0.pub to the peers)
2  OCP lab link key for N0: DIR/N0.pub was missing, rebuilt from DIR/N0.secret (key lab-<16 hex>, valid until 2026-12-19)
3  OCP lab link key for N0: finished retiring the expired key interrupted after DIR/N0.pub.expired-2026-12-19: secret kept as DIR/N0.secret.expired-2026-12-19
```

A session that fails on keys says so in its end reason and in the custody records' `peer_auth`: `ERROR 6` for an unknown or expired peer key, `ERROR 5` for a handshake or tag that does not verify ([Peer authentication](#peer-authentication-adr-026)).

### Rotation

A `NAME.pub` may list several key records for its Station, one after the other, each starting with the magic line (station #336). During a rotation a Station publishes its old and new keys this way:

- A responder looks the caller's key up by the `key_id` in its HELLO, so either key authenticates while it is valid.
- A caller uses the peer's key that stays valid longest, which is the new one during an overlap. A Station still presenting its old key to such a caller gets `ERROR 6`. So switch to the new key before the peers do: between the Station switching its secret and the peers getting the new file, calls to it fail.
- An expired key counts as unknown. Under `require` that ends the session with `ERROR 6` and the item stays queued. Under `prefer` it does the same when the peer sent 0.3, and a peer offering no 0.3 is refused with `ERROR 1` while another valid key for it is held (Q40), so an expired key is never a way round authentication (`rotation_expired_key_under_prefer_moves_nothing`).
- Two records with the same `key_id`, text before the first record, or a record naming another Station are refused.

There is no tool for a two-record file yet: the remake at expiry writes a single record, so a rotation file is put together by hand (append the new `.pub` record to the old one).

## OMail objects (lab)

`ocp/src/omail.rs` (station #656, slice 1 of #210) encodes and decodes an OMail object 0.1.0 of kind `mail`, following the PROPOSED [OMail object spec](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/omail-object.md) §3 to §5 and §9 with the rulings on OceanMail/oceanmail-project#163. It is lab code. The Station opens and holds inbound ones in lab mode only ([below](#receiving-lab)); nothing sends them yet. The spec may change, and the format may change with it, without migration (no backwards compatibility before 1.0).

- **Layout.** A CBOR array: `[ [0, 1], "mail", outer, inner ]`.
  - The outer map holds only `band`, `class` and `dest`. Band 0 is Emergency and Band 2 is Ordinary, and the two must agree.
  - The inner map holds `msg_id`, `created`, `from`, `to`, `cc`, `components`, `body`, `compression` and, if there is one, `rfc_message_id`.
  - `created` is inner (OPEN-5).
  - `msg_id` is the origin Station's Grid name and 16 random bytes (OPEN-7).
  - An address is `[0, "mailbox@station"]` for Grid or `[1, "mailbox@domain"]` for Internet.
  - The module comment has the full layout.
- **Deterministic.** Definite lengths, shortest-form integers and lengths, and map keys sorted by their encoded bytes (RFC 8949 §4.2.1). The same object gives the same bytes, so the same fingerprint. The CBOR subset is written out in the module, so no CBOR crate is added.
- **Strict decode.** `decode` refuses, each with a named `OmailError`:
  - an unknown MAJOR.MINOR or kind;
  - a duplicate, unsorted, unknown or missing key;
  - a non-shortest or indefinite length;
  - a tag, float, simple value or negative integer;
  - text that is not UTF-8;
  - trailing bytes;
  - a `bcc` key, by name: Bcc goes in a separate Wharf-only object (R4).

  So every accepted object encodes back to exactly its bytes. `decline` is not a kind (OPEN-1). `notice` and `receipt` are named but not decoded yet. Over their format-level caps (OPEN-13: `MAX_NOTICE_BYTES` 4 KiB, `MAX_RECEIPT_BYTES` 1 KiB) they are refused before the rest of the object is read. A `mail` object over `MAX_MAIL_OBJECT_BYTES` (33 MiB: the largest xz body plus 1 MiB) is refused the same way, and `encode` never writes one (#792 review N1). The OCP layer still applies its own item limit first.
- **Band 2 is always sealed.** The plain `encode` and `decode` take Band 0 (Emergency) only and refuse an Ordinary object with `MustBeSealed` (ADR-009, S1). Band 2 goes through `seal` (below). Band 0 is not signed yet: the spec signs unsealed objects too (§3), which needs its own layout and is left to a later slice.
- **Body.** The RFC 5322 message (R7), xz-compressed as in stage C (OPEN-8). `MailInner::message` decompresses it under `MAX_MAIL_BYTES` (32 MiB) within the 96 MiB `XZ_DECODER_MEMLIMIT`, the stage C limits. More than that is `BodyTooLarge`, never a truncated message.
- **Evidence.** Unit tests in `omail.rs` cover round trips, every refusal, and 20,000 fixed mutations. The `omail` fuzz target runs in `ocp-fuzz.yml`. STATIC / UNIT evidence only.

### Sealing (lab)

`ocp/src/seal.rs` (station #657, slice 2 of #210) seals and opens the inner map of a Band 2 `mail` object as ADR-022 version 1 defines it. Lab keys only (S1, ruling R5); nothing in the Station sends sealed objects yet (slices 4 to 6, #659 to #661).

- **Layout.** `[ [0, 1], "mail", outer, sealed ]`, with `sealed` a map of `ct`, `kc`, `nonce`, `sig`, `signer` and `wraps`; each wrap is `[kid, enc, wct]`. The module comment has the sizes. The map inside the seal is the plain inner map, byte for byte.
- **Payload.** ChaCha20-Poly1305 under a random 256-bit content key and a random 96-bit nonce. The associated data is the encoded `version`, `kind` and `outer` (the "header").
- **Wraps.** RFC 9180 HPKE base mode, DHKEM(X25519, HKDF-SHA256) / HKDF-SHA256 / ChaCha20-Poly1305: one single-shot seal of the content key per recipient, info `OceanMail omail-object 0.1 content key`, associated data the header. Sorted by key id, none repeated, 1 to 64. HPKE's labelled HKDF steps are written out over `auth`'s HMAC, as `auth` does for Noise, so no HPKE or HKDF crate is added; a unit test checks them against RFC 9180 A.2.1, which is this suite.
- **Key commitment** (station #803). `kc` is SHA-256 over the label `OceanMail omail-object 0.1 key commitment\0` and the content key. ChaCha20-Poly1305 alone does not commit to its key, so a dishonest sender could make one signed object that shows each recipient a different message; with `kc` at most one content key opens an object.
- **Signature.** Ed25519 (`ed25519-dalek` 3, the Station crate's major, so `Cargo.lock` keeps one version) over a context string, the header and the sealed map without `sig`. It covers `version`, `kind`, `outer`, every wrap, the key commitment, the nonce, the signer key id and the ciphertext; `created` is inside the ciphertext (OPEN-5). The payload and the wraps are bound to the header as well, so even the signer cannot move a sealed payload to another `dest` without sealing it again.
- **Key ids.** The first 8 bytes of SHA-256 over a label and the public key, one label for encryption keys and one for signing keys. The signer key id is in the clear (D4 (2)).
- **Opening.** `open(bytes, our_key, signer_lookup)` checks, in order and each with its own `SealError`, before any plaintext is used: the form and caps (`Format`), a signer key id the lookup knows (`UnknownSigner`), the signature (`BadSignature`: a changed `dest`, `band`, wrap, nonce or ciphertext byte lands here), a wrap for our key id (`NotSealedToUs`), the wrap (`WrapDidNotOpen`), the key commitment (`KeyCommitmentMismatch`), the payload (`PayloadDidNotOpen`). Then the inner map is read as strictly as a plain one, `bcc` included. An all-zero X25519 result is `LowOrderKey` (RFC 9180 §7.1.4).
- **No Wharf-only section.** Bcc travels in a separate Wharf-only object (ruling R4), so nothing in the shared object is Wharf-only.
- **Overhead,** measured on the test object (ADR-022 asked for a measurement): 94 bytes a recipient, plus 172 bytes for an inner map of 256 to 65,535 bytes (sealed map keys and head, the ciphertext's head and tag, key commitment, nonce, signer key id, signature). A message to the Wharf and one known boat adds 360 bytes.
- **Reference vectors.** `ocp/tests/vectors/omail-0.1-sealed.hex`: the public keys and key ids for labelled secrets, one sealed object (S1) with its plaintext inner map, and two tampered copies (S2 `dest`, S3 a ciphertext bit) that fail the signature. `vectors_file_is_what_the_sealer_makes` regenerates the file (`OCP_WRITE_VECTORS=1` rewrites it), and `vectors_open_as_documented` opens it from the file and the labels alone. Another implementation can check against them.
- **Lab keys.** `keydir::OmailLabKeys::open(dir, station, LabMode::Lab)` makes and loads a Station's OMail keys: `NAME.omail-enc` and `NAME.omail-enc-secret` (X25519), `NAME.omail-sign` and `NAME.omail-sign-secret` (Ed25519), secrets mode 0600, never the ADR-026 link key, and they share a lab key directory with it. Every other Station's `*.omail-enc` and `*.omail-sign` there are its peers. `LabMode::NotLab` is refused before anything is read or written. They have no `not_after` and no rotation: an object sealed to a key must still open later, and the Wharf-signed directory of ADR-029 will set the real rules.
- **Evidence.** Unit tests in `seal.rs` and `keydir.rs`; the `omail_sealed` fuzz target runs in `ocp-fuzz.yml`. A crypto review is #657 criterion 5. STATIC / UNIT evidence only.

### Receiving (lab)

`oceanmail-ocp station` gives an inbound item that is an OMail object to the Station object store, `src/object_store.rs` (station #658, slice 3 of #210), never to `sendmail`. Stage C items (`OCEANMAIL-MAIL 1` and `2`) go to Postfix as before.

| Option | Meaning |
|---|---|
| `--omail-lab-keys DIR` | Lab key directory with this Station's OMail keys and its peers' published ones, read once at start. Refused outside lab mode. The Station's Grid name is its local mail domain (it needs exactly one), and its key name is the first label of that: `kslw` for `kslw.oceanmail.fyi`. Missing keys of its own are made. |
| `--omail-wharf NAME` | The key name that may sign mail from anyone. |

Without `--omail-lab-keys`, an offered object is refused with `CUSTODY 2`, as any item that is not mail, and the sender keeps it. (One already in the store is set aside: `OMail object, and this Station has no OMail keys`.) With it, the Station takes custody of an object like any item, and then takes these steps. One that fails is set aside with that reason, as in [Inbound delivery policy](#inbound-delivery-policy), and can be released the same way:

1. **Verify.** `seal::open`, with its own order and reasons; then `dest` must be this Station.
2. **The signer speaks for itself.** The signature proves which Station made the object, not that its `from` is true. So a Station's object must have a Grid `from` in its own name and a `msg_id` of its own. The Wharf's may carry anyone's, because Internet mail and copies of other Stations' mail come through it. Key `bddy` stands for `bddy.oceanmail.fyi` when this Station is `kslw.oceanmail.fyi`: the part after the first dot is shared.
3. **Unpack** the body, under `MAX_MAIL_BYTES`. A decoder out of memory is retried, not set aside. With so many recipients that the held file's first line (step 5) would pass 1 MiB, the longest that is read back, the reason is `too many recipients to hold`.
4. **Policy.** The sender rule is that of the Postfix path, on `from`. A recipient (`to` and `cc`) is taken when it is in a local domain and has no `%` or `!`. The others are the Wharf's to serve, so they are not recorded as dropped, and `--accept-rcpt-domains` does not count: the object store passes nothing on. With no recipient here, the reason is `no recipient on this Station`. Accounts that have left are left out and recorded as on the Postfix path.
5. **Hold.** The message goes to `SPOOL/objects/<message>-<fp>.msg`: one line of JSON (`fp`, `msg_id`, `signer`, `created`, `from`, `rcpts`), then the RFC 5322 message, in the clear, mode 0600 in a 0700 directory. The file is synced before it gets its name.

`state/objects.jsonl` then gets one record, `held` (with `rcpts`) or `duplicate` (with `held_fp`), and `delivered/<fp>` marks the item done. After a crash between these steps the next pass finds the held file and records it.

- **Duplicates** go by `msg_id` and recipient. The Wharf's copy of a message is another object with another fingerprint. A recipient who has the message already does not get it again; one who has not does, because a Bcc copy names only its own recipient and can reach the same boat as the `To` copy.
- **`held` is not delivery.** The message is in no mailbox until slice 4 (#659) puts it there, and nothing shows it to anyone yet. Custody is unchanged: `CUSTODY 0` still means that the item as received is in `SPOOL/in`. So [inbound spool limits](#inbound-spool-limits) still count it, for the peers that sent it, while its held file is there, `delivered/<fp>` or not; a duplicate, with no held file, no longer counts.
- **Evidence.** Unit tests in `object_store/tests.rs` and in `oceanmail-ocp.rs` (`omail_objects`, through `deliver_pending` with a fake `sendmail`). No radio, no simulator run: the lab sender is slice 5 (#660).

## Measurement (ADR-014 rule 6)

`run_matrix.py --arms c4,c4rs --ocp-bin target/release/oceanmail-ocp` runs arm C4 with the Python prototype and with this implementation (`arm_c4.py --impl rust`; `rust-caller` / `rust-responder` put Rust on one side only). First comparison, 2026-12-06, SIMULATOR, one hop: both completed every run on good/moderate × small/medium/attach (n=10 on good/small, n=3 elsewhere), and the airtime ranges overlap in every cell. One-seed differences are timing noise: Mercury's turn count changes from run to run.

## Reading small-object airtime in S0

S0 airtime for small objects (good/small) is sensitive to the sub-second phase of the session start. Mercury runs on its own internal timers, and the simulated fading is a fixed function of time for a given seed. An implementation that issues CONNECT a few hundred ms earlier or later therefore gets a different exchange pattern for that seed, but the same one every run. On CI runners this made Rust cost about 20 % more airtime than the Python prototype on good/small (median 31.0 vs 25.8 s/KB, n=10) with identical OCP bytes. Locally the order was reversed. `arm_c4.py --start-jitter-s N` (default off) adds a seeded random wait before each call. Use it when comparing implementations. Larger objects and drop runs showed no gap. Details are in PR #60.

Lab only: `OCEANMAIL_OCP_LAB_WRITE_DELAY_MS` (CLI, not the daemon) delays what a session writes to the TNC. 40 ms and 150 ms changed nothing in the runs above.

## Station mail items

`oceanmail-ocp enqueue` (the Postfix `ocp` transport) wraps each message as one OCP item. `oceanmail-station-setup` writes the transport as `argv=/usr/bin/oceanmail-ocp enqueue --queue-id ${queue_id} SPOOL $nexthop $sender $recipient`, and rewrites an older entry on every run (station #113). `enqueue` keeps Postfix's queue id (1-32 ASCII letters and digits) in `out/PEER/.NAME.qid`, which `read_queue` never offers, and it is copied with the enqueue time (`enqueued_at_unix`, from the item name) into the item's `custody-received.jsonl` records, whether this Station called the peer or the peer called and pulled the item (station #553: both paths write the same record); the file goes when the item moves to `sent/`. The queue id never goes over the air. A missing or malformed `--queue-id` queues the mail without it (logged). The header is plain text in both versions: the format line, `from <sender>`, one `rcpt <address>` per recipient, each ending in `\n`, then an empty line.

| Format line | After the empty line |
|---|---|
| `OCEANMAIL-MAIL 1` | the RFC 5322 message as received |
| `OCEANMAIL-MAIL 2` (station #111) | the same message as one xz stream: LZMA2 preset 9 with the extreme flag, CRC64 check. Every header is kept, so DKIM survives. |

- **Writing.** `enqueue` writes version 2 unless it is not smaller than version 1, and then writes version 1. This applies to tiny and incompressible messages. A message over 32 MiB also stays version 1, because the delivering Station refuses to decompress past that bound. liblzma is bundled and linked statically at a pinned version (`liblzma` crate, `static` feature) and runs single-threaded, so the same message gives the same bytes. Resumed transfers and fingerprints stay stable. If compression fails, the item is queued as version 1. Encoder memory (station #647): the LZMA2 dictionary is the message size, at least 4 KiB and at most preset 9's 64 MiB. A message up to 64 KiB needs about 2 MiB to compress and a 1 MiB message about 13 MiB, where the uncapped preset 9|extreme encoder reserved about 674 MiB for any message, enough to fail under a tight address-space limit and leave the mail uncompressed. A dictionary larger than the input finds no more matches, so the LZMA2 data and the stream length are unchanged. Only the block header's dictionary-size byte and its CRC32 differ, so a message compresses to different bytes than before #647 (a different `fp`) but decodes the same way, within the same 96 MiB decoder limit. The S0 Python model (`lab/s0-sim/corpus.py`) still uses the uncapped dictionary: its item sizes are the same.
- **Fingerprint.** `fp` and the queue file name cover the item bytes as queued and sent, which for version 2 means the compressed bytes (ocp-draft §2).
- **Relays.** Compression is end to end inside the item. Relays store and forward bytes, and only the delivering Station decompresses. Nothing changes on the wire, and HELLO does not negotiate a codec, so a sender cannot tell whether the delivering Station reads version 2 (see the upgrade order below).
- **Reading.** `deliver_pending`, the `handed_to_postfix` record and `message_id` read both versions. A version 2 message may decompress to at most 32 MiB. The Station has no configured mail size limit (`--max-item-bytes` caps item bytes on the link, not the message), so this is a fixed bound. The decoder also refuses streams that need more than 96 MiB of memory (preset 9 needs about 65 MiB). An item over either limit, or one that is not a single valid xz stream (truncated, failed check, bytes after the stream), is refused on the link (below). One already in the store is set aside: it stays there, gets one `set_aside` record and is never handed to Postfix. The decoder verifies the check the stream declares (CRC32, CRC64 or SHA-256). A stream that declares no check is accepted, and then only the xz and LZMA2 structure guards the message. `enqueue` always writes CRC64, and the item's `fp` covers the compressed bytes as sent.
- **Sealing.** Compression comes before sealing (ADR-009, ADR-014). Sealing (ADR-022) is not built yet. When it is, `enqueue` seals the compressed item, and the fingerprint covers the sealed bytes.
- **Not here.** The full OMail object (project #38 target B) and a zstd-with-dictionary comparison against xz on the S0 corpus are separate work.

**Unreadable items are refused on the link (station #270).** In `station` mode, once a received item is complete and its fingerprint verified, and before its custody is chosen, the Station reads it as `deliver_pending` would. An item it could never deliver gets `CUSTODY 2`: an unknown `OCEANMAIL-MAIL` version, a bad header, or a version 2 body that is not valid xz or is over a limit. Its bytes are dropped and no metadata or `.offered` record is kept, so the sender keeps the item and can retry or bounce it. This holds on both paths, answered and pulled. The refusal is logged and goes to `state/inbound-refused.jsonl` with the reason `not a mail item (...)`, after the same 0.3 authentication rule as the admission records. If the decoder runs out of memory, the item may still be fine, so it is stored as before and delivery retries it. The item moves in full before the check, because the check reads the whole item. Items held from before this change, and items received by `recv` or `listen`, are not checked on the link, and delivery still sets them aside. In the `ocp` crate this is `Inbox::checking` (`session::Check`). With no check set, the crate behaves as before.

**Upgrading to version 2 (station #226).** Version 2 is not backward compatible. A Station from before #111 reads only version 1: it sets a version 2 item aside with the reason `not a mail item (not an OCEANMAIL-MAIL 1 item)`, and its `delivered/<fp>.rejected` marker keeps the item aside after the Station is upgraded. There is no setting to turn compression off: a Station writes version 2 from the first message it queues after its upgrade.

- **Order.** Upgrade every Station that receives OCP mail before any Station that sends to it is upgraded. In a network where every Station both sends and receives, upgrade them all before mail flows again, or hold mail on the upgraded Stations (stop `oceanmail-ocp`) until the rest are upgraded. Mail queued before an upgrade stays version 1 and still delivers.
- **Recovery.** On a Station that set version 2 items aside before its upgrade, upgrade it first, then remove only those items' markers. The next pass checks each item again and hands it to Postfix. The earlier `set_aside` records stay in the log. With the packaged spool:

  ```sh
  cd /var/spool/oceanmail/ocp
  for m in delivered/*.rejected; do
    fp=${m#delivered/}; fp=${fp%.rejected}
    grep -qx 'not a mail item (not an OCEANMAIL-MAIL 1 item)' "$m" &&
      [ "$(head -n 1 "in/$fp")" = 'OCEANMAIL-MAIL 2' ] &&
      rm -- "$m"
  done
  ```

  An item that the upgraded Station cannot read either (over a limit, or not valid xz) is set aside again with a new `set_aside` record.

## Station spool evidence records

`oceanmail-ocp station --spool SPOOL` appends one JSON line per event. Paths below are relative to `SPOOL`, and each record has `ts`.

| File | Written by | Fields |
|---|---|---|
| `state/custody-received.jsonl` | per outbound item the peer answered: on our call (`call_peer`) or when the peer called and pulled it (`answer`, station #553) | `peer`, `name`, `fp`, `status`, `peer_auth`, optional `message_id`, optional `queue_id` and `enqueued_at_unix` (station #113) |
| `state/custody-given.jsonl` | caller path (`record_call`), per item pulled from the peer | `peer`, `fp`, `size`, `status`, `repeat`, `direction` (`pulled`), `peer_auth` |
| `state/custody-given.jsonl` (same file) | responder path (`record_answer`, via `ocp::append_custody_given`), per item a calling peer handed over | `peer`, `fp`, `size`, `status`, `repeat`, `impl`, `direction` (`answered`), `peer_auth` |
| `state/handed-to-postfix.jsonl` | `deliver_pending`, per item handed to Postfix | `fp`, `sender`, `rcpts`, `evidence` (`handed_to_postfix`), optional `message_id` |
| `state/relay-retention.jsonl` | [relay retention](#relay-retention-station-117), per relay copy deleted (station #117) | `event` (`deleted_unconfirmed` or `confirmed_at_wharf`), `peer`, `place` (`sent` or `out`), `name`, `fp`, `bytes`, `enqueued_at_unix`, `at_unix`, `handed_off`, optional `message_id` |
| `state/handoff-exceptions.jsonl` | `deliver_pending`, per item set aside | `fp`, `evidence` (`set_aside`), `reason` |
| `state/handoff-exceptions.jsonl` (same file) | `deliver_pending`, per distinct `sendmail` error for an item | `fp`, `evidence` (`handoff_failed`), `error` |
| `state/handoff-exceptions.jsonl` (same file) | `deliver_pending`, when a hand-off has no known outcome | `fp`, `evidence` (`handoff_in_doubt`), optional `error` |
| `state/handoff-exceptions.jsonl` (same file) | `deliver_pending`, per item with recipients that are left out of the hand-off | `fp`, `evidence` (`recipients_dropped`), `rcpts` (the ones left out), `reason` |
| `state/inbound-refused.jsonl` | both paths, per offered item refused for an [inbound spool limit](#inbound-spool-limits), and per received item refused as unreadable (station #270) | `peer`, `fp`, `size` (offered), `status` (`2`), `reason`, `direction` (`answered` or `pulled`) |
| `state/live-session.json` | the running session (station #810), rewritten every 10 s and removed at its end and at start; a display, not evidence | [`session` in the status API](STATION_STATUS_API.md#link-and-radio) |

Since station #100 every Station-mode custody-given record is in `state/custody-given.jsonl`. Before that, the responder path wrote `custody-given.jsonl` at the spool root. Old root files are not migrated or read, because no Station is installed on a boat yet. The two record shapes share the file and `direction` tells them apart: `pulled` is custody this Station gave for an item it pulled as caller, `answered` is custody it gave while answering a peer's call. Readers must tolerate a missing `direction` on records written before it existed. The lab `recv` and `listen` subcommands still write `--store DIR/../custody-given.jsonl`; their records carry `direction: "answered"` too, because they share `ocp::append_custody_given`.

`state/handoff-exceptions.jsonl` (station #123) records what `deliver_pending` did with an inbound item when it did not, or may not, hand it to Postfix. The file is absent until the first such event and in spools written before it existed, so readers must tolerate its absence. An item with none of these records and no `handed_to_postfix` record is normally held and not yet handed over. The exceptions are a record that is still owed (below) and a crash between a marker and its record.

A `handed_to_postfix` record is owed from the moment `sendmail` accepts the item. The item is marked `delivered/<fp>.handed` first (a rename, which needs no disk space), then the record is written, then the marker becomes the done marker `delivered/<fp>`. If the record cannot be written (for example a full disk), that is logged, the item is not handed over again, and each later pass tries the record again. A later pass builds the record only from stored bytes that still match the fingerprint; if they no longer match, that is logged and the record stays owed, without a second hand-off and without a `set_aside` record.

All of these records are written at least once, not exactly once. A failed append may still have reached the disk, and a crash between a record and its marker repeats the record, so readers must treat records with the same `fp` and `evidence` as one event. A failed append can also leave a torn line; the next record starts on a new line, and readers must skip a line that does not parse.

- `set_aside`: the item stays in the store and is never handed to Postfix. `reason` is `fingerprint mismatch`, `not a mail item (...)` (which includes a version 2 item whose message is over the 32 MiB bound or does not decompress), or one of the delivery-policy reasons below, which add `sender` and `peers`, or `rcpts`. The record is written once, after the `delivered/<fp>.rejected` marker. If the marker cannot be written, that is logged, nothing is recorded, and the next pass tries again. If the record cannot be written, the marker is removed again, so the next pass writes the record. The record is missing only after a crash between the marker and the record, or when the marker cannot be removed either (logged). The item is not handed over in any of these cases.
- `handoff_failed`: `sendmail` did not accept the item on this attempt. `error` is `exit ...`, `no stdin` or the reason it could not be started. The item is retried on every pass, but a record is written only for an error not yet recorded for that item (kept in `delivered/<fp>.failed`), and for at most 8 distinct errors per item. A Postfix outage therefore adds one record per item, not one per pass. An error whose record could not be written is taken back out of the marker and recorded on a later failing pass; if the next pass succeeds first, that failure is in the process log only.
- `handoff_in_doubt`: a hand-off started and its outcome is not known, so Postfix may already hold the message. There are two cases. Without `error`: a `delivered/<fp>.pending` marker was found without the done marker (for example a crash between `sendmail` and the marker rename). With `error`: `sendmail` gave no exit code on this attempt. `error` is `timed out` (killed after 120 s), `stopping: abandoned when the stop grace ran out` (killed on SIGTERM/SIGINT after `--stop-grace-s`, station #289), `signal: ...` (killed by a signal, which it may have received after queuing the message), `write: ...` or `wait: ...`; it is recorded once per distinct error per item, like `handoff_failed` and in the same marker, but without the limit of 8. The record is written before the item is handed over again. If it cannot be written, the item waits with its `.pending` marker and is handed over once the record is in the log. If the `.pending` marker cannot be removed after a failed attempt, each later pass adds another record. Hand-off stays at-least-once and the item is not dropped, so a duplicate in the mailbox is possible after this record.

- `recipients_dropped`: the item is handed to Postfix without the recipients in `rcpts`, which the delivery policy does not accept. It is written once, before the first hand-off attempt (`delivered/<fp>.dropped` marks that it is written), and nothing is handed over until it is in the log. The record is missing only after a crash between the marker and the record, as for `set_aside`; it is not written again if the policy changes before the hand-off succeeds. On its own it does not show that the hand-off happened; the `handed_to_postfix` record does. The `handed_to_postfix` record of the same item lists only the recipients that were handed over. Those are written into the `delivered/<fp>.pending` marker before the hand-off (station #725), so a record still owed after a restart names exactly them, whatever the policy or the departures say by then; a marker from an older version names none, and then the recipients the policy accepts at that pass are listed.

None of these records is delivery evidence, and none is a failure notice to the sender (#117).

`message_id` (station #95) is the RFC 5322 Message-ID of the mail item's message. It comes from the header block only, up to the first empty line. The first `Message-ID` header is used, with the name matched case-insensitively and folded lines unfolded. Surrounding whitespace is trimmed, and the value is otherwise kept verbatim. The field is **omitted** (never null or empty) when the header is absent or empty, longer than 998 bytes, not valid UTF-8, or the item is not an `OCEANMAIL-MAIL 1` or `OCEANMAIL-MAIL 2` item (a version 2 message is read decompressed). In `custody-received.jsonl` a version 2 message is decompressed only up to the end of its header block, at most 64 KiB (`MAX_HEAD_BYTES`, station #665), so a longer header block also leaves the field out; that record does not decode the rest of the item, so it does not check the stream past the header either. Readers must tolerate its absence, which includes records written before this field existed.

`message_id` is a **correlation key only**. It lets the status API match a user's message to OCP evidence. It is not authentication or authorization, because anyone who writes a message chooses its Message-ID and two messages may share one. It is not delivery evidence either: the evidence is still the record's own meaning (custody by fingerprint, or hand-off to Postfix).

## Inbound delivery policy

`oceanmail-ocp station` checks every inbound mail item before it hands it to Postfix (station #134). **The default is fail-closed: with no option set, a Station hands over only mail for recipients in its own mail domain, and sets aside any item whose envelope sender claims that domain.** A Station that should relay mail for other domains, for example a shore gateway, must say so with an option.

| Option | Meaning | Default |
|---|---|---|
| `--station-conf PATH` | File with `mail_domain=`, the Station's own mail domain as written by `oceanmail-station-setup` (the same domain as Postfix `mydestination`). Read once at start-up. | `/etc/oceanmail/station.conf` |
| `--local-domains D[,D...]` | The Station's own mail domains, instead of reading the file. Use it when Postfix delivers more than one domain locally. | unset |
| `--accept-rcpt-domains D[,D...]` or `*` | Recipient domains accepted for relay, in addition to the local ones. `*` accepts every recipient, including one with no domain. | none |
| `--peer-senders PEER=D[+D...]` or `PEER=*`, comma-separated | Sender domains a peer may send for. `*` as the domain list allows every sender. `*` as the peer is the rule for peers without their own entry. | every domain except the local ones |

The packaged unit passes none of these, so it runs the default with the domain from `station.conf`. Add options through `OCP_OPTS` in `/etc/default/oceanmail-ocp`. `--accept-rcpt-domains * --peer-senders *=*` restores the behaviour before #134 (hand everything to Postfix).

Rules, in this order:

1. **Sender.** The null sender `<>` (bounces) always passes. Otherwise the sender's domain must be allowed for the peer that handed the item over. A sender with no domain never passes unless the rule is `*`, because Postfix would read it as a local address. On failure the whole item is set aside with reason `sender not permitted for the sending peer` (`sender` and `peers` are recorded).
2. **Recipients.** A recipient passes when its domain is a local domain or an accepted relay domain. A recipient with no domain passes only with `--accept-rcpt-domains *`. So does a recipient whose local part contains `%` or `!` (for example `x%other.test@b.test` or `other.test!x@b.test`), because Postfix's defaults `allow_percent_hack` and `swap_bangpath` would route it on to another domain. `localhost` is not a local domain here, although Postfix delivers it locally. If no recipient passes, the item is set aside with reason `no accepted recipient` (`rcpts` is recorded). If some pass, the item is handed to Postfix for those only and a `recipients_dropped` record lists the others.
3. **Accounts that have left this Station** (owner ruling Q75, station #725; only with `--state-db`, the Station database). A passing recipient in a local domain (or with no domain) names the account whose login is its local part up to the first `+`, lowercased. If that account's departure time has passed and no restore has removed it, the recipient is left out: a second `recipients_dropped` record lists those recipients with reason `account has left this Station` (marker `delivered/<fp>.departed`, which lists the recipients recorded). Until the item is handed over, a recipient recorded this way stays left out, even after a restore, so the record stays true; one whose account leaves before a later pass is left out and recorded then, in a record of its own. If nobody else is left, the item is set aside with that reason and `rcpts`. Relay recipients are never checked. The departures are read read-only before each hand-off; if they can't be read, the item is neither handed over nor recorded and waits for the next pass (`<fp>: cannot read departures (...); item waits`). A database without the departure table has had no departure. Without `--state-db` this rule is off; the start-up log says which (`departed accounts: on (PATH)` or `departed accounts: off (no --state-db)`). Mail for the account is not lost: the Server keeps queueing it, because the Station does not yet send the departure notice (`docs/DEVICE_PAIRING.md`).

Domains are compared without regard to case and exactly: `a.test` does not cover `sub.a.test`.

**Which peer handed an item over.** When the Station gives custody for an item, it notes the peer's name in `delivered/<fp>.from` (one name per line, several if more than one peer handed over the same item). The name is the link-level peer name, the one `SPOOL/out/PEER` is keyed by. With per-peer entries in `--peer-senders`, an item passes if one of its recorded peers may send for its sender. An item with no recorded peer is set aside with reason `sending peer not recorded`. Items received before this version have no such note. The note is written after the session ends; if the Station stops between giving custody and writing it, or the write fails, the item has no recorded peer and, with per-peer entries, is set aside (it can be released, below). The peer name is **not authenticated**: OCP has no peer authentication yet (project #89), so the per-peer rule limits what a correctly identified peer can do and is not proof of who sent an item.

**Held, not set aside.** If the Station knows no local domain (no usable `station.conf` at the default path, no `--local-domains`) and accepts no relay domain, it hands nothing to Postfix and sets nothing aside. Items stay in the store, one log line says so, and they are processed once the Station restarts with a policy. Owed `handed_to_postfix` and `handoff_in_doubt` records also wait while items are held. A `--station-conf` path given on the command line that cannot be read, or has no valid `mail_domain=`, stops the Station at start-up instead.

**Releasing a set-aside item.** A set-aside item stays in the store. After changing the policy, remove `delivered/<fp>.rejected` to have the next pass check the item again. The earlier `set_aside` record stays in the log.

The policy acts on the envelope (the `from` and `rcpt` lines of the mail item), not on message headers. It is not per-user approval (#118) or sender reputation, and it does not change Postfix's own configuration.

## Inbound spool limits

`oceanmail-ocp station` checks what it already holds inbound before it wants an offered item (station #187, with #124 folded in). The check runs on both paths: when a peer calls and offers items (`answered`), and when the Station calls and pulls what the peer offers back (`pulled`). An item that would go over any limit gets `CUSTODY 2`, is not wanted, and has nothing written for it in the store. Each refusal is logged with its reason and appended to `state/inbound-refused.jsonl`. Its `CUSTODY 2` record goes to `state/custody-given.jsonl` like every other custody record. The sender keeps a refused item queued and offers it again on a later call. **Nothing the Station already holds is deleted to make room.**

| Option | Limit | Default |
|---|---|---|
| `--max-peer-items N` | items held from the offering peer | 500 |
| `--max-peer-bytes N` | bytes held from the offering peer | 67108864 (64 MiB) |
| `--max-total-items N` | items held from all peers | 2000 |
| `--max-total-bytes N` | bytes held from all peers | 268435456 (256 MiB) |
| `--min-free-bytes N` | free space that must remain on the file system that holds `SPOOL/in` after the item is stored | 268435456 (256 MiB) |
| `--max-relay-bytes N` | bytes of relay mail held from all peers (below, "Local mail first") | 134217728 (128 MiB) |

`0` turns a limit off. The limits are on by default (station #187 AC1, captain's decision on #124's open point). They are conservative for a Station: at HF data rates 64 MiB from one peer is many hours of airtime, so they bind only when hand-off to Postfix has stalled (for example the policy is held, above) or a peer floods the Station. The effective values are logged at start-up. Add options through `OCP_OPTS` in `/etc/default/oceanmail-ocp`. These limits are separate from `--max-item-bytes` (one item) and from the ADR-016 network message limits.

**What counts as held.** Items in `SPOOL/in` that are not yet handed to Postfix: a complete item without a `delivered/<fp>` done marker (set-aside items are included because they stay), plus every partial item. A partial item counts at its **offered** size, not the bytes received so far, so resuming it cannot push the store past a limit, and the resume itself adds nothing. To know the offered size and peer of a partial item, the Station writes `delivered/<fp>.offered` (`PEER SIZE` per line) just before it wants an item. It is never written for a refused item. Each delivery pass (the one at start included) removes the `.offered` records that no longer count: those of items handed to Postfix (`delivered/<fp>` exists) and those whose item `SPOOL/in` no longer holds, neither as `<fp>.part` nor as `<fp>`. A resumable partial and a complete item not yet handed over keep theirs, so the limits still count them at their offered size and for their peer. A lookup in `SPOOL/in` that fails for any reason other than "not found" keeps the record. The count is logged (station #574). Items already handed to Postfix stay on disk until retention (#117) removes them. They don't count toward the item and byte limits, but they do use the free space that the floor checks.

**Local mail first (station #211, gate STO-7).** The OMail object spec §7 "Storage" gives local mail drive-space priority: relay mail is held in a capped share, so it can't crowd out local mail. An item is **local mail** when at least one recipient is in this Station's local domains (`--local-domains` or `station.conf`), or has no domain at all (Postfix delivers it here). Any other item is **relay mail**. The recipients are inside the item, so the Station can tell only once the item has arrived: the relay share is checked with the content check, after the item is complete and before its custody is chosen. A relay item that would take the relay mail held past `--max-relay-bytes` gets `CUSTODY 2`, its bytes are dropped, and it is recorded in `state/inbound-refused.jsonl` with reason `relay share (N bytes)`. The sender keeps it and offers it again later. Local mail is never refused for the relay share; the other limits still apply to it.

- **What the share counts.** Relay mail where it sits on this Station:
  - inbound in `SPOOL/in`, complete and not yet handed to Postfix;
  - queued onward in `SPOOL/out/PEER`, where Postfix's `ocp` transport puts relay mail for the next hop. It waits there until a link window, often hours or days, so this is where relay mail mostly lives. An onward item counts as relay mail when it has no local recipient and its sender is outside the local domains. Mail written on this Station has a local sender, so it is local mail and never counts. The test uses the envelope sender, so it is approximate (station #520): a bounce (empty sender) counts as relay mail, and a relayed item whose sender claims a local domain counts as local.

  Partial inbound items are not counted because their recipients are not known yet; each is checked when it completes. An item that is not a valid mail item is not relay mail: it is never passed on.
- **Out of memory (station #561).** If the xz decoder runs out of memory, the Station can't read an item's recipients, so it can't tell local mail from relay mail. While the share is on, such an item counts as relay mail. An arriving item is taken if the share has room for it. Otherwise it gets `CUSTODY 2` with the reason `not classified now (...), counted as relay mail: relay share (N bytes)`, and the sender offers it again later. It is not remembered as a relay refusal (#525 below), since it may be local mail. So the cap stays a hard limit, and local mail is refused only when the decoder runs out of memory while the share is full. A held item that can't be read counts as relay mail on each pass, and its class is not kept ("Cost" below), so a later pass reads it again and counts it where it belongs. With the share off (`--max-relay-bytes 0`), such an item is taken as before and delivery retries it.
- **Cost (station #520).** Each item is read and parsed once per process. Its size and class are kept in memory by path, together with the local domains they were judged under, so a later check only lists `SPOOL/in` and `SPOOL/out` and reads the items that are new. Items in both places don't change once they are complete, so a kept class never goes stale; a change of local domains judges every item again. Each scan keeps only the items it saw.
- **Concurrent sessions (station #520).** Each session reads the relay mail held when its first relay item is checked, then adds what it takes itself. Two sessions at once don't see each other's intake, so together they can overshoot the share by up to one session's intake.
- **Relay copies kept in `SPOOL/sent/PEER` (station #664).** After custody goes onward, the copy kept for Wharf confirmation counts against the share until the [relay retention](#relay-retention-station-117) deletes it (at most `--relay-unconfirmed-s`, 3 days by default). Only the onward copy of a relay hand-off counts, classified as the retention classifies it: no local sender or recipient, and a match in `state/handed-to-postfix.jsonl`. Local mail sent onward never counts. Each copy is read once per process (#520); the hand-off log is read only when a copy not seen before has to be classified. A copy that can't be classified for lack of memory counts as relay mail and is read again later (#561). A copy classified before its hand-off was recorded (the record could not be written at first) counts from the next start.
- **Not counted.** Relay mail in Postfix's own queue.
- An item with one local recipient is local mail, whatever its other recipients, so it never counts against the share.
- **Refused before WANT (station #525).** A relay item refused for the share is remembered in `state/relay-refused.json` (the newest 512 fingerprints, with the local domains they were judged under; a change of local domains discards the record). When a peer offers a remembered item again while the share still has no room for its offered size, it is refused before WANT with the same reason, so its bytes are not sent only to be dropped. Once the share has room it is wanted again, checked again when it arrives, and forgotten. The record is written only when the session's admission commits, and it survives a restart. If it can't be read, the item is wanted and the check after arrival decides, as before. The record is replaced whole (write, fsync, rename) and `state/` is fsynced after the rename, so after a power cut it holds the new record, not the old one (station #612); a failed write or sync is logged, not fatal. Sessions in one process share the record and take turns updating it. A second `oceanmail-ocp` process on the same spool (a manual `call` beside the daemon) is not coordinated with them: when both update at once, one update can be lost. That costs at most a re-send: a lost refusal means the item is wanted again and refused after it arrives, as before #525. A lost "forget" changes nothing, because a remembered item is wanted again as soon as the share has room.
- **Sizing (spec §7, AC 2).** Mail space is about 2× a month's sendable volume and the relay cap about 1× or 0.5× that. `--max-total-bytes` stands for the 2×, so the default relay share is half of it (1×). For the 0.5× cap, set it to a quarter of `--max-total-bytes`. Whether this stays a setting or becomes one fixed value is spec [OPEN-12](https://github.com/OceanMail/oceanmail-project/blob/main/docs/specifications/omail-object.md#7-retention) (d), still open, so it is a setting for now.
- `--max-relay-bytes` must be below `--max-total-bytes` (when that limit is on), or the Station refuses to start: local mail always keeps at least the difference. `0` turns the relay share off.
- **Expiry (AC 3).** Local mail has no expiry: nothing in the Station deletes an item from `SPOOL/in`. Relay copies expire by the relay retention below (station #117).
- **Not built yet (AC 4).** Expunging local mail that has left the Station only after a `wharf_stored` or `destination_station_stored` receipt needs those receipt kinds (spec §6), which no Station code produces or reads yet. Until then the Station expunges nothing.

**Per peer.** An item counts for each peer that offered it (`.offered`) or gave custody of it (`.from`, above). As with the delivery policy, this is the link-level peer name and is not authenticated (project #89). Several items in one OFFER add up: each wanted item counts against the next. If the store or the free space cannot be read, every new item in that session is refused, and the reason says so.

### Relay retention (station #117)

`oceanmail-ocp station` deletes the relay copies it holds for someone else on the way to a Wharf (OMail object spec §7, pre-RF gate STO-4). The policy and state machine are `ocp::relay_retention`; the Station applies them at start and then every 10 minutes while idle or reconnecting to the TNC, with the system clock (tests inject the time). Reconnecting covers both a TNC that can't be opened and one that accepts the control connection and closes it at once (station #708), so a modem outage or fault does not stop it. In lab mode only, `OCEANMAIL_OCP_LAB_RETENTION_EVERY_MS` shortens the 10 minutes for process tests.

- **Relay copies.** An item in `SPOOL/sent/PEER` (custody given onward: the hand-off is its `custody-received.jsonl` record, and the copy is kept for Wharf confirmation, criterion 1) or still queued in `SPOOL/out/PEER` (never handed off). The clock starts when Postfix queued it onward, the time in its name. That is a few seconds after the Station received it and handed it to Postfix.
- **Unconfirmed limit (criterion 3).** A copy older than `--relay-unconfirmed-s` (default 259200, 3 days) is deleted and logged `deleted_unconfirmed`. A queued item also loses its `.NAME.qid`. Nothing is sent to the sender's Station: whether a failure notice goes back is spec OPEN-12 (a).
- **Retries.** The Station offers every queued item at each call, and a peer pulls them at each of its own calls, so a relay item is retried far more often than every `--relay-retry-s` (default 43200, 12 h). That value is used only to check the policy: the limit must be longer than one retry, or the Station refuses to start.
- **Wharf confirmation (criterion 2).** A confirmed copy is deleted at once and logged `confirmed_at_wharf`. The confirmation's format is GRID-6, still open, so the Station has no source of confirmations yet; tests use a double. A per-hop custody ack is never a confirmation.
- **Never local mail (criterion 6).** A copy is deleted only when the Station knows its local domains, the item has no local recipient, its envelope sender is outside the local domains, and it is the onward copy of a relay hand-off in `state/handed-to-postfix.jsonl`. That means the same Message-ID, the same envelope sender, its recipients all in that hand-off (Postfix may split them by next hop), a hand-off with no local recipient, and queued onward no earlier than the hand-off. The hand-off's time is the record's `handed_at`: when the durable `.pending` marker was written just before sendmail, so a record written on a later pass (the log could not be written at first) still matches its copy. A record with no `handed_at` (written before this field) uses its `ts`. An item that matches a hand-off in everything but time is kept, never expired, and the Station logs it once per run (`relay retention: keeping PEER PLACE/NAME: ... queued before the hand-off's recorded time`) so it can be found (station #634). A Message-ID alone is only a correlation key: mail written or resubmitted here with a reused Message-ID, another sender or other recipients is kept. An item with no Message-ID is kept. Mail that came in for a local alias forwarding to an outside address was delivered here, so its hand-off has a local recipient and it is kept too. Nothing in `SPOOL/in` is touched, and the Server/Wharf copy is never on a relay.
- **Log.** Each deletion is written to `state/relay-retention.jsonl` before the file goes, and the log stays. The `state/` directory is synced after the sweep's first record, before any copy is removed, so a power cut cannot keep a deletion and lose a newly made log. A crash between the two writes the record again at the next sweep.
- **Limits.** The sweep runs in the `station` process only. A manual `oceanmail-ocp call` running beside it may be offering an `out/` item when the sweep deletes it: the peer then sees a short or missing file mid-offer, never wrong custody (as #606). `handed-to-postfix.jsonl` is read whole at each sweep that has a candidate, and it only grows; its own retention is not decided yet.
- **Not built yet.** Reconciliation at the next Wharf contact (criterion 4) needs GRID-6. The full-buffer rule (criterion 5) is the relay share's refusal (#211, #525) above. The copies in `SPOOL/sent` count against the relay share until they are deleted (#664, above).

Evidence: UNIT (`relay_retention_store_tests` in `oceanmail-ocp`, injected clock). Not RF or S0 evidence.
## Approve before transit (station #345)

`oceanmail-ocp station --approval-db PATH` wants only the items the Station's approval store has approved (ADR-016 sections 4-5, gate OCP-10). `PATH` is the Station state database (the packaged `oceanmail-station` service's `OCEANMAIL_STATE_DB`, `/var/lib/oceanmail-station/station.db`), the one the [approve-before-transit API](DELIVERY_APPROVAL_API.md) writes. On every OFFER, in both directions (a peer calling this Station, and the items a peer offers back when this Station calls), each entry is looked up with `delivery_approval::select::ApprovalSelect`. It is wanted only when its fingerprint is registered for an account, the item is approved or downloading (so a broken transfer resumes), and the offered size is the notice's size.

- A waiting or declined item, an unknown fingerprint or a size mismatch gets no WANT and no CUSTODY. It stays on offer, and the sender keeps it queued.
- The store is read on every OFFER, so an approval applies from the next session: the peer's next offer of the item is wanted.
- A store error or a lock that cannot be taken counts as not approved, so the Station fails closed and wants nothing it cannot check.
- A database that cannot be opened, or whose approval tables cannot be made, stops start-up with an error naming `--approval-db`. It never silently wants everything.
- Inbound spool limits and the content check still apply to an approved item.
- **Transit is recorded (station #358).** After each session, for every item that session wanted or gave CUSTODY 0 (an item held whole before the session gets custody without passing the selection), the Station writes to the approval store (`delivery_approval::store::record_transit`, one transaction). Bytes durably held that are more than last recorded move the record to `download_in_progress` with that count, so the first stored byte starts it and a resume only moves it forward. CUSTODY 0 moves it to `downloaded`, once: a repeated custody slip adds nothing. Only a record whose notice declared the verified size completes; a notice of the same fingerprint with another size stays as it was. Every change is an evidence row with its time and no actor. `downloaded` means held and verified on this Station, which is what CUSTODY 0 means (ADR-005). It says nothing about delivery to the mailbox, and no record says more. Progress is recorded per session, not per byte. If the write fails, that is logged and the custody already given stands. Completions are then replayed from `state/custody-given.jsonl`, which is written durably before the store and carries each item's verified `size`. The replay runs at the next session's pass, when the link is idle, and at start-up. Records without `size` (written before #358) are not replayed.

**Default: off.** Without `--approval-db`, every admitted item is wanted, as before. That is the behaviour for the S0 `c4-rust` runs and other lab runs. It is also the behaviour for the packaged Station for now, because nothing registers notices for incoming items yet. With approval on, a Station would want nothing at all. Turning it on in the package (`OCP_OPTS="--approval-db /var/lib/oceanmail-station/station.db"`) also needs the `oceanmail-ocp` service to have write access to that database.

The start-up log says which mode is in use: `approve before transit: on (PATH): only approved items are wanted`, or `approve before transit: off (no --approval-db): every admitted item is wanted`.

Tests: `tests/ocp_station_approval.rs` runs the real `station` process against a fake TNC, with the test as the calling peer. With approval on, one approved, one waiting and one declined item give custody for the approved item only. After the waiting item is approved, the next session pulls it, and the declined one is still not wanted. Without `--approval-db`, all three are pulled, and a database that cannot be opened stops start-up. `tests/approve_before_transit.rs` covers the same selection over an in-process session.

## Route backoff for the Station's own calls (station #625)

`oceanmail-ocp station --state-db PATH` asks the durable route backoff before each call the Station places, whether it has mail for the peer or a pull is due (slice 1 of #21). `PATH` is the Station state database (the packaged `oceanmail-station` service's `OCEANMAIL_STATE_DB`, `/var/lib/oceanmail-station/station.db`), the same file `--approval-db` names. The backoff is kept per peer in the `scheduler_route_backoff` table, which `oceanmail-station` also checks at its start.

- A dial with no session, or a session that ends without completing and with no item stored in either direction, backs the peer off: `OCEANMAIL_ROUTE_BACKOFF_BASE_SECS` (default 60) after the first failure, doubling up to `OCEANMAIL_ROUTE_BACKOFF_CAP_SECS` (default 3600). These are `StationPolicy` settings ([STATION_POLICY_DEFAULTS.md](STATION_POLICY_DEFAULTS.md)), read from the environment; there is no flag for them.
- A session that completes, or in which any item got custody `Stored`, clears the peer's backoff. A local failure (store I/O, a queue that can't be read, no TNC data port), or a session the Station's scheduler preempted (station #667), changes nothing.
- A peer that is backing off is skipped, and the log says so once: `call PEER: backing off, retry in Ns`.
- Each change is saved before the next call. A restart keeps what is owed, and the time the Station was stopped does not count towards it.
- If the stored state can't be read back, the Station places no calls of its own and still answers calls from its peers. A database that can't be opened stops start-up with an error naming `--state-db`.
- Calls the Station answers are not recorded.
- `oceanmail-ocp state-check --state-db PATH` (station #644) says in one line whether that state reads back, without changing it (the database is opened read-only): exit 0 readable or nothing stored yet, 1 refused (no automatic calls), 2 the database can't be opened. `oceanmail-station-doctor` runs it when `OCP_OPTS` names `--state-db`, and prints FAIL for 1 or 2; its man page says how to reset the backoff.

**Default: off.** Without `--state-db`, every due call is placed, as before. The start-up log says which: `route admission: on, N peer(s) on record, M backing off (PATH)`, `route admission: state unknown (...): no automatic calls; inbound calls are still answered`, or `route admission: off (no --state-db): every due call is placed`. Turning it on in the package (`OCP_OPTS="--state-db /var/lib/oceanmail-station/station.db"`) needs the `oceanmail-ocp` service to have write access to that database.

Tests: `tests/ocp_station_routes.rs` runs the real `station` process against a fake TNC that never connects. With `--state-db`, a peer whose dial failed is not dialled again over several idle passes, a restart on the same database keeps that, and a store with an unreadable row places no call. Without `--state-db`, the same peer is dialled again at every pass. `ocp_scheduler`'s unit tests cover the outcome mapping.

## Radio claim (station #688)

ADR-030 decision 15: Emergency overrides everything except voice. `oceanmail-ocp station` keeps one radio claim, a `watch<bool>`, and gives it to every session as `LinkSignals.preempt`, placed calls and answered sessions alike, beside the stop grace's `lost`.

- When the claim is set, the running session ends `Preempted { phase }`. Partial items and custody are kept as for a link drop, so the next session resumes from the stored offset (OCP-1, OCP-2). The log says `call PEER: preempted by the scheduler in phase P (emergency), tnc_buffered=N`, or `answer PEER: ...`. `N` is Mercury's last `BUFFER` at the claim, the bytes it still held to send, or `unknown` when it sent no `BUFFER` on this link (station #850). A mid-transfer claim usually finds the caller in `custody` with the whole item still in Mercury's buffer, so this tells "waiting for a receipt" from "item still on the air". With `--state-db` the session's `ocp_session_usage` row has `preempted` 1 and the same figure in `tnc_buffered_at_claim` (NULL for unknown). The route outcome is `Local`, so the route is not marked failed.
- The teardown then uses **drain 0** and **`ABORT`** (station #849): no wait for Mercury's buffer to empty, and no OCP `END` frame. A claim set while a teardown drains cuts the drain the same way, also the stop's own teardown after SIGTERM. The log says `radio claim: teardown with drain 0`. A claim that lands after the drain, while the data port is reopened, runs that teardown step again: a second `ABORT` (the stop path does the same), and the PTT count restarts again, so a keydown counted in that gap is not charged. Custody is not touched.
- **Which command ends the link.** `tnc::Hangup` names it, and the teardown log line ends with it (`teardown: drain 0.0s, disconnected after 0.1s (ABORT)`):
  - **`ABORT`** while the claim is held: a session the claim ended (placed or answered), a call taken down unanswered, and a call that connected while the claim was held. Mercury v1.9.27 answers `DISCONNECT` by first sending everything in its ARQ buffer, which the caller fills with the whole item (up to 128 KiB): 86 to 174 s with a 16 KiB item in the #690 S0 runs. `ABORT` clears the buffers, cuts the keydown under way, sends one `DISCONNECT` frame with no retries so the peer is told, and reports `DISCONNECTED` at once. Mercury writes `DISCONNECTED` before it touches the keydown, so with no `DISCONNECTED` 10 s after the `ABORT` (`tnc::ABORT_RETRY_AFTER`), the teardown sends `ABORT` once more. Mercury v1.9.27 reads that as "ABORT again: our DISCONNECT stops now" only within its `ABORT_AGAIN_MS` (30 s, `datalink_arq/arq.c`) of the first; later it would be a fresh `ABORT` that lets our `DISCONNECT` frame play out. A compile-time check keeps the retry under 30 s. The whole wait for `DISCONNECTED` is still 180 s from the first command (`tnc::HANGUP_WAIT`), and then the teardown gives up as before. The stop's teardown keeps its own bound (drain plus 5 s), so there it gives up sooner and sends no second `ABORT`. The peer keeps its partial (OCP-2). The teardown log line says `(ABORT x2)` when the second one went out.
  - **`DISCONNECT`** in every other case: a stop with no claim, a lost link, and a normal end, so what Mercury holds still goes out. `ocp send`, `ocp listen` and the cancel of an unanswered dial also keep `DISCONNECT`.
  - **A claim set during a `DISCONNECT` teardown** cuts it with `ABORT`: during the drain, as before, and also while the teardown waits for `DISCONNECTED` after its `DISCONNECT`, for example after a drain-0 refusal or a stop, when Mercury may still be sending its whole buffer. The log says `radio claim: the wait for DISCONNECTED is cut: ABORT`.
- While the claim is held no new call starts, and an inbound call is taken down unanswered (`answer PEER: not answered: the radio is claimed (emergency)`). A dial already under way finishes its attempt; if it connects, no session starts and the link is taken down with drain 0. Releasing the claim lets the loop go on at its next idle pass.
- **Voice rule.** Whoever sets the claim does so only **after** the Emergency send path's voice-busy check (ADR-030 decision 15), so a preempt never leads to a transmission over a voice user. The `ABORT`, and the one `DISCONNECT` frame Mercury sends for it, belong to the running session and need no check of their own.
- **Producer.** The Station's Emergency send path is not built yet (station #823). Until it is, the only producer is a lab hook: with `OCEANMAIL_LAB_MODE=1`, `SIGUSR1` sets the claim and `SIGUSR2` releases it (`radio claim: set` / `released` in the log). Outside lab mode both signals are ignored, not fatal, and logged once.

Tests: `tests/ocp_station_radio_claim.rs` (process tests with a fake TNC that never reports `BUFFER`, so a drained teardown would wait out its limit). They assert `ABORT`, and no `DISCONNECT`, on the claim, and `DISCONNECT`, and no `ABORT`, on a stop with no claim (`a_stop_without_the_claim_disconnects`). `a_claim_during_the_wait_for_disconnected_aborts` covers a claim during a held `DISCONNECT`. `an_abort_hangs_up_at_once` and `an_unanswered_abort_is_sent_once_more` in `ocp/src/tnc.rs` cover the command, and the second `ABORT` and its timing. INTEGRATION evidence only; no RF claim. The re-measure is #690's S0 arm, run again after this (#851).

## Relay lock (station #868)

ADR-031: a Station is built to run with nobody aboard, but while the law on unattended relaying is unclear, a person agrees before this Station relays someone else's mail by radio.

**In plain words.** Mail that this Station carries for another Station waits in the spool until someone aboard taps it, unless someone aboard has said they are there. Mail from this boat's own people never waits. Handing mail to the Wharf over the Internet never waits.

| Staffing | Lock on | Lock off |
|---|---|---|
| **Attended** | relays by itself | relays by itself |
| **Unattended** | holds each carried message; one tap relays it | relays by itself |

- **The lock** is `OCEANMAIL_RELAY_LOCK=on` or `off`, set in `/etc/default/oceanmail-ocp` (or `station.conf`, which the service also reads). Unset, it is **on**; with `OCEANMAIL_LAB_MODE=1` it is **off** unless set on, so labs and the simulator run as before. Any other value stops the start. No page changes it. The start-up log says `relay lock: on (...)` or `relay lock: off`.
- **Staffing** (Attended or Unattended) and **taps** are kept in the Station database (`--state-db`; tables `relay_staffing`, `relay_staffing_changes`, `relay_held`, `relay_taps`), with who changed or tapped and when. Staffing starts Unattended. One tap covers that queued item with all its retries, also after a restart. The admin API and page that set them come next (station #868 point 4); until then a Station with the lock on relays no carried mail.
- **Carried or own.** The item's envelope sender decides, as for Band 2: a sender in `--local-domains` is this Station's own account and always goes. Every other item, including one whose sender can't be read, is carried mail. So is an item with a null sender (`<>`), such as a bounce Postfix on this Station writes to a remote sender: it waits for a tap too. The split relies on the inbound delivery policy setting aside a peer's item whose sender claims one of this Station's domains (the default); a policy that relaxes that rule lets such an item pass the lock as this Station's own.
- **Holding.** Each placed call and each answered call leaves a held item out of what it offers (`relay lock: PEER: N carried item(s) wait for a tap (lock on, nobody aboard)`), and records it as waiting. It stays in `SPOOL/out/PEER` as it was: no custody changes and no retry is counted. Held items don't take places in a call's batch of 1000. Held items alone are no reason to call: the Station places a call to a peer only when something queued for it may go (or a pull is due), so it never keys the radio for an empty session over held mail. The check that decides this records each held item as waiting too, so the waiting list is right even when no call is placed.
- **Fail-closed.** Without `--state-db`, with a database that can't be opened, or a staffing or tap that can't be read, the Station counts as Unattended and the item as untapped, and the log says why. With the lock on and no `--state-db`, the start-up line says carried mail never goes by radio.
- `oceanmail_station::relay_lock::may_relay(lock, staffing, path, tapped)` is the one answer; the Emergency engine (station #842) calls it too.

Not in this slice (open in ADR-031): who lifts the lock and how, a lock by region, Attended ending by itself, and whether the lock covers the Station's own calls and answers.

Tests: `src/relay_lock/tests.rs` (the four cells, the Internet path, a tap across a restart, the staffing history, the waiting list) and `tests/ocp_station_relay_lock.rs` (two Station processes over a fake Mercury pair: with the lock on and Unattended, own mail goes both ways at once, carried mail on neither side goes until it is tapped, then it goes; held mail alone places no call; lab mode relays without a tap). INTEGRATION evidence; no RF claim.

## Lease per call and airtime (station #643)

With `--state-db PATH`, each call the Station places also holds one lease (slice 2 of #21, Primary's D5 ruling), and the Station meters its airtime in the same database.

- The lease is `OCEANMAIL_LEASE_SECS` (default 600) long and starts with the dial. The lease bounds the whole dial: each attempt waits at most the smaller of 120 s and the lease left, and no attempt starts once it is spent. Such a dial ends with no `CONNECTED` and nothing on air is thrown away; the log says `call PEER: no session (the dial used up the lease)` and the peer backs off as for any dial with no session.
- If a `CONNECTED` still arrives after the lease is gone (at the very edge of it), no session starts: the link is disconnected, the log says `call PEER: dial took Ns and used up the lease; no session, disconnecting`, and the peer backs off as for a dial with no session.
- **An unanswered last attempt is always cancelled (station #716), with or without a lease.** When the last connect attempt times out with no `CONNECTED` or `DISCONNECTED`, the Station sends `DISCONNECT` and waits up to 2 s for `DISCONNECTED` before it listens again. Without this, Mercury could complete that call a little later and the Station would answer the late link as an inbound call while the peer waited to be called. A late `CONNECTED` for the dialled peer is disconnected. A `CONNECTED` from another station during the cancel is an inbound call that won the race: it is kept and answered, as when it arrives during an attempt. Tests: `a_late_connect_after_the_last_attempt_is_taken_down`, `another_stations_connect_during_the_cancel_is_inbound` and `another_stations_connect_during_a_budget_cancel_is_inbound` (`ocp/src/tnc.rs`).
- A session is never cut for the lease. One that runs past it is logged (`call PEER: ran Ns past its lease (metered, not cut)`) and metered.
- Calls the Station answers are metered and never refused.
- Every placed call (dial, session and teardown, failed dials included) and every answered session (session and teardown, not the local hand-off after it) is added to the `ocp_airtime` table: one row per UTC day with placed and answered milliseconds. A call across UTC midnight is split at it. The log gives each one and the day's totals (`airtime: placed call PEER Ns; today placed Ns, answered Ns`), and the start-up line gives today's totals: `lease per call: on, 600s per placed call, dial attempts up to 120s; airtime today placed Ns, answered Ns (PATH)`. A restart keeps them. A failed save is logged and never stops a call.
- **What is charged (station #714).** The ledger gets our own TX time on the link, measured from Mercury's `PTT ON` / `PTT OFF` lines (station #713), when the TNC sends them. It gets the wall time as an estimate only when the TNC sent no PTT line on this control connection. For a call that connected, or an answered session, the figure is the link's count at its `DISCONNECTED`: the CALLs or the ACCEPT before `CONNECTED`, the session, and the teardown's drain. It is read after the teardown and is never less than the reading before it. Without a `DISCONNECTED` (the TNC was lost, or a stop cut the teardown), the reading before the teardown stands. A dial that never connects is charged the keydowns of its CALLs (`Dial::Failed`). So is a dial that ends with an I/O error, because a control write failed (station #754): `StationTnc::dial_error_tx` keeps its count, read before the final `LISTEN ON`, which starts a new count before its write. When an inbound call wins the race with our dial, our CALLs are in that session's count, so they are charged once, as answered. Without PTT lines, the dial's wall time is charged as placed, as before. The log line says which kind it used: `airtime: placed call PEER Ns measured TX (K keydown(s), Ws on the link); ...` or `airtime: answered PEER Ns estimated from wall time (no PTT lines); ...`. The ledger keeps totals only, not the kind. The lease and its overrun are still timed on the wall clock. A measured figure goes on the UTC day each keydown was keyed on (station #755): the meter keeps the count per UTC day, from the host's wall clock when each `PTT ON` / `PTT OFF` line is read, and a keydown open across midnight is split at it. The days add up to the figure exactly. The wall-time estimate is still split at UTC midnight back from when the call ended.
- The ledger keeps 400 UTC days before today (`KEEP_DAYS`, station #734): a year plus margin, so a day can be compared with the same day a year earlier. Older rows are deleted when the link opens the ledger (logged as `airtime: pruned N day(s) older than 400 days` when there were any; a failed prune is logged and metering goes on), and again on the first metered call of each new UTC day, inside a savepoint in that call's transaction (station #757): if only the prune fails, the call's airtime is still saved, the link logs `airtime: prune failed (REASON)` and keeps metering, and the next metered call tries the prune again.
- **Per-session account bytes (station #788).** Each session that runs, placed or answered, also gets one row in `ocp_session_usage`: when it ended, the peer, `placed` or `answered`, the airtime charged to the ledger for it (`airtime_ms`, with `airtime_measured` 1 for PTT time and 0 for the wall-time estimate) and the item bytes it moved each way (`item_bytes_sent`, `item_bytes_received`, partial items included). Beside it, `ocp_session_account_bytes` gives those bytes per local account and direction. The account is the Station's login, as for departures (`account_grants::recipient_account`): the local part up to the first `+`, lowercased, so `bob@`, `Bob+list@` and a domainless `bob` are one account. A sent item counts for its sender's account when the sender is in a local domain; a taken item counts in full once for each distinct local account among its recipients (a `%` or `!` routed address names none). Relay mail, a null sender, a sealed item and a partial item cut before its envelope ends count in the session's totals only. A session that ended early is saved with what it moved; a failed dial or a refused caller has no session and no row. A session the radio claim ended has `preempted` 1 and Mercury's backlog at the claim in `tnc_buffered_at_claim` (station #850; NULL when Mercury sent no `BUFFER`). Every other session has `preempted` 0 and NULL. A database from before #850 gets the two columns when the link opens, with its sessions as not preempted. Each session is saved in one transaction (`session usage: placed call PEER #ID: sent N B, received N B, N account row(s)` in the log), so a restart or a kill keeps it; a failed save is logged and never stops a call. Rows are kept for the ledger's 400 days and older ones deleted when the link opens. Counting only: no balance is kept and nothing is refused on these figures.
- `oceanmail-ocp state-check --state-db PATH` (station #733) also reports the ledger, read-only, in a second line: `airtime: today placed Ns, answered Ns`, `airtime: none yet` (no `ocp_airtime` table; the link makes it at start), `airtime: today unknown (REASON)`, or `airtime: refused (REASON)` with exit 1. The link refuses, and does not start on, an `ocp_airtime` that is not a table, whose primary key is not `utc_day` alone, that lacks `placed_ms` or `answered_ms`, or that has another `NOT NULL` column with no default; `CREATE TABLE IF NOT EXISTS` alone would keep such a table and every addition would then fail. A ledger whose row for today doesn't read back is not refused: the link starts and meters on it, and its start-up line says `today unknown`, so the check prints `airtime: today unknown (REASON)` with exit 0 and the doctor gives a WARN. `oceanmail-station-doctor` shows the line and prints FAIL for a refused ledger; its man page says how to move the table aside.

**Default: off.** Without `--state-db` there is no lease, each dial attempt waits 120 s as before, and nothing is metered (`lease per call: off (no --state-db)`).

Tests: `tests/ocp_station_routes.rs` (real process, fake TNC): a failed dial and an answered session are metered and a restart starts from the day's totals; with a 1 s lease and 3 attempts, the dial stops after the first attempt, no session runs and the peer backs off; without `--state-db` nothing is metered. `tests/ocp_station_ptt_airtime.rs` (real process, fake TNC sending PTT lines): a placed session and an answered session are charged their PTT time, a failed dial its keydowns, and a TNC with no PTT lines the wall time, which the log says. `tests/ocp_station_session_usage.rs` (two real Stations over a fake Mercury pair) checks each side's `ocp_session_usage` row and account rows for a local and a relayed item, and that they are still there after the sender is killed and restarted; `ocp_session_usage`'s unit tests and the binary's `session_moved_tests` cover saving, pruning, the one-transaction save and the attribution (a partial item, a cut envelope, repeated and routed recipients). `ocp_airtime`'s unit tests cover the lease grants, the overrun, the ledger and its check (each case compares the database's bytes before and after). `state_check_reports_the_airtime_ledger_without_changing_it` runs the real `state-check` on a readable ledger, no table and wrong columns, and the link on the wrong columns (it does not start); `tests/doctor_shell.rs` runs the doctor's `state_check_report` on each line.

## Band 2 selection (station #645)

With `--state-db PATH`, a call the Station places offers the items Band 2 fairness picks from the peer's queue, not simply the oldest (slice 3 of #21, ADR-008, Primary's D6 ruling).

- The budget is the lease's payload time after the dial, less `OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS` (default 30 s). At most `OCEANMAIL_BAND2_MAX_TURNS` items (default 16) go in one call.
- Each queued item belongs to its sender's account: a sender in one of the local mail domains (`--local-domains` or `station.conf`) is that account's own share; mail from any other sender is relay work, shared per sending domain, against the crew's mail by `OCEANMAIL_BAND2_LOCAL_WEIGHT` and `OCEANMAIL_BAND2_RELAY_WEIGHT`. Mail with a null sender, from a local domain with `%` or `!` in the local part (routed on elsewhere), or an item whose envelope can't be read, shares one `(unbound)` scope. Only each item's envelope is read for this (its first bytes; a version 2 body is never decompressed), and its size comes from the file.
- An item's airtime is its size at the route's rate. Once a call this Station placed to that peer has handed items over, the rate is measured (station #805, slice 4): the item bytes sent over the time from the start of the `items` phase until the peer's CUSTODY came back, so one turnaround is included and the rate is never faster than the link. It is taken over the route's last `OCEANMAIL_TIER_WINDOW_SAMPLES` calls together (default 5; total bytes over total time), at most 10 Mbit/s, and saved in the `ocp_route_throughput` table before it is used, so a restart keeps it. A call that sent nothing, got no CUSTODY back or ended before it leaves no sample. Until a route has a sample, or if the samples can't be read back, the rate is `OCEANMAIL_BAND2_ESTIMATE_BPS` (default 1000 bit/s); a failed save is logged and drops that sample. An item too big for a whole call still goes, alone, when its account is due.
- The charges are saved in the `scheduler_fairness_usage` table before the OFFER, so a restart keeps them. An item is charged when it is picked, whether or not the transfer completes, and its charge starts to decay only after the items picked up to it would have taken their estimated airtime, so back-to-back calls still alternate between accounts with a backlog: the ledger is the airtime given out, not airtime served (until measured throughput, slice 4). The budget is also capped so the picked items fit the 64 MiB a call holds in memory, so every charged item is offered. Items not picked stay queued for the next call. If the charges can't be saved, the call offers nothing and still pulls.
- The log says what each call offers and at which rate: `call PEER: band 2 offers N of M queued, Ss of Bs payload budget (measured R bit/s)` or `(estimated at R bit/s)`. The start-up lines give the settings and the samples: `measured throughput: N route(s) sampled, last 5 call(s) each` and `band 2 selection: on, up to 16 item(s) per call, 30s teardown reserve, cost at each route's measured rate, else estimated at 1000 bit/s`.

Calls the Station answers offer its queue for that peer oldest first, as before. **Default: off.** Without `--state-db` every call offers the oldest items first.

Tests: `tests/ocp_station_band2.rs` (real process, fake TNC that connects and reads the OFFER): two accounts with a backlog share one call instead of the older one's mail going first, and after a restart the account served last waits for the one that was not. `tests/ocp_station_band2_measured.rs` (two Stations over a fake Mercury pair): the first call is costed at the estimate and leaves a sample, and after a restart the next call is costed at the measured rate. `ocp_scheduler`'s unit tests cover the scopes, the estimate and the saved charge; `ocp_throughput`'s cover the sample, the window, the bounds, a restart, cleared and unreadable samples, and a failed save.

## Forward error correction crate (station #371)

OCP 0.3 FEC uses Reed-Solomon erasure coding from the `reed-solomon-simd` crate (Leopard-RS algorithm, GF(2^16), O(n log n)), chosen in the squad-ops proposal `situation-room/proposals/fec-raptorq-replacement.md` (owner-approved) instead of RaptorQ, which the patent register bars. The crate is MIT AND BSD-3-Clause and is pinned exactly (`=3.1.0`, ADR-028 rule 2). The OCP encoder and decoder built on it are `ocp::fec` (below).

- **Checked on both architectures.** `rust-cross-arch.yml` runs the crate's own test suite on x86_64 and on native aarch64. Cargo cannot test a non-member dependency in place, so the job copies out the exact source the workspace resolved and tests it against the lockfile the crate ships. The same job runs `ocp/tests/fec_smoke.rs`: a round trip that repairs as many lost shards as there are recovery shards and fails with one more, plus recovery shards from the SIMD engine (Neon on aarch64, AVX2 or SSSE3 on x86_64) that must match the portable engine byte for byte.
- **Fallback: `reed-solomon-novelpoly`.** `reed-solomon-simd` has a single maintainer. If it is abandoned or an advisory goes unfixed, the fallback is `reed-solomon-novelpoly` (Parity, Apache-2.0 AND MIT, 2.0.0), which implements the same Lin-Chung-Han novel-polynomial-basis construction over GF(2^16). `reed-solomon-simd` already benchmarks against it (a dev-dependency). Whether the two produce the same shards for the same input is not checked yet. The broadcast FEC vectors (below) now make that check mechanical: a swap is wire-compatible only if `ocp/tests/vectors/ocp-0.3-broadcast-fec.hex` still passes byte for byte (ocp-draft §10.2).

## Broadcast FEC (station #372)

`ocp::fec` is the OCP 0.3 broadcast erasure code of `oceanmail-project` `docs/specifications/ocp-draft.md` §10 (station #370). An item is cut into K original shards of T bytes, plus as many repair shards as the sender likes, and any K distinct shards rebuild it. Nothing sends or receives broadcasts over Mercury yet, a durable shard store is station #378, and nothing makes a broadcast item authentic (AUTH-7).

- **Codec:** `reed-solomon-simd`'s low-rate codec (`rate::LowRateEncoder` and `LowRateDecoder`), so repair shard j is the same bytes whatever repair count encoded it, and a later pass just sends new indices (`repair_shards_do_not_depend_on_the_repair_count`). The default encoder would change the repair shards with the count.
- **Frame:** one shard per Mercury broadcast frame, 18 bytes of overhead: `fmt` 0xB1, an 8-byte tag (the start of the item fingerprint), a u24 size, a u16 index (below K original, else repair j = index − K), the shard, then CRC-32C over the rest. T is the frame length minus 18: 36 on DATAC4, 108 on DATAC3. CRC-32C is a 256-entry table in `fec.rs`, pinned by its check value, rather than a new dependency.
- **Item cap:** `BROADCAST_ITEM_MAX_BAND0` = 16 KiB, a named, tunable default (owner, 2026-12-11). `Encoder::new` and `Receiver::new` take the cap to use. A 16 KiB item at T = 36 is K = 456.
- **Receiver:** `parse_frame` applies §10.4 rules 1 to 5, and `Receiver::ingest` the rest: over-cap frames are dropped and not stored, and their shard bytes are never copied (`parse_shard` borrows them from the frame; station #145), shards are kept per item key (tag, size, T), a repeated index is ignored and the first copy kept, fewer than K shards is `Ingest::NotYet` (not an error), and K shards rebuild the item. The item is handed on only if its fingerprint starts with the tag. On a mismatch the bytes and that set of K are thrown away, and the next try waits for K shards with indices not taken before, so sets never share a shard and one bad shard costs one set of K wherever it arrives. After `MAX_REBUILDS` (8) failed sets the key's shards are freed but the key is not remembered, so a later carousel pass starts it over. The same happens sooner when a failed set leaves fewer than K untaken indices below K + `repair_window` (more than the window taken), since no new set could form: at the first failed set for a window of 0, at the second for K = 3 with a window of 4 (station #882). Rebuilt keys are remembered for rule 9 up to `MAX_DONE` (4096), oldest forgotten first; rule 9 is per item key, so the same item at another T is reported again and callers dedupe by fingerprint. At most `DEFAULT_MAX_PARTIALS` (100) partial items are kept by default, and the oldest is expired first.
- **Memory (station #459):** what the receiver holds and allocates for one item is a fixed multiple of its cap, whatever a sender sends. A partial item keeps its current set in one buffer of K × T bytes, the shard indices, and one bit per index the key can take: at most 2 × cap + 4 KiB (34 KB at T = 2, K = 8192). A rebuild's decoder work area is next_power_of_two(next_power_of_two(K) + j + 1) × round64(T) for the highest repair index j, so the receiver drops repair indices at or past `repair_window(K, T, cap)`, the most that fit `DECODE_WORK_PER_CAP` (8) × cap. That is 128 KiB at the Band 0 cap. A shard larger than the cap is dropped too. The window is 1536 repair indices for a 16 KiB item at T = 36 (K = 456), 768 at T = 108 (K = 152) and 192 at T = 492 (K = 34), and 0 at T = 2 with K = 8192, where an item rebuilds from originals only. Cost: a carousel sender gets K + window distinct shards per item for this receiver, so about 4 disjoint sets of K for a near-cap item at T = 36 and 6 at T = 492, rather than `MAX_REBUILDS`. Senders that want every listener to use a repair keep j below the window, which is a function of size, T and the cap only (an ocp-draft §10.4/§10.5 note for Cally). `tests/fec_memory.rs` measures this with a counting allocator.
- **Vectors:** `ocp/tests/vectors/ocp-0.3-broadcast-fec.hex` holds §10.6 V1 to V5. `vectors_file_is_what_the_encoder_makes` regenerates the file and compares it (`OCP_WRITE_VECTORS=1` rewrites it), and `vectors_decode_as_the_spec_says` checks what each vector pins.
- **Tests:** `ocp/src/fec/tests.rs`. Property cases are fixed-seed: 40 random items up to the cap, at T = 36, 108 and 492, each fed a random K of originals and repairs in random order with a one-bit-corrupted copy of every frame first. Plus a forged shard with a good check at any arrival position in the first K (station #447 review), the rebuild bound and a later pass after it, the rule 9 memory limit, duplicates, keys that must not mix, the cap and expiry, and the station #459 repair window, a T = 2 item at the cap and a shard above the cap.
- **Durable shard store (station #378):** `ocp::fec_store::ShardStore` wraps a `Receiver` so shards survive a restart. Each key has one append-only log, `<store>/<tag hex>-<size>-<T>.shards`: a 24-byte header (magic `OCPFECS1`, the key's first-shard time and its place in arrival order), then one record per shard taken, a big-endian `u32` length and the frame as heard (CRC included). A key's file is made whole (temp name, fsync, rename, folder fsync) with its first shard; later shards are appended and fsynced, all before `ingest` answers. `open` replays keys oldest first and each key's records in arrival order, so rule 8's spent sets stay spent, cuts a file at its first torn or damaged record, and removes leftover temp files. The shard that completes an item is fsynced like any other before the item goes to the caller's `deliver`, and the file is removed only after `deliver` returns `Ok`, so a crash inside or after `deliver` delivers it again at the next open (station #144): callers dedupe by fingerprint. If `deliver` fails, the item is held, in memory and on disk and never expired, until `deliver_pending` or the next open delivers it; at open the other keys still load. Partial items expire `DEFAULT_PARTIAL_TTL` (7 days: passes can be a day or more apart) after their first shard, and past `max_partials` the oldest partial goes (held items only when no partial is left). A key's file is at most (K + `repair_window`) × (T + 22) + 24 bytes: under 12 times the cap (the worst case is T = 2), about 7 times at T = 36, one inode per key. Tests: `ocp/src/fec_store/tests.rs`, including a child process killed with `abort` after six shards whose shards then count toward K, and one killed inside `deliver` whose item the next open delivers.
- **Receive from Mercury (station #839, slice E3 of #823):** `ocp::broadcast` reads Mercury's broadcast port (8100, KISS, Mercury `docs/TNC.md` "Broadcast Port"). A sender writes one shard frame as one KISS data frame (command `0x00`, `0x01` or `0x02`); Mercury pads it to the modem frame, and the listener gets the original bytes back with the sender's command. Station messages (`0x03`, `CMD_MODEM_FRAME`) and frames that don't start with `0xB1` are counted and left alone. `KissDecoder` bounds a frame at 4 KiB and drops a longer or badly escaped one whole. `BroadcastRx` feeds a `fec::Receiver` with two local limits on partial items: the count (`DEFAULT_MAX_PARTIALS`, the oldest goes) and an age from the first shard (`DEFAULT_MAX_AGE`, 1 hour, checked as each shard arrives). This is in memory: the durable `ShardStore` above is for a Station that keeps shards across a restart. `Listener` gives each rebuilt item by fingerprint; what it is and whether to trust it is the caller's (AUTH-7). `cq_heard` reads Mercury's `CQFRAME <call> <bandwidth>` control line, which comes on the control port, not the broadcast port. Nothing here transmits, and nothing in the daemon uses it yet (E4 and E9). Tests: `ocp/src/broadcast/tests.rs`, against a fake Mercury only: shards in any order, losses up to the repair count, a forged shard with a good CRC caught by the fingerprint, both partial limits, and a socket stream with station messages mixed in. No RF claim.
- **Fuzz:** the `fec_frame` target (`ocp/fuzz`) runs the parser with a re-encode round trip, then a receiver. The `fec_shards` target (station #383) feeds one receiver whole sequences of frames through to the decoder, and bounds its heap with a counting allocator: what a partial item keeps, and the peak while one frame is handled. Since station #459 both bounds are fixed multiples of the cap: 2 × cap + 4 KiB per partial item, and `DECODE_WORK_PER_CAP` × cap + 2 × cap + 16 KiB per frame.

## Evidence

- Custody = "the next hop holds a fingerprint-verified durable copy" (ADR-005). Never delivered, never read.
- Unit tests: STATIC/UNIT. Interop over pipes: INTEGRATION. S0 runs: SIMULATOR, not on air.
