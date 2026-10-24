"""Smoothness benchmark (spec "Testing" §4). Run: python3 /tests/bench.py

BENCH_ASSERT=1 (default) fails on a missed request-count or request-kind target;
BENCH_ASSERT_TIME=1 also fails on a missed time target (machine-dependent, off by default).
"""
import os
import re
import subprocess
import sys
import time
import uuid

sys.path.insert(0, "/tests")
from conftest import MOUNT_B, delta, put, write_batch  # noqa: E402

ASSERT = os.environ.get("BENCH_ASSERT", "1") == "1"
ASSERT_TIME = os.environ.get("BENCH_ASSERT_TIME", "0") == "1"
ROOT = f"/bench-{uuid.uuid4().hex[:8]}"
# A repeat read is served from the cache; its record may have expired, so one stat may
# revalidate it, but no content may be fetched again.
CACHED_REPEAT_READ = {"get": 0, "range": 0, "stat": 1, "total": 1}
# A repeat walk reads metadata-only subtree pages; unchanged files open from the cache.
NO_CONTENT_RETRANSFER = {"get": 0, "range": 0}
results = []
# The status file is opened relative to its own folder: a path walk from the mount root
# would revalidate the root (one `stat` each second) and count the probe as the operation's.
STATUS_FOLDER = os.open(f"{MOUNT_B}/.agent-fs", os.O_RDONLY | os.O_DIRECTORY)


def request_counts():
    status = os.open("status", os.O_RDONLY, dir_fd=STATUS_FOLDER)
    try:
        text = os.read(status, 1 << 16).decode()
    finally:
        os.close(status)
    line = next(line for line in text.splitlines() if line.startswith("requests:"))
    return {kind: int(count) for kind, count in re.findall(r"(\w+)=(\d+)", line)}


def measure(name, target_seconds, max_requests, action, limits=None):
    """Times `action` and counts the mount's requests. `limits` caps single counters."""
    before = request_counts()
    started = time.perf_counter()
    action()
    seconds = time.perf_counter() - started
    used = delta(before, request_counts())
    in_time = target_seconds is None or seconds <= target_seconds
    within_requests = (max_requests is None or used["total"] <= max_requests) and all(
        used[kind] <= most for kind, most in (limits or {}).items()
    )
    results.append((name, seconds, used, target_seconds, max_requests, limits, in_time, within_requests))


def run(command):
    subprocess.run(["sh", "-c", command], check=True, stdout=subprocess.DEVNULL)


def seed():
    write_batch([{"path": f"{ROOT}/big/f{i:05}.txt", "content": "x" * 200} for i in range(20000)])
    write_batch([
        {"path": f"{ROOT}/tree/{a}/{b}/{c}/f{n}.txt", "content": ("NEEDLE\n" if n == 0 else "") + "y" * 2000}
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
    for name, seconds, used, target, max_requests, limits, in_time, within_requests in results:
        goal = describe_goal(target, max_requests, limits)
        result = verdict(in_time, within_requests)
        print(f"{name:40} {seconds:8.3f} {used['total']:9}  {goal:40} {result:6}  {describe_requests(used)}")
        failed |= result == "MISSED"
    return failed


def main():
    seed()
    m = f"{MOUNT_B}{ROOT}"
    measure("ls -l, 20,000 entries", 1.0, 25, lambda: run(f"ls -l {m}/big > /dev/null"))
    measure("find, 5,120 files in 585 folders", 0.5, None, lambda: run(f"find {m}/tree -type f > /dev/null"))
    time.sleep(1.1)
    measure("first grep -r", 2.0, None, lambda: run(f"grep -r NEEDLE {m}/tree > /dev/null"))
    time.sleep(1.1)
    measure(
        "repeat grep -r (no content re-transfer)", 1.5, None,
        lambda: run(f"grep -r NEEDLE {m}/tree > /dev/null"), NO_CONTENT_RETRANSFER,
    )
    open(f"{m}/doc.md").read()

    def editor_save():
        with open(f"{m}/doc.md.tmp", "w") as f:
            f.write("v2")
            f.flush()
            os.fsync(f.fileno())
        os.rename(f"{m}/doc.md.tmp", f"{m}/doc.md")

    measure("editor-style save", None, 5, editor_save)
    measure("50 MB read, cold", 50 * 1024 * 1024 / (150 * 1024 * 1024), None, lambda: run(f"cat {m}/mixed/50mb.bin > /dev/null"))
    measure("50 MB read, repeat", None, None, lambda: run(f"cat {m}/mixed/50mb.bin > /dev/null"), CACHED_REPEAT_READ)
    os.stat(f"{m}/doc.md")
    measure("stat of a cached entry", None, 0, lambda: os.stat(f"{m}/doc.md"))
    os.stat(f"{m}/mixed/15mb.csv")
    measure(">> append to a 15 MB file", None, 1, lambda: run(f"printf 'new,row\\n' >> {m}/mixed/15mb.csv"))

    if report() and ASSERT:
        sys.exit(1)


if __name__ == "__main__":
    main()
