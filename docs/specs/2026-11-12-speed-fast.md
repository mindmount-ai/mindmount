# Speed, make it fast: design

**Status:** designed in a brainstorming session with the owner proxy (an agent that answers
as the owner would), 2026-11-12. The owner said not to wait for his approval of the spec; choices that need him are listed under "Needs
your call" in the issue's decisions comment, each with the default this spec uses.
**Source:** initiative note `docs/product/initiatives/3-speed-fast.md` (local, not in the
repository). Its decisions 1–14 and "done when" were agreed with the owner on 2026-11-12 and are
taken as given here. This is the second of two stacked PRs: it is built on branch
`feat/speed-benchmark` (PR #46, head `15a2eda`) and judged with that PR's harness,
`docker/mount-bench/` (spec `2026-11-12-speed-benchmark.md`). Code facts are from `15a2eda`.

## Goal

Agent work through the mount runs close to local-disk speed, including dependency installs
(`npm ci`, `rm -rf node_modules`) and `git clone`. Four changes do it: one batch endpoint that
takes puts and deletes, a mount that sends saves and deletes in groups, fewer lookups and
uploads in the mount, and less server time per request.

## Done when

- In the **cloud-like** benchmark profile: within 5× local disk for `npm ci`, `npm install
  after the bump`, `npm install again`, `git clone` and `cold grep -r` (a mount time under 1 s
  always passes); within 10× for `rm -rf node_modules` and `cp -r node_modules`. The local and
  remote-mount profiles are reported, never a pass or fail.
- **A miss does not hold the PR.** The PR ships with its numbers. Each missed scenario gets an
  issue that says where its time goes (request counts per route, server time), and the owner
  decides whether it blocks v0.1.

## Context

What exists at `15a2eda`:

- **Baseline, cloud-like** (PR #46, run folder
  `.worktrees/speed-bench/target/bench/20261112T183004Z/` on the dev box): `npm ci` 3.1 s local
  against 303.1 s on the mount (98×, 57,652 requests: 47,507 `stat`, of which 17,441 answered
  404, and 10,145 `PUT`); `rm -rf node_modules` 2,264×; `cp -r node_modules` 2,703×; `git clone`
  60×; cold `grep -r` 1.5×. Server time per request: `stat` about 13 ms, `PUT` about 48 ms,
  `DELETE` about 23 ms. Remote mount is partial (3 of 13 steps). These numbers stay as history;
  the gated "before" is re-run with this PR's harness (decision 17).
- **Writes.** A single `PUT` (`api/files.rs` `put_file`) runs a read-only preflight
  transaction (resolve, access, tenant settings), streams the body (`ingest.rs`), then a locked
  write transaction (`store/write.rs` `commit_write`: resolve, path locks, resolve again,
  version, nodes below, external key, insert or update, fetch, audit, snapshot, idempotency
  row): about 17 statements in 2 transactions. Every tenant transaction opens with `BEGIN`,
  (for reads) `SET TRANSACTION … READ ONLY`, and `set_config('mindmount.tenant', …)`, each its
  own round trip (`db.rs`). In the cloud-like profile each round trip to Postgres carries 1 ms.
- **`POST /v1/write-batch`** (`store/batch/write.rs`) is set-based: about 10 statements for the
  whole batch whatever its size, all or nothing, text only (`WriteBatchItem.content: String`),
  1,000 items or 50 MB, no idempotency key, no deletes. No CLI command uses it; the client
  (`endpoints/batch.rs`), the server bench, mount tests and mount-e2e helpers do.
- **Mount saves** (`crates/mindmount-mount/src/core/write/`): `flush` (each `close`) uploads a
  written file under its mount file lock and returns the error to `close()`; a file only created or
  truncated is saved at its last `release`; `release` discards any other dirty buffer.
  `unlink` stats (or uses a fresh record) and sends `DELETE` with `If-Match`. Each upload,
  delete and move carries an `Idempotency-Key`; a key whose outcome is unknown is kept and
  reused (mount spec "Lost saves", Concurrency model rule 4). Only reads are batched
  (`read-batch`).
- **Exclusive create** (`O_CREAT|O_EXCL`, `open.rs` `create_exclusive`) sends an empty `PUT`
  with `If-None-Match: *` at once; the content follows at `close` as a second `PUT`.
- **Not found.** A lookup of a name the mount does not know asks the server (`lookup.rs`); a
  real 404 is cached by the kernel for `negative_ttl` (1 s). New files in new folders cost a
  404 lookup each.
- **Default rejected names** (`names.rs`): `node_modules`, `.venv`, `venv`, `__pycache__`,
  `.git`, `target`, `.tox`, `.mypy_cache`, `.pytest_cache`, `.cache`, `*.swp`, `*.swo`, `*~`,
  `.#*`, `4913`. The bench mount config allows all but the editor names.
- **The tenant's inline limit** (`inline_max_bytes`, 256 KiB default, ceiling
  `max_inline_setting` 1 MiB) is readable only by admins (`GET /v1/tenant/settings`).
