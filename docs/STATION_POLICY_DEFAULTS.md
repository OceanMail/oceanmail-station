# Station policy defaults (provisional)

The scheduler, delivery-repair and radio-borrow modules take every tuning
value as an explicit input; ADR-005, ADR-007, ADR-008 and ADR-012 leave the
numbers to measurement. `src/station_policy.rs` gives each value one
provisional default so the daemon can load and use the policies, and reads an
override for each from the environment (on a packaged Station:
`/etc/default/oceanmail-station`, where every setting is listed commented out).

These are **placeholders, not measured results and not decisions.** They lean
conservative: patient repair, few automatic resends, short radio windows. The
owner decision on real values is tracked in a `needs-primary` issue; changing a
default is a one-line edit in `src/station_policy.rs`.

The daemon validates every value through its module's own constructor at
start. A value the module rejects (for example a backoff cap below its base,
or a guard time wider than half the window) stops the daemon with the
variable's name. The startup log line `policy: ...` lists any overrides.

Evidence: STATIC/UNIT only (`cargo test station_policy`). The only values a
dispatcher uses so far are the `OCEANMAIL_ROUTE_BACKOFF_*`,
`OCEANMAIL_LEASE_*` and `OCEANMAIL_BAND2_*` ones: `oceanmail-ocp station
--state-db` reads them from its own environment for the backoff between the
calls it places (#625), the lease each of those calls holds (#643), and the
Band 2 choice of what each call offers (#645). Nothing here is RF
permission.

## Values

| Variable | Default | Meaning | Why this value |
|---|---|---|---|
| `OCEANMAIL_REPAIR_PATIENCE_SECS` | 86400 (24 h) | Wait after a handoff before an attempt counts as stale (ADR-005) | ADR-005: a vessel or return path "may legitimately be unavailable for hours or longer". A day covers a missed check-in cycle and a night of poor propagation. |
| `OCEANMAIL_REPAIR_PROBE_BACKOFF_BASE_SECS` | 21600 (6 h) | First wait after an unanswered status probe; doubles each time | Probes are small but still airtime; four a day at most while uncertain. |
| `OCEANMAIL_REPAIR_PROBE_BACKOFF_CAP_SECS` | 172800 (48 h) | Longest wait between unanswered probes | Keeps a long-silent peer from being probed more than once every two days. |
| `OCEANMAIL_REPAIR_MAX_UNANSWERED_PROBES` | 5 | Unanswered probes in a row before "Delivery unconfirmed" | With the backoff above, about 4 to 5 days of silence before asking the user. |
| `OCEANMAIL_REPAIR_MAX_REINJECTIONS` | 2 | Automatic new attempts (same logical message, new epoch) | Bounded per ADR-005; enough to survive one lost relay, not enough to flood. 0 means probe only. |
| `OCEANMAIL_ROUTE_BACKOFF_BASE_SECS` | 60 | First wait after a failed route attempt (ADR-008 admission) | About the time a lab modem link needs to tear down and settle, with margin. |
| `OCEANMAIL_ROUTE_BACKOFF_CAP_SECS` | 3600 (1 h) | Longest wait between attempts on a failing route | A failing route is retried at least hourly, so a recovered path is not left idle for long. |
| `OCEANMAIL_BAND2_LOCAL_WEIGHT` | 1 | Band 2 share for the Station's own crew | ADR-008 records equal local/relay shares as the initial policy. |
| `OCEANMAIL_BAND2_RELAY_WEIGHT` | 1 | Band 2 share for relay work | As above. |
| `OCEANMAIL_BAND2_MAX_TURNS` | 16 | Items selected in one Band 2 call before the caller reconsiders | Small enough that Emergency work and new arrivals are looked at often. |
| `OCEANMAIL_LEASE_SECS` | 600 (10 min) | Length of one transport lease | A starting point only; `LEASE_CONTROLLER.md` keeps lease length an explicit input, not a fixed rule. |
| `OCEANMAIL_LEASE_CONTROL_CAP_SECS` | 120 (2 min) | Normal control (Band 1) allowance inside one lease | 20 % of the lease, leaving most of it for payload. |
| `OCEANMAIL_LEASE_TEARDOWN_RESERVE_SECS` | 30 | Kept back from a call's payload time for the session's close (custody, END, BYE); must be shorter than the lease | Band 2 never fills a lease to its edge; a session is still never cut (#21 D5). |
| `OCEANMAIL_BAND2_ESTIMATE_BPS` | 1000 | Link rate Band 2 assumes to turn an item's bytes into airtime on a route with no measured throughput yet (station #805, #21 slice 4). A measured rate is capped at the same 10 Mbit/s | ADR-007's Tier 3 lower bound (1 kbps): a middling HF link, neither the best nor the worst case. Never 0, and at most 10 000 000 (10 Mbit/s, `BAND2_ESTIMATE_BPS_MAX`, station #749): far above any HF modem, so a larger value is a typo and the start fails with `RateTooHigh`. Near 5·10¹¹ bit/s a call's Band 2 budget would round to 0 ms and a placed call would offer nothing. |
| `OCEANMAIL_TIER_MIN_BPS` | 100,300,1000,3000 | Lower bounds of Tiers 1 to 4 in delivered bit/s | ADR-007's initial values (0.1, 0.3, 1 and 3 kbps). |
| `OCEANMAIL_TIER_PAYLOAD_PCT` | 400,200,150,120,100 | Scheduler cost multiplier for payload, Tier 0 to 4 | Cost rises as capacity falls (ADR-007); survival is 4x. |
| `OCEANMAIL_TIER_RELAY_PCT` | 200,150,120,100,100 | Extra multiplier for relay work, Tier 0 to 4 | Own crew's mail first on a poor link; no penalty on good links. |
| `OCEANMAIL_TIER_WINDOW_SAMPLES` | 5 | Throughput samples the tier estimate averages, and the placed calls per route whose measured throughput costs Band 2 items (station #805) | One burst or one stall cannot move the tier, or a route's cost, on its own. |
| `OCEANMAIL_TIER_SAMPLE_MAX_AGE_SECS` | 21600 (6 h) | A route's throughput sample older than this no longer counts toward its tier (station #817). A route with no fresh sample is unknown, which the daemon applies as survival | HF propagation changes over hours; an old measurement is no evidence of the link now. Never 0. |
| `OCEANMAIL_TIER_MIN_SAMPLE_BYTES` | 4096 | A sample of fewer item bytes does not count toward a tier (station #817) | Every sample includes one turnaround, so a call with a few small items reads far below the link and would make a quiet good route look like survival. It still costs Band 2 items (station #805). |
| `OCEANMAIL_TIER_SURVIVAL_SMALL_BYTES` | 1024 | In Tier 0, a relay item of at most this many bytes stays eligible (ADR-007 survival relay rule, "a very small message") | About 80 s at the Tier 1 bound: small enough not to make the Station a transit carrier. |
| `OCEANMAIL_TIER_SURVIVAL_STRANDED_SECS` | 86400 (1 day) | In Tier 0, a relay item queued at least this long stays eligible (ADR-007 survival relay rule, "stranded or excessively aged traffic") | The same day as `OCEANMAIL_REPAIR_PATIENCE_SECS`: mail that has waited a day should not wait for propagation to recover. |
| `OCEANMAIL_BORROW_VOICE_LOOKBACK_SECS` | 300 (5 min) | Crew-channel activity this recent postpones a borrowed window (ADR-012 rule 1) | A pause in a voice net is often a minute or two; five minutes avoids cutting into one. |
| `OCEANMAIL_RENDEZVOUS_EPOCH_UNIX_MS` | 1767225600000 | UTC start of window 0 (2026-01-01T00:00:00Z) | Any fixed instant works; the same on every Station. |
| `OCEANMAIL_RENDEZVOUS_INTERVAL_SECS` | 1200 (20 min) | Time between window starts | ADR-012's own worked example uses 20-minute windows. |
| `OCEANMAIL_RENDEZVOUS_LENGTH_SECS` | 300 (5 min) | Length of one window | Room for announcements and a few directed exchanges; borrows the crew's radio for a quarter of the time at most. |
| `OCEANMAIL_RENDEZVOUS_GUARD_SECS` | 5 | Clock error allowed per Station | GNSS or NTP time is well inside this; leaves 290 s to transmit in. |
| `OCEANMAIL_GATEWAY_MODE` | off | Gateway mode: `full`, `minimal` or `off` (station decisions §15) | Internet access alone does not make a Station a gateway, so the default offers no ordinary third-party gateway service. Emergency traffic is accepted in every mode (§16). |
| `OCEANMAIL_GATEWAY_ADVERT_TTL_SECS` | 900 (15 min) | How long one "Internet link up" observation keeps the gateway advertisement alive (Full mode only) | Long enough to ride out one missed link check; short enough that a gateway that lost its uplink stops being chosen within a quarter hour. |

**Gateway (station #204, gate G-7 row GRID-4).** `src/gateway_policy.rs`
holds the rules: only Full advertises, and only while the Internet link is
up. Each advertisement expires at the last link-up observation plus the TTL,
and a link seen down ends it at once. Full accepts ordinary third-party gateway work.
Minimal accepts it only as a fallback, when no Full gateway is available or
the work has stalled; what counts as stalled is still open policy (§15), so
the caller decides. Off refuses it. Emergency is accepted in every mode while
the link is up. Nothing probes the link or sends the advertisement yet.

The `OCEANMAIL_RENDEZVOUS_*` values must be identical on every Station or
windows will not line up. Overriding them on one boat takes it off the shared
schedule; they belong in a signed network profile once one exists.

## Mail storage (station #211, gate STO-7)

The storage values are `oceanmail-ocp station` options, not
`oceanmail-station` variables; set them through `OCP_OPTS` in
`/etc/default/oceanmail-ocp`. See `docs/OCP_RUST.md` "Inbound spool limits".

| Option | Default | Meaning | Why this value |
|---|---|---|---|
| `--max-total-bytes` | 268435456 (256 MiB) | Mail held inbound, from all peers | Stands for the spec §7 mail space of about 2× a month's sendable volume. |
| `--max-relay-bytes` | 134217728 (128 MiB) | Relay mail held inbound (no recipient in the local domains); must be below `--max-total-bytes` | Spec §7: relay cap about 1× or 0.5× a month's volume. 1× is half the total; 0.5× would be a quarter. Spec OPEN-12 (d) (setting or fixed value) is open, so it is a setting. |

The relay share counts relay mail held inbound and queued onward
(`SPOOL/in` and `SPOOL/out/PEER`), not relay copies already sent on, which
are the relay retention's (#117). Local mail is never refused for the relay
share and never expires.
