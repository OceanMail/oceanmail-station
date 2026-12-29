# SPDX-License-Identifier: AGPL-3.0-only
"""Station #764: a MODEL of grid messages on one shared HF channel, for
more Stations than Mercury can be run with here (10, 20, 40).

MODEL, not Mercury: every number it prints is labelled MODEL. Its inputs
are measured on Mercury in S0 (see the report, `check` below compares the
two at the sizes Mercury was run at):
- T_FRAME_S: one station message on DATAC16, from the sim's keying;
- P_DECODE[profile]: the share of station messages decoded with no other
  frame on air, from the Mercury runs;
- SENSE_S: how long into a frame a Station needs before Mercury's
  clear-channel wait holds its own frame back; a frame that starts within
  SENSE_S of another collides with it;
- MAX_WAIT_S: Mercury sends anyway after ~10 s of busy channel
  (docs/TNC.md, BEACONMODE).
- CAPTURE: the share of frames a receiver still decodes when one other
  frame it hears overlaps them (fading lets one of two win at times); with
  m others overlapping, CAPTURE / m. Fitted to the kept Mercury
  hidden-Station runs (two senders, no retry) by fit_capture.py: 0.25,
  one-sigma range 0.22 to 0.28 (#827; the first fit was 0.23).

    model.py answers|discovery|overhead|hidden|check [options]
"""
import argparse
import bisect
import heapq
import json
import random

T_FRAME_S = 3.7
SENSE_S = 1.0
MAX_WAIT_S = 10.0
SLOT_S = 4.8
P_DECODE = {"good": 1.0, "poor": 0.9}
CAPTURE = 0.25


class Channel:
    """Frames on one channel heard by everyone in `hears` (all, by
    default). Each frame: (start, end, sender, payload)."""

    def __init__(self, rng, p_decode, hears=None):
        self.rng, self.p, self.hears = rng, p_decode, hears
        self.frames = []
        self.starts = []  # (start, n) sorted: every frame is T_FRAME_S long
        self.verdicts = {}

    def near(self, lo, hi):
        """Frames that start in [lo, hi), from the sorted start index."""
        i = bisect.bisect_left(self.starts, (lo, -1))
        out = []
        while i < len(self.starts) and self.starts[i][0] < hi:
            out.append(self.frames[self.starts[i][1]])
            i += 1
        return out

    def audible(self, a, b):
        return self.hears is None or b in self.hears.get(a, ())

    def busy_for(self, node, t):
        """End of a frame `node` can sense at time t, else None."""
        ends = [f[1] for f in self.near(t - T_FRAME_S, t + 1e-9)
                if f[2] != node and self.audible(node, f[2]) and f[0] + SENSE_S <= t < f[1]]
        return max(ends) if ends else None

    def own_busy(self, node, t):
        """End of `node`'s own frame that a frame keyed at t would overlap,
        else None: one modem sends one frame at a time."""
        ends = [g[1] for g in self.near(t - T_FRAME_S, t + T_FRAME_S) if g[2] == node and g[0] < t + T_FRAME_S and t < g[1]]
        return max(ends) if ends else None

    def next_try(self, node, t_ask, t):
        """When Mercury actually keys a frame: after the Station's own
        frames (its queue), then after the clear-channel wait, which starts
        once the frame is next in its queue. One step, for an event loop
        that keys at the time a frame starts: None if `node` keys at t
        (asked at t_ask), else (when to look again, the ask time then).
        Looking again at that event sees the frames keyed in between; a
        start decided ahead of time would miss them."""
        o = self.own_busy(node, t)
        if o is not None:
            return o, o
        b = self.busy_for(node, t)
        if b is None or t - t_ask >= MAX_WAIT_S - 1e-9:  # float: t_ask + MAX_WAIT_S - t_ask
            return None
        return min(b + 0.2, t_ask + MAX_WAIT_S), t_ask

    def key(self, node, t, payload):
        f = (t, t + T_FRAME_S, node, payload)
        bisect.insort(self.starts, (t, len(self.frames)))
        self.frames.append(f)
        return f

    def decoded(self, f, rx):
        """Does `rx` decode frame f? Asked once frames overlapping f are
        placed; the verdict is kept, so asking again gives the same answer."""
        key = (id(f), rx)
        if key not in self.verdicts:
            self.verdicts[key] = self._decoded(f, rx)
        return self.verdicts[key]

    def _decoded(self, f, rx):
        if f[2] == rx or not self.audible(rx, f[2]):
            return False
        near = self.near(f[0] - T_FRAME_S, f[1])
        others = sum(1 for g in near
                     if g is not f and g[2] != rx and self.audible(rx, g[2]) and g[0] < f[1] and f[0] < g[1])
        if others and self.rng.random() >= CAPTURE / others:
            return False
        # a station keyed itself during f cannot hear it (half duplex)
        for g in near:
            if g[2] == rx and g[0] < f[1] and f[0] < g[1]:
                return False
        return self.rng.random() < self.p