- **The mount implements no `fsyncdir`**; `fsync` and `flush` of a read handle return success
  with no request (`release.rs` `save_handle`).
- **The node foreign keys** have no index for `(acl_node_id, tenant_id)`, so each deleted node
  scans its tenant for nodes that name it as their carrier. Old branch `perf/benchmark-report`
  has the index (commit `40cb0a7`) and the folder-move fix that skips unchanged carriers
  (`013bb7b`, 800k move: 254 s to 87 s); commit `0f7a192` there opens a tenant transaction in one
  round trip.

## Decisions

Owner decisions (2026-11-12, from the initiative note; short form, the note has the full text):

1. `POST /v1/batch` replaces `write-batch`; no old version is kept. It takes an ordered list of
   `put` and `delete` items. A `put` replaces a whole file. Appends and moves stay outside.
2. One transaction; path locks for every item taken up front in sorted order; a rejected item is
   rolled back alone; one result per item, in order.
3. Caps: 1,000 items or 64 MiB. The plan checks the lock count against
   `max_locks_per_transaction` in the production-like Postgres profile.
4. Only small files go in a batch: at or under the tenant's `inline_max_bytes`, so a batch never
   touches S3. Larger files use the single-file `PUT` at once.
5. Binary content travels without base64.
6. The mount queues saves and deletes and sends them as one batch within
   `group_commit_window_ms` (10 ms default) or at the cap. `close()` of a queued save returns before the save
   reaches the server (except an edit of a server version, which waits: speed-batches spec, change 2). `fsync`, a rename or move, an append, and unmount send the queue and wait.
7. Accepted trade: a crash inside the window loses the queued files; another machine sees a file
   up to the window later.
8. A failed item goes to `/.mindmount/errors` and is returned as the error of that path's next
   `fsync` or `close`. A read of a queued file on the same mount is served from the local
   buffer. `/.mindmount/status` shows the queue depth.
9. Inside a folder this mount created, the mount answers "not found" itself for `negative_ttl`
   (1 s) from its creation; a listing fetch of that folder ends it early.
10. Exclusive create sends no empty upload: the file is sent once, in a batch, as a `put` that
    must not exist. Names on a configurable immediate-claim list (default `*.lock`) still claim
    the name at once.
11. `node_modules`, `.venv`, `venv` and `target` leave the default rejected names. `.git` leaves
    only if `git clone` meets 5×; the PR shows the ratio. The tool-specific names stay.
12. Less time per request in the cloud-like profile, not fewer statements; the first step is
    resolving the path once per write. Statement counts and `query_plans` are diagnostics.
13. The node foreign keys stay; add the carrier index `nodes (acl_node_id, tenant_id)`.
14. Port the folder-move fix that skips unchanged carriers. The migration is renumbered.

Team lead rulings (relayed from the owner, 2026-11-12):

15. **Harness additions** as small early tasks: `--profile <name>` runs one benchmark profile,
    and each step prints `starting <step>` when it begins. A live request count is optional and
    left out (decision 23).
16. **No spec gate:** the owner reviews the issue and the PR, not this file before the plan.
17. **"Before" is re-run** with this PR's harness on the unchanged product code (`15a2eda`),
    cloud-like profile plus the local-disk medians, before any product change. That run is the
    "before" of the PR's gated before/after table. PR #46's numbers stay as history and are
    the "before" column for the local and remote-mount profiles, labelled so.

Decided in the design session (owner proxy):

18. **The batch runs set-based, with a per-item fallback.** All checks run in bulk; an item that
    fails a check gets its own error and is left out; the rest are written by a few `unnest`
    statements under one savepoint. If a bulk statement still fails (a race the checks missed,
    such as an external key taken meanwhile), that savepoint is rolled back and the remaining
    items are written one by one, each under its own savepoint, through the single-file write
    and delete code. This meets decision 2 by its result (one result per item, a rejected item
    rolled back alone), not by one savepoint per item; one savepoint per item costs about 8–10
    round trips per file and cannot meet the `npm ci` gate. **A batch that names one path twice,
    or a path and a path below it, is rejected whole** (400), so items never depend on each
    other's order. (Needs the owner's call; this is the default.)
19. **Wire format: `multipart/form-data`.** Part `items` holds the JSON list; each put names its
    own `application/octet-stream` body part. The response is JSON. axum's `multipart` and
    reqwest's `multipart` features are turned on; no parser of our own.
