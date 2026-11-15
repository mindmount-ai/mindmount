"""Smoothness benchmark (spec "Testing" §4). Run: python3 /tests/bench.py

BENCH_ASSERT=1 (default) fails on a missed request-count or request-kind target;
BENCH_ASSERT_TIME=1 also fails on a missed time target (machine-dependent, off by default).
"""
import math
import os
import subprocess
import sys
import time
import uuid
from dataclasses import dataclass

sys.path.insert(0, "/tests")
from conftest import (  # noqa: E402
    MOUNT_B, PAST_FRESHNESS_SECONDS, delta, editor_save, put, request_counts, batch_put,
)

ASSERT = os.environ.get("BENCH_ASSERT", "1") == "1"
ASSERT_TIME = os.environ.get("BENCH_ASSERT_TIME", "0") == "1"
ROOT = f"/bench-{uuid.uuid4().hex[:8]}"
# A repeat read is served from the cache. The path is walked just before it, so only the
# file's own record can expire: one stat may revalidate it, but no content may be fetched
# again.
CACHED_REPEAT_READ = {"get": 0, "range": 0, "stat": 1, "total": 1}
# A repeat walk reads metadata-only subtree pages; unchanged files open from the cache.
NO_CONTENT_RETRANSFER = {"get": 0, "range": 0}


@dataclass(frozen=True)
class PerStartedSecond:
    """A budget that grows with the measured time: the kernel revalidates attributes again
    each time its 1 s TTL expires, so a slower run sends more `stat`s for the same work.
    `count` per started second, on top of a fixed `base`."""
    count: int
    base: int = 0

    def at(self, seconds):
        return self.base + self.count * (math.floor(seconds) + 1)

    def __str__(self):
        per_second = f"{self.count}/s"
        return f"{self.base}+{per_second}" if self.base else per_second


def allowed(most, seconds):
    return most.at(seconds) if isinstance(most, PerStartedSecond) else most


# 20,000 entries are 20 pages of 1,000; each started second, the path walk (mount root,
# bench folder, listed folder) is revalidated once. One more listing is the folder prefetch,
# which lists a folder in place of the stats a second lookup miss would send. Nothing else may be sent.
LS_LONG_PAGES = 20
LS_LONG_PREFETCH_LISTINGS = 1
LS_LONG_REVALIDATIONS = PerStartedSecond(3)
LS_LONG_LIMITS = {
    "list": LS_LONG_PAGES + LS_LONG_PREFETCH_LISTINGS,
    "stat": LS_LONG_REVALIDATIONS,
    "total": PerStartedSecond(LS_LONG_REVALIDATIONS.count, base=LS_LONG_PAGES + LS_LONG_PREFETCH_LISTINGS),
}


@dataclass
class BenchResult:
    name: str
    seconds: float
    used: dict
    target_seconds: float | None
    max_requests: int | None
    limits: dict | None
    in_time: bool
    within_requests: bool


results: list[BenchResult] = []
# The status file is opened relative to its own folder: a path walk from the mount root
# would revalidate the root (one `stat` each second) and count the probe as the operation's.
STATUS_FOLDER = os.open(f"{MOUNT_B}/.mindmount", os.O_RDONLY | os.O_DIRECTORY)


def current_request_counts():
    status = os.open("status", os.O_RDONLY, dir_fd=STATUS_FOLDER)
    try:
        return request_counts(os.read(status, 1 << 16).decode())
    finally:
        os.close(status)


def measure(name, target_seconds, max_requests, action, limits=None):
    """Times `action` and counts the mount's requests. `limits` caps single counters, each a
    number or a `PerStartedSecond` budget."""
    before = current_request_counts()
    started = time.perf_counter()
    action()
    seconds = time.perf_counter() - started
    used = delta(before, current_request_counts())
    in_time = target_seconds is None or seconds <= target_seconds
    within_requests = (max_requests is None or used["total"] <= max_requests) and all(
        used[kind] <= allowed(most, seconds) for kind, most in (limits or {}).items()
    )
    results.append(BenchResult(name, seconds, used, target_seconds, max_requests, limits, in_time, within_requests))


