# Claude home on mindmount

Measures Claude Code with its home (`CLAUDE_CONFIG_DIR`: settings, session transcripts,
`.claude.json`) on a mount against local disk. Claude Code runs the way an agent platform runs
it: one long-lived `claude -p --input-format stream-json` process fed several turns.

## What it runs

- **Stack** (`up.sh`): Postgres 17, RustFS and toxiproxy run in Docker (compose project
  `claude-home-bench`). Two server instances run natively on one database:
  - **Server A** (`:7070`) talks to Postgres and S3 directly.
  - **Server B** (`:7071`) goes through toxiproxy with the cloud-like benchmark profile (1 ms to
    Postgres, 20 ms to S3, as in `docker/mount-bench`).

  There are three FUSE mounts under `$STATE` (default `/tmp/claude-home-bench`):
  - `mnt-local`, on server A;
  - `mnt-cloud`, on server B;
  - `mnt-cloud-tuned`, on server B with [`mount-tuned.toml`](mount-tuned.toml).
- **Scenario** (`bench.py`): each run gets a fresh Claude home seeded with `settings.json` and
  `CLAUDE.md`, and a working directory on local disk. Claude Code (`--model claude-haiku-5-5`)
  gets the `initialize` control request and five turns:
  1. create a file;
  2. append to it;
  3. read it and count its lines;
  4. rename it with `mv` through the Bash tool;
  5. summarise it.

  A second process then `--resume`s the session for one more turn. Arms are rotated so that API
  speed changes even out. Every stdout event is timestamped. A turn's model time is the
  difference of the cumulative `duration_api_ms` between result events.
- **File I/O** (`io_micro.py`): Claude Code's file pattern without the model: transcript appends,
  `.claude.json` rewrites (a temp file, then rename), a 1 MB read, and stat.

## Run it

Needs Docker, `/dev/fuse`, sudo, a Rust toolchain, `claude` on `PATH`, and a Claude OAuth
token in a file. The token goes only into the environment of the `claude` processes.

```bash
docker/claude-home-bench/up.sh
S=/tmp/claude-home-bench; mkdir -p $S/home-local $S/mnt-{local,cloud,cloud-tuned}/claude-homes
CLAUDE_TOKEN_FILE=~/token python3 docker/claude-home-bench/bench.py --runs 10 --out $S/results.jsonl \
  --arm local=$S/home-local --arm mnt-local=$S/mnt-local/claude-homes \
  --arm mnt-cloud=$S/mnt-cloud/claude-homes --arm mnt-cloud-tuned=$S/mnt-cloud-tuned/claude-homes \
  --status mnt-local=$S/mnt-local --status mnt-cloud=$S/mnt-cloud
python3 docker/claude-home-bench/analyze.py $S/results.jsonl
python3 docker/claude-home-bench/io_micro.py --arm local=$S/home-local \
  --arm mnt-local=$S/mnt-local/claude-homes --arm mnt-cloud=$S/mnt-cloud/claude-homes --out $S/io.json
docker/claude-home-bench/down.sh
```

## Results (2026-12-18)

The host was an arm64 VM with 4 vCPU, running Claude Code 2.1.352. Values are p50 / p95 in ms, with 10 runs per arm. All 50 runs
succeeded, every session resumed, and every stored transcript line parsed as JSON.

| | Local disk | Mount, local | Mount, cloud-like | Cloud-like, tuned |
|---|---|---|---|---|
| Start (`initialize`) | 237 / 263 | 268 / 318 | 414 / 474 | 391 / 558 |
| Turn 4 (first Bash call) | 1,420 / 1,847 | 3,642 / 4,080 | 7,637 / 8,964 | 1,499 / 2,049 |
| Five turns | 7,409 / 9,479 | 9,328 / 12,573 | 13,879 / 15,758 | 7,788 / 10,538 |
| Resume start | 82 / 85 | 90 / 96 | 88 / 105 | 94 / 168 |
| Time outside the model, per turn | 38 / 183 | 65 / 2,431 | 77 / 6,414 | 75 / 255 |

The tuned column comes from a second, paired run against the cloud-like mount, which measured
12,896 ms for the five turns (p50). The other turns are within noise in every arm. A run made
about 400–425 server requests (p50), of which 220–260 were batches.

File I/O (ms, p50 / p95):

| Operation | Local disk | Mount, local | Mount, cloud-like |
|---|---|---|---|
| Append one line (open, write, close) | 0.01 / 0.01 | 0.20 / 26 | 0.21 / 91 |
| Rewrite 182 KB `.claude.json` | 1.0 / 2.2 | 14.5 / 18.7 | 51.3 / 66.5 |
| Read 1 MB | 0.03 / 0.04 | 0.12 / 0.14 | 0.12 / 0.15 |

## The slow spot

On a session's first Bash call, Claude Code writes `shell-snapshots/snapshot-<shell>-*.sh` with
about 290 separate `>>` appends. Each append opens, writes and closes the file, and all of them
come from one shell process (seen with strace). On the `fuse` backend, `close` of an edited file
waits for its save, so this makes about 290 round trips: +2.2 s on the local mount and +6.2 s on
the cloud-like mount.

`local_only_names = ["shell-snapshots", "session-env"]` keeps those per-process scratch folders
on the mount's own disk. They are never sent to the server. That brings the cloud-like mount
level with local disk. A mount that did not make `close` wait on a pure append would fix the
pattern for every program, not only Claude Code; the `nfs` backend already saves after an idle
time instead.

## Caveats

- **Mount file locks:** `flock` is not shared between mounts. Give each Claude home one mount.
  Claude Code's `.claude.json.lock` is a folder made with `mkdir`, which is exclusive within one
  mount.
- **Outside `CLAUDE_CONFIG_DIR`:** Claude Code also stats and opens `~/.claude/shell-snapshots`
  and `~/.claude/session-env` with `O_PATH`.
- **Not measured:** the remote mount profile, the `nfs` backend, and long sessions.
