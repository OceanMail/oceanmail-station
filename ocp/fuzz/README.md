# OCP fuzz targets

cargo-fuzz targets for the OCP wire and session parsers (station #119):

| Target | Input |
|---|---|
| `frame` | the frame reader, arbitrary bytes |
| `hello`, `offer`, `want`, `custody` | one message body each |
| `responder` | a whole responder session fed arbitrary caller bytes |
| `caller` | a whole caller session fed arbitrary responder bytes |
| `mail_item` | the OCEANMAIL-MAIL item parser, v1 and xz-compressed v2 (station #334) |
| `mail_head` | `message_head`, the bounded header decode for custody records, with a cap taken from the input: no panic, a v2 head never longer than the cap, the same envelope refusals as `parse_mail_item`, and the same header as the whole-item parse (station #710) |
| `omail` | the OMail object 0.1.0 decoder (station #656): no panic, an accepted object encodes back to exactly its input (strict, canonical CBOR), and its body decompresses under a cap or fails by name |
| `auth_hello` | the OCP 0.3 HELLO extension decoder (station #335) |
| `auth_session` | 0.3 responder and caller sessions with lab link keys, including a responder past a real first flight reading tagged messages (station #335) |
| `fec_frame` | one OCP 0.3 broadcast FEC shard frame: the parser (ocp-draft §10.4 rules 1 to 5) with a re-encode round trip, then a receiver (station #372; the decoder is #383) |
| `fec_shards` | a broadcast FEC receiver fed a whole sequence of shard frames (wrong lengths, duplicate and out-of-range indices, mixed keys, truncated and resealed frames) through to the decoder: no panic, a rebuilt item matches its size and tag, and a counting allocator bounds the heap per partial item and per frame (station #383) |

The 0.3 targets use fixed, published, lab-only link keys for N0 and N1
(`FIXED_KEYS` in `src/lib.rs`), so seeds recorded by the `seeds` example carry
the key ids and handshake every fuzz process expects. Anyone can read these
secrets: never copy the fuzz keys to a lab Station.

STATIC / UNIT evidence only: no radio, no network peer.

## Run

cargo-fuzz needs nightly. From `ocp/fuzz`, with the toolchain and version
CI pins in `.github/workflows/ocp-fuzz.yml`:

```sh
cargo +nightly-2026-12-08 install --locked cargo-fuzz --version 0.13.2
cargo +nightly-2026-12-08 run --locked --example seeds     # fresh seeds into corpus/
cargo +nightly-2026-12-08 fuzz run frame corpus/frame -- -max_total_time=60
```

A crash stops the run and writes the input to `artifacts/<target>/` (ignored
by git; never commit or post it).
Reproduce with `cargo +nightly-2026-12-08 fuzz run <target> artifacts/<target>/<file>`.

## Corpus

`corpus/<target>/` holds a minimised corpus per target, committed to the
repository (station #333, gate OCP-8). Every CI run starts from it, adds the
fresh seeds from `examples/seeds`, and fuzzes on top. Files are named by the
SHA-1 of their content, as libFuzzer names them.

A fuzz run adds new inputs to `corpus/<target>/`. Don't commit those as they
are. To refresh the committed corpus, fuzz for a while, minimise, and commit
the result:

```sh
cargo +nightly-2026-12-08 fuzz cmin <target> corpus/<target>
```

`git clean -fd corpus/` drops a local run's additions instead.

## CI

`.github/workflows/ocp-fuzz.yml` fuzzes every target for 60 s on pull
requests and pushes to main that touch `ocp/`, and for 1 h each night (gate
OCP-8: at least 1 h per target, no crash). A `workflow_dispatch` with
`long` set runs the 1 h version on demand. A crash fails the job. The CI log
shows only the target, the panic message and libFuzzer's error kind (for
example `deadly signal` or `timeout`). The full fuzzer output, which includes
the crashing input, stays on the runner, and nothing is uploaded: the
repository is public (captain ruling, squad-ops #24). To get the input, rerun
the target locally from the committed corpus (see Run).

What a crash log can contain (station #391): never the raw input bytes, but
the panic message is printed (up to four lines), and it can quote text taken
from the input. For example, `mail_item` calls `expect` on a parse result, so
a panic there prints the `Err`, and a `parse_mail_item` error can quote a bad
header line or sender address. The fuzzer makes those inputs, so they are
not real mail. Still, read a crash log as possibly holding fragments of the
crashing input. That is one more reason the input stays on the runner. Triage a
security-relevant crash in the private security-audits repository, not in a
public issue.

## Temp dirs

Each fuzz process keeps one item store at `<temp dir>/ocp-fuzz-store-<pid>`,
emptied before every input but not removed when the process exits. Delete
leftover `ocp-fuzz-store-*` dirs after a run.
