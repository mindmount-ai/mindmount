# Speed, cheaper batches and a refused save at close: design

**Status:** approved by the owner on 2026-11-14. Same branch and PR as
`2026-11-12-speed-fast.md` and `2026-11-13-speed-lookups.md` (`feat/speed-fast`, PR #48), judged
with the same harness, `docker/mount-bench/`.

## Problem

1. **A batch costs about 25 ms before its first item.** Measured on an idle box under the
   cloud-like profile (Postgres +1 ms per round trip): a put batch makes 15 Postgres round trips
   one after another, a delete batch 16, about 20 ms; Postgres plans the queries on the
   partitioned tables again on every call, about 2 ms; the rest is the commit's WAL flush,
   execution and server CPU. Items add 0.31 ms (put) and 0.53 ms (delete) each, mostly
   foreign-key checks. A batch makes no S3 call and waits on no lock. On the 2-vCPU benchmark
   box, under `npm ci`'s load, a round trip costs 2.2 ms instead of 1.34, which is why the
   benchmark sees about 45–54 ms per batch. (Investigation:
   `.superpowers/sdd/2026-11-13-speed-lookups/batch-cost-findings.md`, not committed.) The
   mount sends one batch at a time, so this cost bounds how fast saves and deletes leave.
2. **A refused save is silent to the program.** A save in the group-commit queue returns from
   `close()` before it is sent. When the server refuses it (`412`: another mount saved the
   file since this mount's version), the buffer is discarded and a line goes to
   `/.mindmount/errors`, but `close()` already returned 0. Only a handle opened before the
   failure (at its `close`) or the file's next `fsync` gets `ESTALE`. A script that edits a
   file another agent edits at the same time loses its edit and never knows.

## Changes

### 1. A batch in about 7 round trips (server)

The batch keeps its answers, its atomicity per item, its audit rows and its idempotency rules.
Only the number of statements changes. For a batch whose paths cross no link:

| Today | After |
|---|---|
| `BEGIN` + `set_config`; tenant settings; idempotency cutoff (3) | one opening statement: `BEGIN`, `set_config` and, without deletes, `plan_cache_mode` (see below); the cutoff inside the statements that use it (1) |
| resolve, lock, resolve again (3) | lock with the tenant settings read in the same statement, then resolve once (2) |
| `nodes_below`, `locked_versions`, `recall_keys`, `LINKS_TO` (2–3) | one statement (1) |
| `SAVEPOINT`, the write, `RELEASE` (3, 4 for deletes) | the write, returning what the answer needs (1; 2 for a batch with puts and deletes) |
| `fetch_nodes` after the write (1, run even with no put) | none |
| `changes` insert, `remember_keys` (2) | one statement (1) |
| `COMMIT` (1) | `COMMIT` (1) |

- **Lock first.** The advisory locks are taken on the requested paths (exclusive) and their
  ancestors (shared), then the paths are resolved once. When no requested path crosses a link,
  the physical paths are the requested ones and the locks are the ones today's code takes after
  its first resolve. When a path crosses a link, the transaction is rolled back and the batch
  runs today's resolve, lock, resolve again in a fresh one (as the one-query `stat` falls back
  for links, spec `2026-11-13-speed-lookups.md` §1).
- **No savepoint.** A bulk write that fails rolls the whole transaction back; the one-by-one
  fallback runs in a fresh transaction under fresh locks, as `with_locked_retry` already starts
  over. The fallback is rare (a bulk statement refused by a constraint) and gets slower; the
  answers do not change.
- **The idempotency cutoff** is computed inside the recall and remember statements from the
  database's own `now()`, as today.
- **Tenant settings** are still read in the batch's own transaction (never cached), as
  `settings::put` requires.
- **Generic plans for a batch without deletes** on the partitioned tables
  (`SET LOCAL plan_cache_mode = force_generic_plan`, in the opening statement), so its queries
  are not planned again on every call; pruning on `tenant_id` happens at run time. A batch with
  a delete leaves the choice to Postgres: the setting also reaches the foreign-key checks of a
  node delete, and a generic plan of the carrier check (`acl_node_id = $2`) reads the tenant's
  whole partition for each deleted node, since nearly every node of a tenant shares a few
  carriers (measured: a 139-item delete in a tenant of 20,000 nodes took about 1.1 s instead of
  70 ms). Listings keep their custom plans (`listing.rs`): the setting is local to the batch's
  transaction.
- **Kept:** `synchronous_commit = on`; the foreign keys (their per-item cost is out of scope);
  the batch's answer, item by item, including `inline_max_bytes`; a JWT caller's permission
  queries (the benchmark's caller has none; they stay as they are).

Expected: a 1-item batch from about 25 ms to about 15 ms on an idle box; under `npm ci`-like
load, from about 45 ms to about 30 ms.

### 2. `close()` reports a refused save of a file on the server (mount)

- **Which saves:** a save at `flush` (each `close` of a handle that wrote) whose queue entry
  carries `If-Match`, that is, a file saved on top of a version this mount saw on the server.
  This includes a file deleted and created again in this mount while the delete is queued
  (`rm f; echo x > f`: the put takes the delete's `If-Match`, spec "When uploads happen").
- **What it does:** the `close` queues the save as today, then sends the queue and waits for
  its answer, as `fsync` does ("Send the queue and wait"), holding no lock. When the batch
  refuses the save, that `close` returns `ESTALE` (it checks the file's shared write state after the wait, so it reports even if another handle took the file's one kept error);
  the buffer is discarded and the errors file gets its line, as today.
- **Unchanged:**
  - A new file (`If-None-Match: *`) or a save with no condition still returns from `close`
    before its save, so `npm ci`, `git clone` and `cp -r` keep their speed. Two mounts rarely
    create the same new name at the same moment.
  - A save left to the last `release` (a file only truncated or created, with no write) stays
    silent: the kernel ignores `release` errors.
  - `unlink` still returns before its delete: a refused delete stays silent (the file shows
    again, the errors file has the line). Waiting there would make `rm -rf` far slower.
  - Files saved directly (over the inline limit, `O_APPEND`, a replay) already wait.
- **Cost:** each such `close` waits for one batch, about 15 ms on an idle box after change 1
  (about 30 ms under load). Programs that close many such files at once share batches; a
  program that rewrites existing files one after another pays it per file. `git checkout`
  rewrites each changed file this way.

## What does not change

API routes and wire types; the batch's answers and rules (atomicity per item, conditions,
idempotency keys, audit rows); the mount's freshness (1 s); folder prefetch; the queue's window,
size limits and one batch in flight.

## Tests

- **Server:**
  - The batch's answers for every item kind (put, delete, new, replaced, refused, keyed and
    replayed, a path crossing a link, a bulk write that falls back to one by one), before and
    after (a guard test).
  - A statement count through `pg_stat_statements` (as `browse.rs` does): a put batch and a
    delete batch with no link make the expected number of statements; a batch crossing a link
    still answers correctly.
  - `query_plans` covers the new statements.
- **Mount, core:**
  - `close` of an edited server file whose save is refused returns `ESTALE`, and the errors
    file has the line.
  - `close` of a new file returns before its save.
  - `rm f; echo x > f` refused: `close` returns `ESTALE`.
- **Mount, e2e (kernel path):** two mounts edit the same file; the one whose save loses gets
  `ESTALE` from `close` (Python raises `OSError`).
- **Docs:** mount spec "When uploads happen", "Errors" and "Lost saves"; README "Mount".

## How it is measured

One run of `docker/mount-bench/run.sh --profile cloud-like` at the end, alone on the box, and
`run.sh compare` against `20261114T203938Z`: time, ratio, requests and batches per step; batch
server time per step; `git checkout` and `npm install after the bump`, which rewrite existing
files, watched for the cost of change 2. Never the remote-mount profile (the owner runs it at
the very end).

## Out of scope

- Batch-level foreign-key checks or fewer partitions (the per-item cost): they change how data
  integrity is enforced and need a migration; their own spec.
- Conflict copies (keeping a refused save's content).
- Hooks that show new `/.mindmount/errors` lines to agents (Claude Code, Codex, OpenClaw and
  others): later.
- Locks across mounts (`flock`, `fcntl`).
- A change feed; a server folder delete.
- Listing a server folder at its first lookup miss instead of its second: a replay of the
  2026-11-14 request trace (`.superpowers/sdd/2026-11-13-speed-lookups/first-miss-listing-sim.md`,
  not committed) gives 1–6% fewer requests per step but the same or more server time (from
  −0.4 s to +4.9 s), since a listing costs about two stats and replaces one.
- Seen in the investigation and left: under heavy put and delete churn in one small tenant,
  long-lived pool connections slowed 139-item deletes to 340–560 ms until the server
  reconnected (likely foreign-key check plans over a partition full of dead rows). Not seen on
  a fresh database.
