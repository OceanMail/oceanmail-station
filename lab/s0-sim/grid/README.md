# Grid tests over Mercury broadcast frames

**Simulator only, never on-air evidence.** First scripts from 2026-12-23. They are starting points, not reviewed harness code.

Build the toolchain with `../setup.sh`, then set `S0_MERCURY` and `S0_WATTERSON` as it prints. Output goes to `$GRID_OUT` (default `/tmp/grid`).

- `one2many.py PROFILE SLOT SEED`: one Station sends a call-sign announcement (`CQFRAME`), a text broadcast and a station message; three others listen. Then one addressed session, with a third Station on `MONITOR ON`.
- `arm_broadcast.py --ocp-bin BIN --profile P --seed S --out FILE` (station #840): the Station binary sends a 2 KiB item as OCP broadcast FEC, pass by pass, to three listeners running `oceanmail-ocp broadcast-listen`. Results and table: `ONE2MANY.md` section 8, rows in `broadcast-840-2026-12-29.jsonl`. Tests: `test_arm_broadcast.py`.
- `relay5.py RULE TOPOLOGY PROFILE SEED SLOT`: sender, destination, two good relays and one that wrongly believes it can reach the destination. `RULE` is `A` (cancel on hearing a forward) or `B` (hold, retry, cancel only on a receipt). `TOPOLOGY` is `hear` or `hidden`. Results of 30 runs: `relay5-results-2026-12-23.jsonl`.

- #764 grid tests: `answers.py` (many answers), `discovery.py` (discovery and overhead), `hidden.py` (hidden Stations), `poll.py` (addressed-only cost), on the shared harness `gridlab.py`. `model.py` scales them to 40 Stations; its output is labelled MODEL. Findings: `REPORT.md`. Results: `results/`.

Give each parallel run its own `SLOT` number. `GRID_SPEED` below 1 paces the simulator slower than real time, which changes only wall time.