20. **A key per item.** Each item may carry its own idempotency key, recorded in the existing
    `idempotency_keys` table with the single-file operation names, path matching and expiry. A
    retried item whose key is recorded answers its recorded result. There is no batch-level key.
21. **Every batch response carries the tenant's `inline_max_bytes`.** The mount starts from the
    server's default (one constant, moved to `mindmount-proto`) and adopts each answer's value.
    A put over the tenant's limit is rejected alone (`too_large`), and the mount then sends that
    file as a single `PUT`.
22. **One batch in flight per mount.** Entries that arrive meanwhile wait for the next batch, so
    batches grow when the server is slow. `fsync` has one rule: send the queue and wait. When the
    queue is full (the batch caps) while a batch is in flight, a `close` that would add an entry
    waits for room. A failed queued delete shows the file again and logs the failure.
23. **The gate reads the step's wall time with a sync at its end.** Every timed step, on both
    sides, ends with `sync <marker file>`: an fsync, which makes the mount send its queue and
    wait (decision 6). The marker is an empty file the suite creates untimed at the root of each
    benchmark profile and of local disk, outside anything a step deletes. At `15a2eda` an fsync
    of a clean read handle sends no save (only the open's lookup, if its record is stale), so the same harness runs the
    "before". The time until the counts settled stays in the report as a
    check. The live request count is left out: "starting <step>" is the sign of life asked for.
24. **Server per-request work is three items:** one round trip to open a tenant transaction
    (and no pool ping before each request); a single `PUT` with a declared length within the
    inline-limit ceiling skips the read-only preflight; the carrier index and the folder-move fix.
    Further server work comes only where the "after" run shows the time goes, as a follow-up
    issue per missed scenario.
25. **Order of work:** glossary; harness and the "before" run; server per-request work; the
    batch endpoint (with `write-batch` removed in the same step); the mount; docs, the "after"
    run in all three profiles, the `.git` default and the follow-up issues.

From the spec reviews (a fresh reviewer against the code, and the owner proxy):

26. **The queue is what this mount shows.** A queued delete hides its name from every check
    the mount makes (lookup, `mkdir`, `create`, `rename`, `unlink`); `rmdir` of a folder whose
    listed entries this mount all removed answers locally and sends nothing. Without this,
    `rm -rf node_modules` fails with `ENOTEMPTY` and `rm -rf x; mkdir x` with `EEXIST`.
27. **A merged entry keeps its first condition** (section 5 table), so `rm f; echo x > f` saves
    a new version instead of a false `ESTALE`.
28. **Lock order changes.** The sender holds a file's mount file lock only to copy and to apply,
    never across the send, and takes no path pass; a rename sends the queue and waits after it
    registers its root and before it takes locks; `unlink` takes a path pass; every wait holds
    no lock. The mount spec's bullets "One file, one sequence of changes" and "Lock order" are amended.
29. **Shutdown sends the queue first**; a whole batch refused with `400` (a mount bug) or `413` (a mount bug or a proxy)
    fails its items loudly, with no fallback path (a `413` names a proxy body-size limit as a
    likely cause, and the README states the proxy limit; team lead); the batch caps are constants shared by
    server and mount, not settings; the batch handler applies concealment per item.

## Design

### 1. Words

Added to `docs/glossary.md` first:

- **Batch**: one `POST /v1/batch` request: an ordered list of puts and deletes of small files,
  run in one transaction, with one result per item. A rejected item is rolled back alone.
- **Group commit**: the mount's way of saving: saves and deletes wait in a queue for up to
  `group_commit_window_ms` and go to the server together, as one batch.
- **Immediate-claim list**: the mount's list of name patterns (default `*.lock`) whose exclusive
  create claims the name on the server at once, so lock files stay exclusive across machines.

### 2. Harness (`docker/mount-bench/`)

- `run.sh --profile <name>` measures the local-disk medians and then only that profile (one of
  `steps.mjs --profiles`, or `real-s3`, which still needs `BENCH_S3_BUCKET`). It combines with
  `--smoke`. An unknown name exits 2 with the list. The header records the profiles a run
  measured; `compare` shows only profiles both runs have.
- `run-suite.sh` prints `starting <local disk or profile> / <group> / <step>` before each timed command.
- Before its groups, the suite creates an empty file `.bench-sync` at the root of local disk and
  of each benchmark profile, untimed. Each timed step runs its command and then `sync
  <root>/.bench-sync`; the step's time covers both. The report notes "each step ends with a
  sync" and why. A step whose time until the counts settled exceeds its wall time by more than one
  settle interval (500 ms) is flagged: work left the mount after the sync.
- The README describes `--profile`, the sync, and that before and after come from the same
  harness.
- Checked with `run.sh --smoke` at the harness commit (still `15a2eda`'s product code), then
  the "before" run: `run.sh --profile cloud-like`, on a quiet box.

### 3. Server: less time per request

1. **Open a tenant transaction in one round trip.** `Db::tenant_tx` and `tenant_read_tx` send
   `BEGIN [ISOLATION LEVEL REPEATABLE READ, READ ONLY]; SELECT set_config('mindmount.tenant',
   '<uuid>', true)` as one statement string (`begin_with`). The tenant id is formatted into the
   SQL, which is safe only because `TenantId` prints a hyphenated UUID: the function that builds
   the statement takes a `TenantId`, never a string, so the rule lives in its type. The
   connect options keep `extra_float_digits(None)` (PgBouncer, `db.rs`). The pool stops pinging a
   connection before handing it out (`test_before_acquire(false)`): a connection that died while
   idle fails the opening statement, which is sent once more on another connection, since
   nothing of the request has run yet. A second loss is the request's error.
2. **A small `PUT` resolves its path once.** When `Content-Length` is present and within the
   ceiling `max_inline_setting`, `put_file` skips `preflight_write`: it reads the body into
   memory, then the write transaction reads the tenant settings and, if the body is within the
   tenant's `inline_max_bytes`, stores it inline. A body over the tenant's limit (a tenant whose
   limit is below the ceiling) makes the transaction commit having written nothing; the body is
   then uploaded to S3 from memory, and `commit_write` runs again and writes a blob, which is
   valid at any limit: no S3 call ever runs while path locks are held.
   Every check that the preflight ran still runs inside the write transaction, under the locks,
   with the same errors. A `PUT` without a length, or over the ceiling, keeps its preflight.
3. **Carrier index**: a new migration `0007_nodes_carrier_index.sql`, `CREATE INDEX
   nodes_carrier ON nodes (acl_node_id, tenant_id)`, with the old commit's comment (why
   `acl_node_id` leads).
4. **Folder move skips unchanged carriers** (`store/moves.rs`): the rebase updates a row's
   `acl_node_id` only when it changes, as in old commit `013bb7b`.

Statement counts per route are measured before and after each item as a diagnostic (the plan
says how), and `cargo test -p mindmount-server --test query_plans` runs because SQL changes.

### 4. `POST /v1/batch`

**Request:** `multipart/form-data`, scope `fs:write`.

- Part `items` (JSON, first): `{"items": [ … ]}`. Each item:

  | Field | `put` | `delete` | Meaning |
  |---|---|---|---|
  | `op` | `"put"` | `"delete"` | |
  | `path` | yes | yes | requested path; links on the way are followed; a link at the path is followed by a put (as `PUT`) and refused for a delete with 400 (as `DELETE`) |
  | `body` | yes | — | the name of this put's body part |
  | `if_match` | optional | optional | an ETag, as the `If-Match` header |
  | `if_none_match` | optional | — | only `"*"`: the file must not exist; never with `if_match` |
  | `key` | optional | optional | a UUID, as the `Idempotency-Key` header |
  | `media_type`, `metadata`, `external_key` | optional | — | as the `PUT` headers |

- One part per put body, `application/octet-stream`, named as its item's `body`.
- Refused whole with 400, before any database work: no `items` part or bad JSON; an empty list;
  a put whose part is missing; a part no item names; a part name used twice; `if_match` with
  `if_none_match`; the same path twice; a path at or above another item's path; the root.
  Refused whole with 413: more than `BATCH_MAX_ITEMS` (1,000) items, or put bodies that add up
  to more than `BATCH_MAX_BYTES` (64 MiB); the request as a whole may add up to 8 MiB more for
  the `items` part and part headers. A put body over the tenant's inline limit is that item's
  own `too_large`, whatever its size. A token path check (`check_requested_path`) failure is the item's own result.

**Response:** 200 whenever the batch was read, JSON:

```json
{"inline_max_bytes": 262144,
 "items": [{"status": 201, "entry": {…}},
           {"status": 204},
           {"status": 412, "error": {"code": "precondition_failed", "message": "…"}}]}
```

One result per item, in request order. `status` is what the single-file route would answer
(200 replaced, 201 created, 204 deleted, or its error status); `error` is the same error body,
after the same concealment rule (an item the caller may not see answers as not found). The
handler applies that rule to each item itself, as the concealment middleware does for a single
request (`answer_for_caller`); the batch response never carries an obstruction for the
middleware.
`inline_max_bytes` is the tenant's limit as read in this transaction.

**Run** (one tenant transaction, opened in one round trip):

1. Resolve every path (a put follows a final link, a delete does not), take the path locks in
   one sorted pass (exclusive on each physical path, shared on its folders above), resolve
   again: the existing `LockBatch`, given each item's follow mode.
2. In bulk: tenant settings, readable carriers, nodes below the new paths, write access per
   item, current versions (`FOR UPDATE`), recorded keys, external-key holders. An item that
   fails a check (access, a folder in the way, a precondition, a link where a file is
   expected, a put over the tenant's `inline_max_bytes`, a key clash, two items that reach one
   file through links) gets its error and is left out. An item whose key is recorded gets its
   recorded result and is left out. (Unlike the single-file routes, which look a key up only after
   a refusal, the batch looks all keys up first: one bulk read, the same result.)
3. Under one savepoint, for the remaining items: delete the deleted nodes (and record the
   `unlink` of each link that pointed at them), update the replaced files, insert the new ones
   (each put stored by the upload rule: `content_text` or `content_bytes`), then one insert each
   for the audit rows, the snapshots under a snapshot setting, and the idempotency rows of the
   keyed items.
4. If a statement in step 3 fails, roll the savepoint back and run the remaining items one by
   one in list order, each under its own savepoint, through `write_locked` and
   `delete_file_locked` and the single-file `remember`; an item's error is its result.
5. Commit, and answer.

Each item is its own change in the audit log (`create`, `write` or `delete`), as if sent alone.
A batch never touches S3: deletes leave blob removal to the sweep, as `DELETE` does today.

**Limits:** the caps are constants in `mindmount-proto`, `BATCH_MAX_ITEMS` (1,000) and
`BATCH_MAX_BYTES` (64 MiB), read by the server and the mount alike; they are not server
settings, so the two sides cannot disagree. The config keys `write_batch_max_items` and
`write_batch_max_bytes` go. The default inline limit (256 KiB) also moves to a constant in
`mindmount-proto`: the server config defaults to it, and the mount uses it as its starting guess
of the tenant's limit. Any `fs:write` caller now sees its tenant's inline limit in a batch answer; that is
intended (it is no secret, and an oversized `PUT` shows it anyway). The plan checks the
lock count of a 1,000-item batch of deep paths (about 5 advisory locks per item) against
`max_locks_per_transaction` × `max_connections` in `postgres-profile.conf`, and times one
1,000-item batch in the cloud-like stack.

**Removed in the same change:** `/v1/write-batch`, `WriteBatchItem`, `WriteBatchRequest`,
`WriteBatchResponse`, `Client::write_batch`, the route constant, its OpenAPI entries and config
keys. Every user moves to `/v1/batch` and `Client::batch`: server tests and bench, mount tests,
mount-e2e's `write_batch` helper (`conftest.py`, `bench.py`, `test_behaviour.py`), the
comment in `docker/mount-bench/postgres-profile.conf`. README sections that name `write-batch`
are rewritten.

**Client:** `Client::batch(items) -> BatchResponse`, items with their bodies as `Bytes`. A
batch whose every item has a key is retried on transient failures like a keyed `PUT`; a batch
with an unkeyed item is sent again only when the server says it did not start.

### 5. Mount: group commit

New settings (TOML `--config`, `MountSettings`): `group_commit_window_ms` (10; 0 means no
window: the sender sends as soon as no batch is in flight) and `immediate_claim_names`
(`["*.lock"]`). The batch caps come from `mindmount-proto`.

**What enters the queue.** The queue holds at most one entry per path.

- A save at `flush` or `release` (today's rules for when a save happens are kept) of a
  whole-file buffer within the known inline limit, with no upload of unknown outcome pending.
  A buffer over the limit, an append-only buffer, and a pending replay keep today's direct
  upload, each in its own task that holds that file's mount file lock for its upload, as a
  direct save always has.
- An `unlink` of a server file. The mount checks it as today (a fresh record or one `stat`),
  then, at once: queues a `delete` with today's `If-Match` base, hides the name (section
  "The queue in the mount's view"), orphans the inode (open handles keep their buffer, as
  today) and applies its own change `Removed`. An `unlink` of a file whose first save is queued
  and not yet sent drops that entry: no request at all.
- An exclusive create whose name is not on the immediate-claim list (section 6).

**Merging entries.** A new entry for a path that has a queued entry replaces it and keeps the
condition the first one was queued with:

| Queued | New | Result |
|---|---|---|
| delete of a server file (base B) | put (the name was created again) | put with `If-Match: B`: a new version of that file |
| put of a server file (base B) | delete | delete with `If-Match: B` |
| put of a file not yet on the server | delete | both dropped; nothing is sent |
| put that must not exist (exclusive create) | put | put that must not exist |
| put | put | the newer buffer, the first condition |

An entry for a path whose entry is in the batch in flight waits in the queue and takes its
condition when the next batch is built: the in-flight result's new ETag for a put, "must not
exist" after a delete that succeeded.

**The queue in the mount's view.** Until its result is applied, a queued or in-flight entry is
what this mount shows:

- A queued delete hides its path: `lookup`, `getattr`, the "name is free" checks of `mkdir`,
  `create` and `rename`, and `unlink` treat it as absent without a request, and listings leave
  it out. The hide ends when the delete's result is applied: on success the server agrees; on a
  failure the mount drops the hide and its record of the path, so the server's file shows again.
- `rmdir` of a server folder answers locally when every entry of the folder's last listing
  fetched by this mount (the `opendir` that `rm -r` does) is now removed by this mount (a queued or sent delete, or a folder removed this way). The folder
  is forgotten, as `forget_vanished_folder` does, and hidden like a queued delete until the
  deletes below it are applied. Nothing is sent: the implicit folder vanishes on the server when
  its last file goes. If a delete below it fails, the file shows again and so do the hidden
  folders above it. Otherwise (an anchor, no such listing, or entries left), `rmdir` sends the
  queue and waits, then runs today's check. Accepted: a file another client writes into the
  folder meanwhile shows on the next listing.
- A queued put's file is a pending create, or a server file with a dirty write state, as today.

**The sender.** One task per mount; one batch in flight. The window starts at the first entry;
when it ends, or the queue holds a full batch, the sender builds a batch from the queue in
order. It ends the batch before an entry whose path is at, above or below a path already in it
(that entry starts the next batch), so the server's nesting refusal never reaches a correct
mount. For each put it takes the file's mount file lock, copies the buffer, reads its path and
base, and lets go (a short hold per file). It sends the batch holding no lock. Then, per item,
under that file's mount file lock only, it applies the result as a direct save does today (new
ETag, content cache, own change; `ESTALE` and a lost buffer on a conflict). A write made to the
buffer during the send leaves the file dirty, and its next `flush` queues it again. The sender
never takes a path pass and never waits for a rename root.

