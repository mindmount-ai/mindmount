#!/usr/bin/env python3
"""Summarise bench.py results: per arm, p50/p95 of start, each turn, resume, and non-model overhead.

duration_api_ms in a result event is cumulative for the session, so a turn's API time is the delta
from the previous result (the resume process continues the same count).
Usage: analyze.py results.jsonl
"""
import json, statistics, sys
from collections import defaultdict


def pct(xs, p):
    s = sorted(xs)
    return s[min(len(s) - 1, int(round(p * (len(s) - 1))))]


def fmt(xs):
    return f"{statistics.median(xs):7.0f} / {pct(xs, 0.95):7.0f}" if xs else "      -"


def main(path):
    by = defaultdict(lambda: defaultdict(list))
    errors = defaultdict(int)
    for line in open(path):
        r = json.loads(line)
        a = r["arm"]
        if r.get("error") or not r.get("turns"):
            errors[a] += 1
            continue
        m = by[a]
        m["start (init)"].append(r["init_ms"])
        prev_api = 0
        overhead = []
        for i, t in enumerate(r["turns"] + [r["resume_turn"]]):
            api = t["duration_api_ms"] - prev_api
            prev_api = t["duration_api_ms"]
            overhead.append(t["wall_ms"] - api)
        for i, t in enumerate(r["turns"]):
            m[f"turn {i + 1}"].append(t["wall_ms"])
        m["5 turns total"].append(sum(t["wall_ms"] for t in r["turns"]))
        m["resume start (init)"].append(r["resume_init_ms"])
        m["resume turn"].append(r["resume_turn"]["wall_ms"])
        m["main process total"].append(r["main_total_ms"])
        m["overhead per turn (wall - api)"].extend(overhead)
        m["process exit (close->exit)"].append(r["main_total_ms"] - r["init_ms"] - sum(t["wall_ms"] for t in r["turns"]))
        if r.get("work_ok") is False:
            errors[a + " (work file missing)"] += 1
    arms = list(by)
    keys = list(next(iter(by.values())).keys()) if by else []
    print(f"{'ms, p50 / p95':34}" + "".join(f"{a:>20}" for a in arms))
    print(f"{'runs':34}" + "".join(f"{len(by[a]['turn 1']):>20}" for a in arms))
    for k in keys:
        print(f"{k:34}" + "".join(f"{fmt(by[a][k]):>20}" for a in arms))
    if errors:
        print("errors:", dict(errors))


if __name__ == "__main__":
    main(sys.argv[1])