def run(command):
    subprocess.run(["sh", "-c", command], check=True, stdout=subprocess.DEVNULL)


def seed():
    batch_put([(f"{ROOT}/big/f{i:05}.txt", "x" * 200) for i in range(20000)])
    batch_put([
        (f"{ROOT}/tree/{a}/{b}/{c}/f{n}.txt", ("NEEDLE\n" if n == 0 else "") + "y" * 2000)
        for a in range(8) for b in range(8) for c in range(8) for n in range(10)
    ])
    put(f"{ROOT}/mixed/50mb.bin", os.urandom(50 * 1024 * 1024))
    put(f"{ROOT}/mixed/15mb.csv", b"1,2,3\n" * (15 * 1024 * 1024 // 6))
    put(f"{ROOT}/doc.md", "v1")


def describe_goal(target, max_requests, limits):
    parts = []
    if target:
        parts.append(f"≤{target:.2f}s")
    if max_requests is not None:
        parts.append(f"≤{max_requests} req")
    parts.extend(f"{kind}≤{most}" for kind, most in (limits or {}).items())
    return " ".join(parts)


def describe_requests(used):
    return " ".join(f"{kind}={count}" for kind, count in used.items() if count and kind != "total") or "-"


def verdict(in_time, within_requests):
    """`MISSED` fails the run; `slow` is a time miss reported without BENCH_ASSERT_TIME."""
    if not within_requests or (not in_time and ASSERT_TIME):
        return "MISSED"
    return "ok" if in_time else "slow"


def report():
    print(f"{'operation':40} {'seconds':>8} {'requests':>9}  {'target':40} result  by kind")
    failed = False
    for row in results:
        goal = describe_goal(row.target_seconds, row.max_requests, row.limits)
        result = verdict(row.in_time, row.within_requests)
        print(
            f"{row.name:40} {row.seconds:8.3f} {row.used['total']:9}  {goal:40} {result:6}  "
            f"{describe_requests(row.used)}"
        )
        failed |= result == "MISSED"
    return failed


def main():
    seed()
    mounted = f"{MOUNT_B}{ROOT}"
    measure("ls -l, 20,000 entries", 1.0, None, lambda: run(f"ls -l {mounted}/big > /dev/null"), LS_LONG_LIMITS)
    measure("find, 5,120 files in 585 folders", 0.5, None, lambda: run(f"find {mounted}/tree -type f > /dev/null"))
    time.sleep(PAST_FRESHNESS_SECONDS)
    measure("first grep -r", 2.0, None, lambda: run(f"grep -r NEEDLE {mounted}/tree > /dev/null"))
    time.sleep(PAST_FRESHNESS_SECONDS)
    measure(
        "repeat grep -r (no content re-transfer)", 1.5, None,
        lambda: run(f"grep -r NEEDLE {mounted}/tree > /dev/null"), NO_CONTENT_RETRANSFER,
    )
    open(f"{mounted}/doc.md").read()
    # The temp file's save and the rename's wait for the queue go as `batch` requests, not
    # `put`s: the count can only fall, so the budget stays 5 and `put` must be 0.
    measure("editor-style save", None, 5, lambda: editor_save(f"{mounted}/doc.md"), {"put": 0})
    measure("50 MB read, cold", 50 * 1024 * 1024 / (150 * 1024 * 1024), None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"))
    os.stat(f"{mounted}/mixed/50mb.bin")
    measure("50 MB read, repeat", None, None, lambda: run(f"cat {mounted}/mixed/50mb.bin > /dev/null"), CACHED_REPEAT_READ)
    os.stat(f"{mounted}/doc.md")
    measure("stat of a cached entry", None, 0, lambda: os.stat(f"{mounted}/doc.md"))
    os.stat(f"{mounted}/mixed/15mb.csv")
    measure(">> append to a 15 MB file", None, 1, lambda: run(f"printf 'new,row\\n' >> {mounted}/mixed/15mb.csv"))

    if report() and ASSERT:
        sys.exit(1)


if __name__ == "__main__":
    main()
