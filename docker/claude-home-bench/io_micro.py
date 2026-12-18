#!/usr/bin/env python3
"""File I/O that Claude Code does in its home, without the model: per-op latency per arm.

- append: open(append), write one ~1.5 KB JSON line, close; like the session transcript.
- rewrite: write a 182 KB `.claude.json` to a temp file and rename it over the old one.
- read_1mb: read a 1 MB transcript whole, like a resume.
- stat: stat of a file that exists.

Usage: io_micro.py --arm NAME=ROOT [--arm ...] --reps N --out io.json
"""
import argparse, json, os, statistics, time
from pathlib import Path

LINE = json.dumps({"type": "assistant", "pad": "x" * 1400}) + "\n"
CLAUDE_JSON = json.dumps({"projects": {}, "pad": "y" * 182_000})
ONE_MB = "z" * 1_048_576


def timed(fn, reps):
    out = []
    for _ in range(reps):
        t = time.perf_counter()
        fn()
        out.append((time.perf_counter() - t) * 1000)
    return out


def summary(ms):
    s = sorted(ms)
    return {"n": len(s), "p50": round(statistics.median(s), 3), "p95": round(s[int(0.95 * (len(s) - 1))], 3),
            "max": round(s[-1], 3)}


def bench(root: Path, reps):
    d = root / f"io-{int(time.time())}"
    d.mkdir(parents=True)
    transcript, cj, big = d / "t.jsonl", d / ".claude.json", d / "big.jsonl"
    big.write_text(ONE_MB)

    def append():
        with open(transcript, "a") as f:
            f.write(LINE)

    def rewrite():
        tmp = d / f".claude.json.tmp.{os.getpid()}"
        tmp.write_text(CLAUDE_JSON)
        os.replace(tmp, cj)

    def read_big():
        big.read_bytes()

    def stat():
        os.stat(big)

    return {"append": summary(timed(append, reps)), "rewrite_182kb": summary(timed(rewrite, reps)),
            "read_1mb": summary(timed(read_big, reps)), "stat": summary(timed(stat, reps)),
            "transcript_bytes": transcript.stat().st_size}


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arm", action="append", required=True)
    ap.add_argument("--reps", type=int, default=200)
    ap.add_argument("--out", required=True)
    a = ap.parse_args()
    res = {name: bench(Path(root), a.reps) for name, root in (s.split("=", 1) for s in a.arm)}
    Path(a.out).write_text(json.dumps(res, indent=2))
    print(json.dumps(res, indent=2))


if __name__ == "__main__":
    main()
