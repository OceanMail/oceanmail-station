# Grid tests over Mercury broadcast frames

**Simulator only, never on-air evidence.** First scripts from 2026-12-23. They are starting points, not reviewed harness code.

Build the toolchain with `../setup.sh`, then set `S0_MERCURY` and `S0_WATTERSON` as it prints. Output goes to `$GRID_OUT` (default `/tmp/grid`).

- `one2many.py PROFILE SLOT SEED`: one Station sends a call-sign announcement (`CQFRAME`), a text broadcast and a station message; three others listen. Then one addressed session, with a third Station on `MONITOR ON`.
- `relay5.py RULE TOPOLOGY PROFILE SEED SLOT`: sender, destination, two good relays and one that wrongly believes it can reach the destination. `RULE` is `A` (cancel on hearing a forward) or `B` (hold, retry, cancel only on a receipt). `TOPOLOGY` is `hear` or `hidden`. Results of 30 runs: `relay5-results-2026-12-23.jsonl`.

Give each parallel run its own `SLOT` number.
