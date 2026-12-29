# SPDX-License-Identifier: AGPL-3.0-only
"""Station #827: fit model.py's CAPTURE to the kept Mercury hidden-Station
runs with 2 senders and no retry. MODEL input, not a Mercury result.

    fit_capture.py results/mercury-hidden-rerun.jsonl results/mercury-hidden-827.jsonl

Runs with late blocks are skipped, and so are runs whose `grid_speed` is
faster than 0.4. The #777 reruns (`mercury-*-rerun.jsonl`) went at 0.4
but carry no `grid_speed`; a row without it counts, so pass only files of
runs at 0.4 or slower. For each CAPTURE from 0.10 to 0.50 it runs the model's
hidden test (2 senders, 20 messages, 0 retries, 200 seeds) per profile and
prints its mean delivered share and the chi-square against Mercury's
pooled share. The best fit has the least chi-square; values within 1 of it
are its one-sigma range."""
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import model  # noqa: E402


def main():
    runs = {}
    for path in sys.argv[1:]:
        for line in open(path):
            d = json.loads(line)
            if d.get("senders") != 2 or d.get("retries") != 0 or d["late_blocks"] != 0:
                continue
            if d.get("grid_speed") is not None and d["grid_speed"] > 0.4:
                print("skipped %s: GRID_SPEED %s" % (d["tag"], d["grid_speed"]), file=sys.stderr)
                continue
            runs[d["tag"]] = d
    obs = {}
    for p in ["good", "poor"]:
        rs = [d for d in runs.values() if d["profile"] == p]
        ok = sum(d["delivered_with_receipt"] for d in rs)
        n = sum(d["messages"] for d in rs)
        if n == 0 or ok in (0, n):
            sys.exit("cannot fit %s: %d of %d delivered (the fit needs some delivered and some lost)" % (p, ok, n))
        obs[p] = (ok, n)
        print(json.dumps({"MERCURY": True, "profile": p, "runs": len(rs), "delivered": ok, "messages": n}))
    fits = []
    for c in range(10, 51):
        model.CAPTURE = c / 100
        mean, chi = {}, 0.0
        for p, (ok, n) in obs.items():
            rs = [model.hidden(2, p, s, 20, 0) for s in range(1, 201)]
            mean[p] = round(sum(r["delivered_share"] for r in rs) / len(rs), 3)
            q = ok / n
            chi += n * (mean[p] - q) ** 2 / (q * (1 - q))
        fits.append((round(chi, 2), model.CAPTURE))
        print(json.dumps({"MODEL": True, "capture": model.CAPTURE, "delivered_share": mean, "chi2": round(chi, 2)}))
    best = min(fits)
    near = [c for x, c in fits if x <= best[0] + 1]
    print(json.dumps({"best_capture": best[1], "one_sigma": [min(near), max(near)]}))


if __name__ == "__main__":
    main()
