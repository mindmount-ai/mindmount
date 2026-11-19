# Performance

How the server and the mount are measured, and the last recorded runs. Times depend on the machine. Back to the [docs index](README.md).

## Server benchmark

`cargo test --release -p mindmount-server --test bench -- --ignored --nocapture --test-threads=1`
(one benchmark at a time, so none times the other's load; add `feed_check_cost` for the change
feed's check-cost gates alone) seeds one
tenant with 110,000 files (22,000 folders) and 20 neighbour tenants in the same partition,
then times requests over loopback HTTP. The targets are steady-state: before sampling, the
benchmark opens every pooled database connection and sends each kind of request across all
of them, and every request is built before its timer starts. Results on a 2-vCPU arm64 Linux
box with Postgres in Docker (database round trip ≈ 0.23 ms), release build, one run:

| Operation | Target | p50 | p99 | Met |
|---|---|---|---|---|
| stat | p99 < 10 ms | 0.79 ms | 0.99 ms | yes |
| inline read | p99 < 10 ms | 0.99 ms | 5.5 ms | yes |
| list, first page of 22k children | p50 < 5 ms | 5.04 ms | 14.0 ms | no, by 0.04 ms |
| literal grep over 110k files | p50 < 500 ms | 278 ms | 293 ms | yes |
| `batch`, 1,000 files | p50 < 300 ms | 125.09 ms | 138.87 ms | yes |
| `batch`, 1,000 files, deep paths | — | 133.25 ms | 148.31 ms | — |

The list code is unchanged since an earlier run on an Apple-silicon Mac with Postgres in
Docker Desktop (round trip ≈ 0.28 ms, the slower of two runs), which met every target: stat
p50 1.0 ms, inline read 1.0 ms, list 3.1 ms (p99 6.0 ms), grep 170 ms. The first request on a
fresh connection pool is slower and is not held to the targets: stat about 32 ms, inline read
about 5.5 ms, list about 171 ms on the Linux box (about 6 ms, 4–5 ms and 39 ms on the Mac).
A batch takes all its advisory locks in
one statement, so its time no longer grows with one database round trip per lock (before:
1,000-file batch p50 359 ms, deep 927 ms, with a 0.33 ms round trip). The list query is
planned for its actual parameters on every call: a cached generic plan made the list p50
flip between runs from about 3 ms to about 12.5 ms.

## Mount benchmark

`docker/mount-e2e/run.sh --bench` runs the smoothness benchmark (`tests/bench.py`) on
mount B (direct to the server, no proxy) before the e2e suite and prints the table below.
Requests are the mount's own counters from `/.mindmount/status`, read through a descriptor
held on `/.mindmount` so that reading them never walks (and revalidates) the mount root.

Two assert modes:

- **Requests** (default, `BENCH_ASSERT=1`): a missed request count or request kind fails
  the run. These are deterministic, so CI runs this mode. `BENCH_ASSERT=0` only reports.
- **Time** (`BENCH_ASSERT_TIME=1`): a missed time target fails the run too. Times depend
  on the machine; without this flag a time miss is reported as `slow` and does not fail.

`run.sh` compiles release binaries into the images. `MINDMOUNT_E2E_BINARIES=<folder>` uses the
`mindmount` and `mindmount-server` binaries in that folder instead (a Linux build of both
binaries, for the Docker host's CPU). CI passes the debug binaries its check job built, so CI's benchmark times are not
comparable with the table below; only its request counts are asserted.

The runs below predate grouped saves, the change feed and chunked storage, and have not been repeated since; `run.sh --bench` gives current numbers.

Measured 2026-10-25 (after the final-review fixes) on an Apple M4 Pro, Docker Desktop
29.7.2 (14 CPUs, 13.6 GiB for the VM), release builds from `docker/mount/Dockerfile` (now the `Dockerfile`'s `mount` target) and
the server `Dockerfile`. Two full runs on fresh stacks: `run.sh --bench` (exit 0, e2e all
green) and `BENCH_ASSERT_TIME=1 run.sh --bench` (exit 1 on the `find` and cold 50 MB
read times). The same machine was slower that day than in earlier runs: the tree before
the fixes, benchmarked the same day, measured `find` 0.57 s, first `grep -r` 1.59 s and
the cold read 0.75 s.

| Operation | Spec target | Run 1 | Run 2 (time asserted) | Met |
|---|---|---|---|---|
| `ls -l`, 20,000 entries | ≤ 1 s, ≤ 20 list, ≤ 3 stat per started second, nothing else | 0.85 s, 23 (list 20, stat 3) | 0.81 s, 23 | yes |
| `find`, 5,120 files in 585 folders | ≤ 0.5 s | 0.56 s, 9 (read_batch 6, list 2, stat 1) | 0.53 s, 9 | requests yes, time no (0.57 s before the fixes) |
| First `grep -r` | ≤ 2 s | 1.58 s, 22 (read_batch 12, list 3, stat 7) | 1.56 s, 26 | yes |
| Repeat `grep -r` | ≤ 1.5 s, metadata-only subtree pages, no content re-transfer | 1.16 s, 20 (read_batch 12, get 0) | 1.14 s, 26 | yes |
| Editor-style save | ≤ 5 requests | 3 (put 1, move 1, stat 1) | 3 | yes |
| 50 MB read, cold | ≥ 150 MB/s (≤ 0.33 s) | 0.43 s (117 MB/s), 50 ranges + 3 stat | 0.40 s (124 MB/s), 50 ranges | requests yes, time no |
| 50 MB read, repeat | no content `GET`/range, ≤ 1 `stat` | 0 requests, 0.008 s | 0 | yes |
| `stat` of a cached entry | 0 requests | 0 | 0 | yes |
| `>>` append to a 15 MB file | 1 request | 1 (append) | 1 | yes |

What the request counts rest on:

- A range is fetched once: concurrent reads of the same range (the kernel's 128 KiB
  pieces in flight, a read-ahead) join one request, and each range gets at most one
  read-ahead. Before this, a cold 50 MB read sent 166–182 ranges for 50 chunks.
- A repeat recursive walk leaves content out of its subtree pages while the content cache
  has evicted nothing since the walk that brought the content; unchanged files open from
  the cache. In the benchmark, `find` brings the content and both `grep -r` runs reuse it.
- A `grep -r` that runs longer than the 1 s freshness window reads its subtree a second
  time (12 `read_batch` pages instead of 6) and re-stats the entries whose records
  expired; that is the walk's length, not a failed read.
- `ls -l` on 20,000 entries is 20 `list` pages. Its `stat`s revalidate the path walk
  (mount root, benchmark folder, listed folder) each time the 1 s TTL expires, so a slower
  run sends more of them; the benchmark allows 3 per started second (`3 * (floor(s) + 1)`)
  and no other kind of request.

The cold 50 MB read still misses its time target. Each change was measured on its own
(cold read, seconds): before the fixes 0.75; reading only the requested bytes of a
cached chunk 0.60 (measured while other tests ran); four chunks of read-ahead instead of
one 0.36; asking the kernel for 4 MiB of read-ahead and 64 background requests 0.40;
caching downloaded chunks off the read path, with O(log n) eviction, 0.41. Diagnosis:
the range requests are no longer what the reader waits for (the time stopped moving once
four chunks were read ahead), and the server alone serves 50 sequential 1 MiB ranges at
160–330 MB/s from the runner container. What is left is the kernel's read path. FUSE
cannot raise read-ahead above what the kernel offers at `init` (its block-device
read-ahead, 128 KiB by default), so `cat` arrives as about 400 reads of 128 KiB, one or
two at a time, and each read is a round trip through the kernel, the FUSE loop thread and
a tokio task: about 1 ms each in this VM, about 0.4 s in all. (The per-read cost is an
estimate from those numbers, not a profile.) Going faster needs the kernel side: a larger
`read_ahead_kb` for the mount's backing device (a host setting) or larger FUSE reads
(`max_pages`). Neither is done in v1.