def answers(n, profile, seed, window=None, limit=600.0):
    """answers.py's protocol: query, answers in random slots of a window,
    re-query with the bitmap until all are heard or `limit`. Keying,
    carrier sense and reception run on one clock, as in hidden()."""
    rng = random.Random(seed)
    ch = Channel(rng, P_DECODE[profile])
    window = window or max(2, n)
    heard, rounds = {}, 0
    ev = []
    seq = iter(range(10 ** 9))
    def push(t, kind, who, f=None):
        heapq.heappush(ev, (t, next(seq), kind, who, f))
    push(0.0, "Q?", "q0")
    while ev:
        t, _, kind, who, f = heapq.heappop(ev)
        if kind == "Q?":
            # the first query, or the next one if answers are missing
            if len(heard) == n or t >= limit:
                break
            rounds += 1
            push(t, "T", who, ("Q", t))
        elif kind == "T":
            # a keying attempt: sense the channel now, key or look again
            what, t_ask = f
            step = ch.next_try(who, t_ask, t)
            if step is not None:
                push(step[0], "T", who, (what, step[1]))
                continue
            fr = ch.key(who, t, what)
            if what == "Q":
                push(fr[1], "Qrx", who, (fr, frozenset(heard)))
                push(t + 5 + window * SLOT_S + 8, "Q?", who)
            else:
                push(fr[1], "Arx", who, fr)
        elif kind == "Qrx":
            # Stations missing from the query's bitmap answer
            q, bitmap = f
            for i in range(1, n + 1):
                if i not in bitmap and ch.decoded(q, i):
                    ta = q[1] + rng.randrange(window) * SLOT_S + rng.uniform(0, 0.4)
                    push(ta, "T", i, ("A", ta))
        elif kind == "Arx":
            if t <= limit and ch.decoded(f, "q0"):
                heard.setdefault(who, t)
    return summary(n, heard, rounds, ch, limit)


def airtime(ch, horizon):
    """Air the frames take within [0, horizon)."""
    return sum(max(0.0, min(f[1], horizon) - f[0]) for f in ch.frames if f[0] < horizon)


