# Grid tests over Mercury broadcast frames

**Simulator only, never on-air evidence.** First scripts from 2026-12-23. They are starting points, not reviewed harness code.

Build the toolchain with `../setup.sh`, then set `S0_MERCURY` and `S0_WATTERSON` as it prints. Output goes to `$GRID_OUT` (default `/tmp/grid`).

- `one2many.py PROFILE SLOT SEED`: one Station sends a call-sign announcement (`CQFRAME`), a text broadcast and a station message; three others listen. Then one addressed session, with a third Station on `MONITOR ON`.
- `relay5.py RULE TOPOLOGY PROFILE SEED SLOT`: sender, destination, two good relays and one that wrongly believes it can reach the destination. `RULE` is `A` (cancel on hearing a forward) or `B` (hold, retry, cancel only on a receipt). `TOPOLOGY` is `hear` or `hidden`. Results of 30 runs: `relay5-results-2026-12-23.jsonl`.

- #764 grid tests: `answers.py` (many answers), `discovery.py` (discovery and overhead), `hidden.py` (hidden Stations), `poll.py` (addressed-only cost), on the shared harness `gridlab.py`. `model.py` scales them to 40 Stations; its output is labelled MODEL. Findings: `REPORT.md`. Results: `results/`.

- #873 scanning the data channels: `scansim.py` (S0 with channels and a retune time), `scan.py` (scanner and caller), `scan_table.py` (tables). Findings: `SCAN.md`. Results: `scan-results-2026-12-31.jsonl`.

Give each parallel run its own `SLOT` number. `GRID_SPEED` below 1 paces the simulator slower than real time, which changes only wall time.
