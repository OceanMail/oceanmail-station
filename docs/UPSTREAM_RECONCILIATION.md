# HERMES / Mercury reconciliation — 2026-09-26

> **Historical.** The Station runs on OCP only since 2026-12-08. HERMES
> (`uucpd`/`uuport`/`uuxcomp`), its temporary patch and the Taylor UUCP fork
> were removed; files named below are in Git history. Mercury remains, at the
> pin in [UPSTREAM_BASELINE.md](UPSTREAM_BASELINE.md).

These inputs merged on 2026-09-26 in
[Station PR #3](https://github.com/OceanMail/oceanmail-station/pull/3), based on
public main `77974bc617b07a707e9381399477eae93061f645`. The public PR records
checks and exact source/run identities. No upstream issue/PR was submitted by this work.

## Exact inputs

| Component | Historical | Selected / comparison input |
| --- | --- | --- |
| HERMES | `5c76adff754de49c0b934c7fd7bddf7619b0c3d6` | `bf57ef14306b5788cdd1d3c2247d6552a631521c` |
| Mercury | v1.9.13 `4eac25e06a0c88996621bc74af5b7b2f0d353848` | v1.9.27 `2433fa0d2141af4671b5b0d0391566667720c1c5` (2026-12-04; previously development `638193b9a9cc5ab15f272805af116e94b2fdf4c6`) |
| Mercury earlier comparison | `f8e3935909f845e99d783b7ff99be86c4cebb910` | superseded as a selection target |
| Mercury latest release | v1.9.15 | `8a47831882c9751b1fee5bcbf5f9de11fb46ac4b` |

Selected combined input: exact current HERMES + the explicit temporary retirement
patch + unmodified current Mercury. HERMES `uuxcomp`/`crmail` use the same current
SHA without a patch. All runtime build paths and evidence headers use these pins.

## HERMES refresh — 2026-12-04

HERMES advanced from `0fee4a53f54074ad6237b9fa1083a272cac89f60` to
`bf57ef14306b5788cdd1d3c2247d6552a631521c`. Between them the only changed `uucpd/`
file is `uuport.c` (upstream #29/#30: link-up timeout 40 s → 180 s; #31: wait for
the previous session's cleanup before starting). `vara.c`, `call_uucico.c`,
`uucpd.c`, `uucpd.h`, `net.c`, `shm.c` and `shm.h` are byte-identical, so the
retirement defects the patch addresses are unchanged upstream.

The temporary patch was refreshed: seven file hunks are unchanged; `uuport.c` is
re-expressed on the new upstream file. It keeps upstream's `TIMEOUT 180`, replaces
#31's `clean_buffers`/`uucico_active` startup wait with the existing
`bridge_claim()` gate (a session still holding the link holds the bridge slot, so a
new uuport fails closed and uucico retries), and drops the now-unused
`connector_aux` and `started`. The signal handler still never calls `exit()` or
writes shared state.

`compare_upstream.py` on `bf57ef1`: unmodified upstream still fails the same 7 of 9
probes; patched passes 9 of 9; no expected-result changes were needed.
`run_tests.py --tsan --repeat 10` on the patched tree passes. This is STATIC / UNIT
evidence only; combined Phase 4I acceptance must be re-run on the exact PR head.
Mercury and Taylor UUCP inputs are unchanged by this refresh.

## Upstream findings

HERMES since the old pin adds pre-agreed startup (`8c40edf`, off by default),
service packaging, and late/duplicate DISCONNECTED handling (`d49979e`, `971ac57`,
`872709d`). These changes do not join old bridge workers, serialize RX/TX with
retirement, invalidate retained TX generations, drain stale socket data or fix
`tcp_read` negative/EINTR handling. The unchanged ring and bridge lifecycle paths
remain vulnerable in the executable comparisons; commit descriptions alone were
not treated as evidence of resolution.

HERMES also rewrites email-header handling and removes libcmime (`7ac4fbc`), with
a build-time raw-mail option (`e358109`). The default compressed path is retained.
The libcmime build, compatibility patch and distribution notices are removed from
the new image because that dependency no longer exists; historical evidence stays
in Git. Phase 3A and returned-mail acceptance gate the changed upstream parser.

Mercury after v1.9.13 changes ARQ turn contention, connect-during-teardown, broadcast
framing, audio/PTT paths and the UI WebSocket implementation. The normal
shutdown fix (`78d3e6a`) is included in released v1.9.15. Later development adds
forced-exit unkey (`9e58d4b`, `4e7c255`), stale-RX isolation (`bab3040`, `f7a3d70`),
ended-session resurrection prevention (`26c82a1`), and turn/disconnect listen-before-
transmit and combined ACK/data changes. It reverts the enlarged ALSA/Pulse buffer,
adds RTP audio and compiler/linker flag propagation. The latter features are not
enabled by OceanMail. OpenSSL development support is included for current builds.

These post-release lifecycle fixes justify evaluating development head rather
than promoting the earlier comparison revision or v1.9.15 just because either was
previously tested. The VARA-compatible TCP interface remains the integration
boundary. No Mercury patch is carried.

## Fresh validation and acceptance

`upstream-regression.yml` compares four HERMES variants and builds/tests all four
Mercury revisions above, including deterministic Pulse byte transfer for each.
The normal, ASan/UBSan and TSan retirement suites retain exact logs/results.
The existing required `auth`, `phase3a`, `phase4i` job identities are preserved.
The combined `phase4i` job adds durable interrupted-transfer retry before its
unchanged returned-receipt acceptance. All run on GitHub-hosted Ubuntu 24.04 with
credential-free checkout and pinned Actions.

Local diagnostics: current Mercury builds and passes 465 upstream unit tests.
Current unmodified HERMES fails retained TX, stale tail, in-flight RX, delayed
bridge and three TCP error probes while basic greeting/binary controls pass.
The replacement corrects those probes. The merged public PR records passing checks for its final head.
Those results do not establish acceptance for later revisions.

The first combined run with current upstream delivered the original mail exactly
but exposed an obsolete lifecycle-parser assumption: raw duplicate DISCONNECTED
notifications were counted even when HERMES explicitly logged that it ignored
them after cleanup. The permanent parser now cancels only a notification paired
with that exact upstream acknowledgement. Missing cleanup, a genuine later
disconnect, a new connection and live bridge processes still block readiness;
thirteen parser/gate regressions preserve these gates. Failed runs remain in PR history.

STATIC / UNIT is distinct from INTEGRATION. No LIVE / PRODUCT, physical RF,
preemption, Broadcast or production-security qualification is claimed.

## Implementation and upstream follow-up

The implementation contains the isolated retirement fix, lifecycle/net regressions,
provenance and limitations, including duplicate/late-disconnect coverage against
current upstream. The old small patch remains only as a test fixture.

The restart regression addresses a startup defect:
daemon startup now atomically preserves/excludes live bridge and daemon claims
before replacing shared memory. A new process-death/restart regression covers it.

Mercury coverage includes exact-source verification, upstream tests, the container
retry path and actual container provenance through the normal build and permanent
comparison workflow. Revision `f8e3935` is a comparison input, not the default.
No Mercury downstream fork is introduced.

A focused HERMES upstream report is warranted: the reproducible comparison has
affected SHA, expected/actual bytes, real bridge lifecycle, proposed patch and
before/after results. Review is needed for adoption and remaining ring owner-death
and untagged-stream limits. Mercury's related lifecycle defects already have
upstream fixes; no additional Mercury report is indicated by local passing tests.
Any fresh acceptance failure must be investigated before that conclusion is final.

The remaining reason unmodified upstream cannot be selected is the reproducible
HERMES lifecycle/TCP defects. Removal criteria are in the
[patch notice](https://github.com/OceanMail/oceanmail-station/blob/7de95a82422f991997ec047d677655ba799b41ac/lab/phase1/HERMES_PATCH_NOTICE.md) (removed in #94; link is to the last commit that had it): upstream must pass unmodified,
then remove patch/application, retain regressions, and rerun combined acceptance.