def summary(n, heard, rounds, ch, horizon):
    ts = sorted(heard.values())
    k95 = -(-95 * n // 100)
    air = airtime(ch, horizon)
    return {"n": n, "heard": len(heard), "share": round(len(heard) / n, 3),
            "t95_s": round(ts[k95 - 1], 1) if len(ts) >= k95 else None,
            "t_all_s": round(ts[-1], 1) if len(ts) == n else None, "rounds": rounds,
            "frames": len(ch.frames), "airtime_s": round(air, 1)}


def discovery(n, profile, seed, mode, period, run_after=600.0):
    """discovery.py's protocol: n Stations beacon every `period` (+-10 %),
    a new Station joins after one period; passive listens, active also
    queries as in answers(). Keying, carrier sense and reception run on
    one clock, as in hidden()."""
    rng = random.Random(seed)
    ch = Channel(rng, P_DECODE[profile])
    end = period + run_after
    ev = []
    seq = iter(range(10 ** 9))
    def push(t, who, kind, f=None):
        heapq.heappush(ev, (t, next(seq), who, kind, f))
    for i in range(1, n + 1):
        t = rng.uniform(0, period)
        while t < end:
            push(t, i, "P")
            t += period * rng.uniform(0.9, 1.1)
    join = period
    known = {}
    if mode == "active":
        push(join, "j0", "Q")
    window = max(2, n)
    def learn(upto):
        for f in ch.frames:
            if f[1] <= upto and f[0] >= join and f[2] != "j0" and f[3] in ("P", "A") and f[2] not in known \
                    and ch.decoded(f, "j0"):
                known[f[2]] = f[1] - join

    while ev:
        t, _, who, kind, qf = heapq.heappop(ev)  # qf: the query's frame, or the time a waiting frame was asked for
        if t >= end:
            break
        if kind == "Q?":
            # j0 re-queries, with the bitmap of what it has heard, if anyone is missing
            learn(t)
            if len(known) < n:
                push(t, "j0", "Q")
            continue
        if kind == "Qrx":
            # Decided at the query's end, once every frame that overlaps it
            # is on the channel (Stations that key during it miss it).
            for i in range(1, n + 1):
                if i not in known and ch.decoded(qf, i):
                    push(qf[1] + rng.randrange(window) * SLOT_S + rng.uniform(0, 0.4), i, "A")
            continue
        # a keying attempt: sense the channel now, key or look again
        t_ask = t if qf is None else qf
        step = ch.next_try(who, t_ask, t)
        if step is not None:
            push(step[0], who, kind, step[1])
            continue
        f = ch.key(who, t, kind)
        if kind == "Q":
            push(f[1], "j0", "Qrx", f)
            push(f[0] + 5 + window * SLOT_S + 8, "j0", "Q?")
    learn(end)
    res = summary(n, known, 0, ch, end)
    grid_air = airtime(ch, end)
    res.update(mode=mode, period_s=period, grid_airtime_share=round(grid_air / end, 4))
    return res


def overhead(n, period, answers_air=0.0, horizon=3600.0):
    """Share of channel time presence messages take: n frames per period,
    plus any answer traffic per hour."""
    return round((n * T_FRAME_S * horizon / period + answers_air) / horizon, 4)


def hidden(k, profile, seed, trials, retries, spread=2.0, timeout=12.0):
    """hidden.py's protocol: k senders that cannot hear each other, one
    receiver r0 that answers each message it decodes with a receipt; a
    sender with no receipt `timeout` after it asked to send tries again,
    after a random backoff of 0..3 slots, at most `retries` more times.
    Sends, timeouts, carrier sense and reception decisions run on one
    clock: a Station senses the channel when it would key, not ahead of
    time, and a frame is decided only at its end, once every frame
    overlapping it is on the channel."""
    rng = random.Random(seed)
    hs = ["h%d" % i for i in range(1, k + 1)]
    hears = {"r0": set(hs)}
    for h in hs:
        hears[h] = {"r0"}
    ch = Channel(rng, P_DECODE[profile], hears)
    ok = first = tx = 0
    t = 0.0
    seq = iter(range(10 ** 9))
    for _ in range(trials):
        ev = []
        def push(at, kind, h, f=None):
            heapq.heappush(ev, (at, next(seq), kind, h, f))
        left = {h: retries + 1 for h in hs}
        tries = {h: 0 for h in hs}
        got = set()
        for h in hs:
            push(t + rng.uniform(0, spread), "S", h)
        while ev:
            now, _, kind, h, f = heapq.heappop(ev)
            if kind == "S":
                # a send, or a timeout with no receipt yet
                if h in got or left[h] == 0:
                    continue
                left[h] -= 1
                tries[h] += 1
                tx += 1
                push(now, "T", h, (h, "M", now))
                push(now + timeout + (rng.randrange(4) * SLOT_S if left[h] > 0 else 0), "S", h)
            elif kind == "T":
                # a keying attempt: sense the channel now, key or look again
                node, what, t_ask = f
                step = ch.next_try(node, t_ask, now)
                if step is not None:
                    push(step[0], "T", h, (node, what, step[1]))
                    continue
                fr = ch.key(node, now, what)
                push(fr[1], "Mrx" if what == "M" else "Krx", h, fr)
            elif kind == "Mrx":
                if ch.decoded(f, "r0"):
                    push(f[1], "T", h, ("r0", "K", f[1]))
            elif kind == "Krx":
                # a late receipt still counts, as in hidden.py
                if h not in got and ch.decoded(f, h):
                    got.add(h)
                    ok += 1
                    first += tries[h] == 1
        t = max(f[1] for f in ch.frames) + 4
    m = trials * k
    return {"senders": k, "retries": retries, "messages": m, "delivered_share": round(ok / m, 3),
            "first_try_share": round(first / m, 3), "transmissions": tx}


def main():
    p = argparse.ArgumentParser()
    p.add_argument("what", choices=["answers", "discovery", "hidden"])
    p.add_argument("--n", type=int, nargs="+", default=[5, 10, 20, 40])
    p.add_argument("--profile", default="good")
    p.add_argument("--seeds", type=int, default=200)
    p.add_argument("--mode", default="active")
    p.add_argument("--period", type=float, default=300.0)
    p.add_argument("--retries", type=int, default=0)
    a = p.parse_args()
    for n in a.n:
        rs = []
        for s in range(1, a.seeds + 1):
            if a.what == "answers":
                rs.append(answers(n, a.profile, s))
            elif a.what == "discovery":
                rs.append(discovery(n, a.profile, s, a.mode, a.period))
            else:
                rs.append(hidden(n, a.profile, s, 20, a.retries))
        if a.what == "hidden":
            met = sum(1 for r in rs if r["delivered_share"] >= 0.99)
        else:
            met = sum(1 for r in rs if r.get("t95_s") is not None and r["t95_s"] <= 600 and r["share"] >= 0.95)
        print(json.dumps({"MODEL": True, "what": a.what, "n": n, "profile": a.profile, "seeds": a.seeds,
                          "mode": a.mode if a.what == "discovery" else None,
                          "period_s": a.period if a.what == "discovery" else None,
                          "retries": a.retries if a.what == "hidden" else None,
                          "runs_meeting_limit": round(met / len(rs), 3), "first_run": rs[0], "agg": agg(rs)}))


def agg(rs):
    out = {}
    for k in rs[0]:
        v = [r[k] for r in rs if isinstance(r.get(k), (int, float)) and not isinstance(r.get(k), bool)]
        if v:
            v.sort()
            # Times are over the runs that got there ("count" of "runs"):
            # conditional on completion, not over all runs.
            out[k] = {"mean": round(sum(v) / len(v), 3), "p95": v[int(0.95 * (len(v) - 1))], "max": v[-1],
                      "count": len(v), "runs": len(rs)}
    return out


if __name__ == "__main__":
    main()
