# Mercury runs left out of the AC 1 and AC 4 tables (#827)

A run counts only if it has `late_blocks` 0 (SIM-5) and went at `GRID_SPEED` 0.4 or slower. Every run in `mercury-hidden.jsonl` and `mercury-discovery.jsonl` went at 0.5, so all of them are left out. Their tags were run again at 0.4 (`mercury-*-rerun.jsonl`, `mercury-*-827.jsonl`).

| File | Run | Reason | Result, for the record |
|---|---|---|---|
| mercury-hidden.jsonl | hid-good-k2-r0-s1 | GRID_SPEED 0.5 | 23.3 % delivered |
| mercury-hidden.jsonl | hid-good-k2-r0-s2 | late_blocks 2, GRID_SPEED 0.5 | 20.0 % delivered |
| mercury-hidden.jsonl | hid-good-k2-r3-s1 | late_blocks 6, GRID_SPEED 0.5 | 100 % delivered |
| mercury-hidden.jsonl | hid-good-k2-r3-s2 | late_blocks 8, GRID_SPEED 0.5 | 100 % delivered |
| mercury-hidden.jsonl | hid-good-k3-r0-s1 | late_blocks 1, GRID_SPEED 0.5 | 17.8 % delivered |
| mercury-hidden.jsonl | hid-good-k3-r0-s2 | late_blocks 21, GRID_SPEED 0.5 | 11.1 % delivered |
| mercury-hidden.jsonl | hid-good-k3-r3-s1 | late_blocks 3, GRID_SPEED 0.5 | 100 % delivered |
| mercury-hidden.jsonl | hid-good-k3-r3-s2 | late_blocks 12, GRID_SPEED 0.5 | 97.8 % delivered |
| mercury-hidden.jsonl | hid-poor-k2-r0-s1 | late_blocks 2, GRID_SPEED 0.5 | 10.0 % delivered |
| mercury-hidden.jsonl | hid-poor-k2-r0-s2 | late_blocks 1, GRID_SPEED 0.5 | 13.3 % delivered |
| mercury-hidden.jsonl | hid-poor-k2-r3-s1 | late_blocks 1, GRID_SPEED 0.5 | 100 % delivered |
| mercury-hidden.jsonl | hid-poor-k2-r3-s2 | late_blocks 8, GRID_SPEED 0.5 | 100 % delivered |
| mercury-hidden.jsonl | hid-poor-k3-r0-s1 | GRID_SPEED 0.5 | 2.2 % delivered |
| mercury-hidden.jsonl | hid-poor-k3-r0-s2 | late_blocks 1, GRID_SPEED 0.5 | 0 % delivered |
| mercury-hidden.jsonl | hid-poor-k3-r3-s1 | GRID_SPEED 0.5 | 97.8 % delivered |
| mercury-discovery.jsonl | disc-passive-good-n4-p120-s1 | late_blocks 7, GRID_SPEED 0.5 | knew all after 112.1 s |
| mercury-discovery.jsonl | disc-active-good-n4-p120-s1 | GRID_SPEED 0.5 | knew all after 49.9 s |
| mercury-discovery.jsonl | disc-passive-poor-n4-p120-s1 | GRID_SPEED 0.5 | knew all after 112.1 s |
| mercury-discovery.jsonl | disc-active-poor-n4-p120-s1 | GRID_SPEED 0.5 | knew all after 40.5 s |

No run in `mercury-hidden-rerun.jsonl`, `mercury-discovery-rerun.jsonl`, `mercury-hidden-827.jsonl` or `mercury-discovery-827.jsonl` is left out: all 36 have `late_blocks` 0 at `GRID_SPEED` 0.4. Starts that failed before Mercury ran (a simulator port already in use) printed no result line and are not in any file; their tags were run again.

Kept: 24 hidden runs (2 and 3 senders, 0 and 3 retries, good and poor, seeds 1 to 3) and 12 discovery runs (passive and active, good and poor, seeds 1 to 3).