**Lock order** (amends the mount spec's "Lock order" and "One file, one sequence of changes" bullets).

- The "One file, one sequence of changes" bullet changes: a queued save is no longer one hold of its mount file
  lock. The sender holds it while the buffer is copied and while the result is applied, not
  during the send. The file cannot change path in between, because of the next rule. A direct
  save (a file the batch cannot carry) holds the lock for its whole upload, as before.
- A rename registers its root, waits for the batch in flight, then sends the queue and waits
  (holding only the root), and only then computes its lock set and takes mount file locks. While
  the root is registered no entry at or below it can join the queue: a save takes a path pass
  before it queues, and `unlink` now takes a path pass before its mount file lock too.
- Every wait for the sender (`fsync`, a rename, an append, a truncate of a closed file,
  `rmdir`, back-pressure) happens holding no mount file lock and no pass. A `flush` that finds
  the queue full lets go of its lock and pass, waits for room, and starts again.

**Waiting.** "Send the queue and wait" means: wait for the batch in flight, send what is queued
at once, and wait for its answer. These do it before their own work: `fsync` (any handle,
including a read handle, so `sync FILE` works), a rename or move, an append, a truncate of a
closed file, and `rmdir` when it cannot answer locally. After the wait, `fsync` saves directly
what the queue does not take (a large or append buffer), as today, and returns its file's kept
error, if any.

**Holding the file.** A queued file's write state stays installed after its last `release`, so
`stat`, `open` and reads on this mount see the buffer (decision 8). The sender uninstalls it once
the result is applied and no handle is left. A pending create stays one until its first save is
applied. Once no handle is left, a queued whole file within the inline limit keeps its content in
memory and closes its temp file: many files are held, and an open file each
would pass the usual limit of 1,024 open files per process (`EMFILE` on every later create). The
memory is bounded by bytes: at most about three full batches, about 192 MiB of queued and in-flight
file content (a full queue, the batch in flight, and the request body of a file that is both in
flight and already held; see Back-pressure). Direct saves of files over the inline limit are not
counted; each holds its own upload body (up to 64 MiB). A file larger than its queued entry counts
(written after it was queued) keeps its temp file until it is queued again. The next change to a
file held in memory moves it back into a temp file.

**Back-pressure.** When the queue holds a full batch (1,000 entries or 64 MiB of bodies) while a
batch is in flight, a `flush` or `release` that would add an entry, or add bytes to a queued one
(a file that grew since it was queued), waits for room, as above. Puts waiting behind a resent
delete count against the 64 MiB too. So at most about three full batches, about 192 MiB of queued
and in-flight file content, are held in memory (see "Holding the file"); direct saves of files
over the inline limit are not counted.

**Keys and lost answers.** Each item carries a key, kept with its entry. After a lost answer
(timeout, dropped connection, `5xx` after the client's retries) every item keeps its key and
stays queued; waiters get the error (`EIO` or `ETIMEDOUT`, as a failed direct save today), and
the sender tries again in the background with exponential backoff (100 ms doubling, capped at
5 s). While such an entry at or below a path is retried, `rename`, `unlink` and `rmdir` of that
path fail with the wait's error and change nothing. Rule 4 holds item
by item: a put is sent as its buffer is now, and an answer whose SHA-256 differs from what was
sent is an older attempt's result, taken as the base for one more save. A key recorded by a
batch item replays for a single `PUT` or `DELETE` with the same key and path, and the other way
round (same operation names, same path matching).

A lasting failure (the server down, or a server bug that fails every attempt) holds the queue
until it ends, as it would hold single requests; a statement that fails for one item is already
isolated by the server's per-item fallback (section 4, step 4), so no client-side split exists.

**A whole batch refused.** A `400` means a mount bug (the sender keeps batches valid, and the
caps are shared constants). A `413` is either a mount bug or a limit on the path to the server:
a reverse proxy in front of it (nginx's default `client_max_body_size` is 1 MiB). There is no
second path: every item of that batch fails with `EIO`, each gets a line in
`/.mindmount/errors` naming the refusal, and the server's error goes to the mount's log. Those
files are not sent again on the mount's own initiative: `fsync` returns `EIO` until the file is
written again, and shutdown lists it as unsaved (refused). For a
`413` the line and the log say "the request body is over a limit on the path to the server (a
proxy body-size limit?)". The README's server deploy notes say that a proxy's body limit must be
at least `BATCH_MAX_BYTES` plus `BATCH_OVERHEAD_BYTES` (72 MiB). A `401` or `403` fails every item as the single request would.

**Failures of one item.** A rejected item writes a line to `/.mindmount/errors` (operation `save`,
`delete` or `create` for a lost exclusive create; path, error, detail, as today's lines). The
error is kept on the file's inode and returned once by `close` of a handle opened before the
failure; otherwise the next `fsync` reports it. `close` of a queued save returns before the
save (except an edit of a server version, which waits: speed-batches spec, change 2); a file saved directly (over the inline limit, `O_APPEND`, a replay) still waits and
returns its own error. A conflict
(`412`) loses the buffer as today (`ESTALE`). A failed delete ends the hide (above); the mount
never claims the delete happened. A put rejected as `too_large` is sent at once as a single
`PUT`, and its outcome is that `PUT`'s.

**Unmount and shutdown.** `shutdown` first has the sender send the queue (one batch after
another) within `shutdown_flush_deadline`, then saves directly, as today, the live writes the
queue does not take. Entries it could not send are logged and counted as unsaved in its report.
The mount spec's shutdown text says so.

**Status.** `/.mindmount/status` adds `queued: <entries>` and `batch in flight: <items or 0>`;
the README "Status folder" text names both.

### 6. Exclusive create and the immediate-claim list

- An exclusive create (`O_CREAT|O_EXCL`) of a name not on the immediate-claim list is created
  locally, as a plain create is, and marked "must not exist". Its first save goes in the batch
  with `if_none_match: "*"`. A name that already exists elsewhere is found late: the item fails
  with `412`, the buffer is lost (`ESTALE` as above), and the line, operation `create`, names
  the exclusive create. The kernel looks the name up before it creates, so a name that
  exists on the server is refused at once (`EEXIST`), as today; only a name created elsewhere
  between that lookup and the save fails late.
- A name on the immediate-claim list keeps today's path: an empty `PUT` with `If-None-Match:
  *` at once, `EEXIST` on `412`. Its content follows later through the queue.
- The list is globs on the file name, like `rejected_names`. Two `git commit`s racing on
  `.git/index.lock` from two machines: one gets `EEXIST`.

### 7. New folders answer "not found" locally

- `mkdir` on this mount notes the folder's creation time. For `negative_ttl` from then, a lookup
  of a name inside it that the mount does not know answers not found without a request, cached
  by the kernel only for the rest of that time; so does the "name is free" `stat` of a `mkdir`
  inside it. "Knows" means any inode in the mount's table at that path, whatever its origin
  (a file saved here, or moved in by a rename, included), or a queue entry. A folder made inside
  such a folder gets its own note. The note belongs to the folder's inode, so a rename of the
  folder carries it.
- The note ends when the time is up, or when a listing of the folder is fetched from the server
  (an `opendir`): from then the server's answer counts. A file another machine writes inside
  shows within about 1 s, as today.

### 8. Default rejected names

`node_modules`, `.venv`, `venv` and `target` leave `DEFAULT_REJECTED_NAMES`. `.git` left too: the "after"
run's cloud-like `git clone` was 2.5× local disk (≤ 5×). It would have stayed had the ratio been
above 5×; the PR shows the ratio. The other names stay. The mount spec's "Rejected names" and README follow.

### 9. Docs

- The mount spec (`2026-10-24-mindmount-mount-design.md`): "Configuration", "Creating", "When
  uploads happen" (the queue), the request-count table, "Lost saves" (keys per item), "Folders"
  (new folders), "Rejected names", "Status folder"; README "Mount" the same.
- The mount spec also loses the non-goal "queued writes", and changes "Times of a pending
  change" (an exclusive create no longer replies with a server record), "Negative TTL … only
  after a real `404`" (new folders, section 7), the "Lock order" and "One file, one sequence of changes" bullets
  (section 5), and the shutdown text.
- The glossary's **Save** and **Dirty file** entries: a save may wait in the queue after
  `close`.
- The server spec and README: `/v1/batch` replaces `/v1/write-batch` (route list, keys,
  limits, lock count, the performance table row).

## Testing

- **Server `it`** (`tests/it/batch.rs`, rewritten for `/v1/batch`): puts and deletes mixed;
  text and binary bodies; each refusal of the request shape; one rejected item among good ones
  (precondition, access, folder in the way, `too_large`) leaves the others written; a key
  replays its item's result in a retried batch with new items; the fallback path (an external
  key taken by a concurrent write) gives the same results as the bulk path; the stored rows
  equal those of single `PUT`s (the existing `a_batch_stores_the_same_rows_as_a_put`); audit
  rows and snapshots per item; concealment of a hidden item. Tests for the one-round-trip open
  (a lost idle connection is retried once), the small `PUT` without preflight (same errors as
  before, a body over a lowered tenant limit still lands in S3), the carrier index (in
  `query_plans`) and the folder move (unchanged carriers not rewritten).
- **Mount core `it`** (`crates/mindmount-mount/tests/it/`, a new `group_commit.rs`): `close`
  of a queued save returns before the save (an edit of a server version waits, see speed-batches spec) and a read on the mount sees the content; many closes become one
  batch; `fsync` sends and waits; rename, append and unmount wait; an unlink of an unsent new
  file sends nothing; a failed put and a failed delete reach the errors file and the next
  `close`; back-pressure at the cap; a lost answer is resent with the same keys; exclusive
  create through the batch and through the immediate-claim list; new-folder lookups send no
  `stat`; the status lines. Also: each merge rule of the queue (`rm f; echo x > f` saves a new
  version with no false `ESTALE`; `rm a; mkdir a; echo > a/x` works and splits the batch);
  `rm -r` of a server tree sends no request until the batch and `rmdir` answers locally, and a
  failed delete inside it shows the file and its folders again; a
  rename racing a batch in flight writes to the new path only; a whole-batch `400` or `413`
  fails every item with `EIO` and an errors line; a key recorded by a batch item replays for a single `PUT`
  (server `it`) and the reverse; shutdown sends the queue; a kept error reaches only handles
  opened before the failure. Existing tests that count requests per operation change with it.
- **mount-e2e** (`docker/mount-e2e/tests/`): two mounts racing an exclusive create of a `*.lock`
  name (one gets `EEXIST`); `sync FILE` on a read-only handle; a save seen by the other mount
  after `sync`; request-count budgets in `bench.py` updated; `rm -r` of a tree and `rm f; echo x > f` on a real
  mount. pjdfstest runs; its baseline file
  changes only with a reason per line.
- **Benchmark:** `run.sh --smoke` after the harness change; the "before" run (decision 17);
  the "after" run in all three profiles, one at a time with `--profile`; `run.sh compare` for
  the cloud-like before/after table in the PR.

## Out of scope

- Creating symbolic links through the mount; npm keeps `--no-bin-links`.
- Large folders: folder delete in the background, folder move without loading every file, a
  cap per folder.
- Dropping a node foreign key (only as its own PR with the owner's approval, if numbers show
  its checks cost a real share of a scenario).
- More than one batch in flight; `fsyncdir`; folding `stat`'s queries into one.

## Left to the plan

The task split and order inside decision 25; how statement counts are taken; where the queue
lives in `MountCore` and how its tests drive time; the exact error codes of the request-shape
refusals (existing codes where one fits).
