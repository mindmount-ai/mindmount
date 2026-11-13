# File history and storage: design

**Status:** designed on 2026-11-13 by the tech lead with the owner proxy, from the scope the
owner agreed on 2026-11-12 (initiative note `docs/product/initiatives/4-file-history.md`,
decisions 1–13 and the defaults accepted with them). Stacked on the speed-fast branch
(`feat/speed-fast`, PR #48).

## Goal

Undo an agent's mistake, first; browse history like git, second. Only folders whose history
policy turns it on keep history; nothing else does, and nothing else gets slower.

At the same time, every stored content gets exactly one owner, and objects in S3 are deleted
only through a delete queue that the owner's transaction writes. No content is shared by hash,
and no sweep deletes by inference.

## Done when

- In a folder with history on, every committed change of a file (save, create, delete, move,
  restore) is a version, with the one-minute merge of decision 4. A file or a folder can be
  read, listed, compared and restored as it was at any moment inside its history window.
- `blobs`, `snapshots`, both sweeps and the tenant settings `snapshot_retention_days` and
  `snapshot_keep_last` are gone. Uploads that never commit and content that loses its last
  owner are deleted through the delete queue.
- The invariant (see "The content invariant") holds after every step of the randomized test.
- In the **cloud-like** benchmark profile, unversioned folders are not slower than the
  speed-fast numbers: compared step by step with the speed-fast run, a step more than 10%
  slower (or more than 1 s slower, for a step under 10 s) is a miss, and its requests per route
  are compared with that run's to tell noise from cause (the request counts should match).
  Versioned folders meet the same gates: within 5× local disk for
  `npm ci`, `npm install after the bump`, `npm install again`, `git clone` and `cold grep -r`;
  within 10× for `rm -rf node_modules` and `cp -r node_modules`. **A miss does not hold the
  PR**: it ships with its numbers, each miss gets an issue, and the owner decides.

## Context (feat/speed-fast, a39f3e2)

- **Content.** A file's content is in `nodes`: `content_text` or `content_bytes` (inline, up to
  `inline_max_bytes`, 256 KiB by default) or `blob_sha256`, which names a `blobs` row (SHA-256,
  random `object_key`). Files and snapshots share a blob by hash (`store/blob_rows.rs`
  `claim_blob`). An upload whose blob already exists deletes its own object after the commit
  (`write.rs` `delete_orphaned_upload`).
- **Sweeps** (`jobs.rs`). The unreferenced-blob sweep deletes `blobs` rows with no node or
  snapshot after a 1 h grace, then their objects. The orphan sweep lists the tenant's whole S3
  prefix every 6 h and deletes objects with no `blobs` row older than 24 h.
- **Snapshots.** An anchor's `nodes.snapshots` (NULL inherit, true, false) decides whether a
  write records a `snapshots` row (post-image, keyed by its change id). Moves and deletes record
  none. Retention is per tenant: keep 90 days and always the last 20 (`prune_snapshots`).
  Deletes are hard on `nodes`; snapshots outlive them.
- **Routes.** `GET /v1/changes`, `GET /v1/versions`, `POST /v1/restore` and `?at_change=` on
  `GET /v1/files` all need only `fs:read` (restore: `fs:write`). History rows are visible by
  their recorded carrier and the node's current carrier (`store/history.rs`).
- **Batch** puts carry only inline content (an item over the inline limit is `too_large`), so a
  batch never uploads to S3; its deletes can drop files whose content is in S3.
- **CLI.** `log`, `versions`, `restore <change_id>`, `cat --at <change_id>`, `anchor set
  --snapshots`.
- **Benchmark.** `docker/mount-bench/run.sh --profile cloud-like`. The speed-fast "before" is the
  run in `.worktrees/speed-fast/target/bench/20261113T082225Z/` (commit 49b62c2): `npm ci` 29×,
  `npm install after the bump` 46×, `npm install again` 42×, `rm -rf node_modules` 789×,
  `cp -r node_modules` 72×, `git clone` 2.4×, `cold grep -r` 1.0×.

## Decisions

Decisions 1–13 of the initiative note are the scope and are not repeated in full. The design
decisions below were answered by the owner proxy or set as defaults by the tech lead or the
team lead; the issue's decisions comment lists each with its implications and reversibility.

1. **The newest version borrows the file's content** (proxy, Q1). `nodes` keeps the live content
   and owns it. A version that has no content of its own has the same content as the version
   after it, or, if it is the newest, as the live file. When a file's content is replaced or the
   file is deleted, and a version borrows that content, the content is handed over to that
   version (inline bytes copied inside SQL, or the object key moved; never an S3 copy).
   Otherwise inline content is dropped and an object gets a delete-queue row. This is one rule
   in one function (the hand-over).
2. **A version's key is the change that started it** (proxy, Q2). A merge never moves it. Path,
   op, actor, carrier and start time come from that `changes` row by a join, not copied.
3. **The window is copied onto each version** (`window_days`, with `policy_node_id`) when it is
   made (proxy, Q2). A policy change on an anchor updates the versions it made.
4. **One expiry rule:** a version goes when `superseded_at < now() - window_days` (proxy, Q2).
5. **A save merges only into the newest version, when a save started it**, by the same actor in
   the same clock minute, and only while the file's folder is versioned now (proxy, Q3).
6. **Old content is addressed by path at a moment** (proxy, Q4): `?at=<change id | timestamp>`
   on `GET /v1/files`, `GET /v1/stat` and `GET /v1/list`. `at_change` goes.
7. **History on writes a baseline** (proxy, Q5): one borrowing version for each file below the
   anchor that has none, in the same transaction, capped by `limits.max_subtree_nodes`. A view
   or restore earlier than the anchor's `history_since` is refused. A file that already had an
   ended version (moved out, or its policy turned off) is resumed or gets a baseline too.
8. **A folder restore never replaces or deletes content that has no version** (proxy, Q6). It
   has no `overwrite`.
9. **Deletes wait a grace period** (proxy, Q7): the larger of 1 h and `blobs.presign_ttl_secs`.
10. **Purge removes the past, never the present version** (proxy, Q8).
11. **History size per versioned folder is on `GET /v1/anchors?path=`** (proxy, Q8). The two
    gauges are labelled by tenant only (team lead: per-folder labels give unbounded series).
12. **CLI** `history`, `show`, `diff`, `restore`, `anchor set --history`, `anchor ls`,
    `anchor purge` (proxy, Q9). `log`, `versions` and `cat --at` go.
13. **A seeded random test checks the invariant after every step** (team lead, proxy Q10); the
    checker is written with the first version code, the random driver once restore and purge
    exist.
14. **Words.** "Version" today means the version number in the ETag. From this work, a
    **version** is a stored state of a file in its history, and the counter is the **version
    number**. "Snapshot" goes. New glossary terms (version, version number, history policy,
    history window, point-in-time view, hand-over, delete queue, pending upload) are written
    with the code that introduces them (owner, 2026-11-12).

## Design

### 1. The content invariant

Every stored content (an inline value or an S3 object) has exactly one owner at any moment: one
`nodes` row, or one `versions` row, or, for an object only, one `object_uploads` or
`object_deletes` row.

> **Invariant.** Every version inside its window resolves to content that exists, and no content
> is deleted while any version or the live file resolves to it.

"Resolves" follows the read rule for versions: a version's own content, else the content of the
version after it (by start), else the live file's content if the version is its node's newest.
A delete version has no content. Because a version reads only from newer versions and the live
file, removing versions oldest first never breaks the rest; the one exception (a moved file's
versions can carry different windows, so a newer version can expire first) is handled by the
hand-over, see 5.

The invariant is checked by one test function (see "Testing") after every step of every history
test.

### 2. Schema (one new migration, `0008_file_history.sql`)

Clean break, no data migration (note 4 default; no live installs). The migration:

- drops `snapshots` and `blobs` (with `nodes_blob`, `snapshots_blob`, `blobs_object_key`) and
  `nodes.blob_sha256` with its foreign key;
- adds to `nodes`:
  - `object_key TEXT`: the file's own object in S3, for content over the inline limit. The
    storage checks of migration 0005 are recreated with `object_key` in place of `blob_sha256`
    (`nodes_file_has_content`, `nodes_file_text_is_alone`, `nodes_text_content_matches_size`,
    `nodes_link_has_no_content`, `nodes_dir_has_no_content`). A unique index
    `(tenant_id, object_key) WHERE object_key IS NOT NULL`.
  - `history_change_id BIGINT`: the version that borrows this file's content, or NULL. Not a
    foreign key.
  - replaces `snapshots BOOLEAN` with `history BOOLEAN` (anchor only; NULL inherit, true on,
    false off), `history_window_days INTEGER` (1–365, set with `history = true`) and
    `history_since TIMESTAMPTZ` (set each time history goes from off or inherit to on). The
    shape checks name `history` where they named `snapshots`, and add
    `CHECK (history IS NOT TRUE OR history_window_days BETWEEN 1 AND 365)`.
- adds `purge` to the `changes.op` check;
- creates three tenant tables, hash-partitioned by `tenant_id` (32 partitions), with row-level
  security and grants like `idempotency_keys`:

```sql
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; stable
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    content         BYTEA COMPRESSION lz4,  -- own inline bytes, text or binary
    object_key      TEXT,                   -- own object
    content_sha256  BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,                 -- after merges; NULL on a delete version
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),   -- its last merged save
    superseded_at   TIMESTAMPTZ,            -- when its state ended
    PRIMARY KEY (tenant_id, change_id),
    CHECK (content IS NULL OR object_key IS NULL)
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, superseded_at)
    WHERE superseded_at IS NOT NULL;
CREATE UNIQUE INDEX versions_object_key ON versions (tenant_id, object_key)
    WHERE object_key IS NOT NULL;

CREATE TABLE object_uploads (           -- pending uploads
    tenant_id     UUID NOT NULL,
    object_key    TEXT NOT NULL,
    started_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    heartbeat_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_uploads_stale ON object_uploads (tenant_id, heartbeat_at);

CREATE TABLE object_deletes (           -- the delete queue
    tenant_id        UUID NOT NULL,
    object_key       TEXT NOT NULL,
    queued_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
    attempts         INTEGER NOT NULL DEFAULT 0,
    next_attempt_at  TIMESTAMPTZ NOT NULL,   -- queued_at + grace, then moved by backoff
    PRIMARY KEY (tenant_id, object_key)
) PARTITION BY HASH (tenant_id);
CREATE INDEX object_deletes_due ON object_deletes (tenant_id, next_attempt_at);
```

A version's path, op, actor, carrier and start time are those of its `changes` row
(`change_id`). The `changes` table is never pruned, so the join always finds it.

`object_key` of a new object stays `{prefix}/tenants/{tenant}/blobs/{uuid}` (`BlobKey::for_new_blob`);
`tenant_blob_prefix` and `list_older_than` go with the orphan sweep.

### 3. Content ownership without history

This part works in every folder, with history on or off.

- **Pending upload.** Before the first byte of a large body goes to S3, `ingest` inserts an
  `object_uploads` row for the new key in its own short transaction. While the upload runs, it
  updates `heartbeat_at` every minute (`UPLOAD_HEARTBEAT`). The write transaction
  that stores the key in `nodes.object_key` deletes the row. A refused or failed write moves the
  key from `object_uploads` to `object_deletes` in one small transaction (the multipart abort
  stays as today). The worker moves rows whose `heartbeat_at` is older than
  15 minutes (`UPLOAD_STALE_AFTER`) to the queue. This replaces the orphan sweep;
  nothing lists the bucket. Cost: two more round trips per S3-sized upload only (in `npm ci`, 32
  of 10,145 files).
- **Overwrite and delete.** Writing new content to a file, or deleting it, calls the hand-over
  (5) for its old content. With no borrowing version, inline content is simply overwritten or
  deleted with the row, and an old object gets an `object_deletes` row in the same transaction.
  An unversioned save of an inline file runs no extra statement; a delete of an S3 file runs one
  insert. In a batch, the deletes and updates add their queue rows in one insert.
- **Identical uploads** are no longer deduplicated: each upload is its own object, owned by the
  node that stores it. `claim_blob`, `blob_object_key`, `touch_snapshot_blob` and
  `delete_orphaned_upload` go.
- **Delete worker.** A new job `object_deletes` in `job_runs` (interval
  `jobs.object_delete_interval_secs`, default 60). Per tenant, in batches of 1,000: claim due
  rows (`next_attempt_at <= now()`) with `FOR UPDATE SKIP LOCKED`, delete the objects, delete the
  rows. "Not found" counts as done, so a crash between the S3 delete and the row delete is
  harmless and the job is safe to run twice. A failed delete increments `attempts` and moves
  `next_attempt_at` by exponential backoff (doubling from 1 min, capped at 1 h); the error is
  logged with the tenant and the attempt count and counted in
  `mindmount_object_delete_failures_total`. It also moves stale pending uploads to the queue.
- **Grace.** A queued row's first `next_attempt_at` is `now()` plus the larger of 1 h
  (`OBJECT_DELETE_GRACE`) and `blobs.presign_ttl_secs`. A read
  that started, or a presigned URL handed out, before the drop works until it ends or expires.
- **Config.** `jobs.unreferenced_grace`, `jobs.orphan_grace` and
  `jobs.orphan_sweep_interval_secs` go; `jobs.object_delete_interval_secs` is new (it follows
  the existing per-job interval pattern); the heartbeat, the stale time and the grace are named
  constants. Tenant
  settings `snapshot_retention_days` and `snapshot_keep_last` go, with their operator defaults.
- `migrate --s3-lifecycle` keeps its abort-incomplete-multipart rule.

### 4. History policy

- `PUT /v1/anchors {path, history: "on" | "off" | null, window_days?}` (`fs:admin`) replaces
  `{path, snapshots}`. `window_days` is 1–365, default 30, allowed only with `"on"`. `null`
  inherits. Inherited from the nearest anchor that sets it; a subfolder can override. The root
  sets nothing by default.
- The resolver's `keeps_snapshots` becomes `history: Option<HistoryPolicy>`: the nearest anchor
  with a set policy, with its node id, window and `history_since`; `None` when off or unset.
- **Turning on** (from off or inherit): sets `history_since = now()`, then in the same
  transaction writes a **baseline**: one version for each file below the anchor that is under
  this policy (not under a nested anchor that sets `off`) and has no live version: its
  `history_change_id` is NULL or names an **ended** version (`superseded_at` set: the file was
  moved out of a versioned folder, or its policy was turned off, and its content has not changed
  since, or the pointer would be NULL).
  - If `history_change_id` names an ended version and the node's newest `changes` row is that
    version's start, nothing happened to the file since: the turn-on clears that version's
    `superseded_at` and sets its window and policy (it is **resumed**).
  - Otherwise a baseline is inserted, keyed by the node's newest `changes` row (which carries
    its current path: any later move would have a newer row). It borrows the node's content,
    takes the anchor's window, and `nodes.history_change_id` is set to it. An ended version the
    pointer named before keeps no content of its own and reads from the baseline, the version
    after it, which has the same content.
  One statement each for the resumes, the inserts and the pointer update. Over
  `limits.max_subtree_nodes` files the request is `too_large`, and the message says to turn
  history on per subfolder.
- **Changing the window** runs `UPDATE versions SET window_days = $new WHERE policy_node_id =
  $anchor`. Shrinking takes effect at the next expiry pass; growing keeps what is still there.
- **Turning off** (or removing the anchor) changes no version: versions age out under their own
  window and stay readable meanwhile. `history_since` stays on the anchor until the next turn-on.
- Each change writes one `policy` audit row as today; its context records `history` and
  `window_days`.
- `GET /v1/anchors?path=` (`fs:admin`, new): each anchor at or below `path` with its policy,
  window, `history_since`, and, for an anchor whose history is or was on, its version count and
  own-content bytes in Postgres and in S3 (computed by query when asked). Paged with `cursor`
  and `limit` like `list`.

### 5. Versions on the write path

Every committed change of a file whose folder is versioned now (the resolver's `history` is set
for its path) makes a version, except as listed. All of it runs in the write's transaction,
under the path locks and the node row lock the write path already holds. A file in a folder not
versioned now never gets a new version.

**The hand-over** (`store/versions.rs`, one function, every caller uses it). Input: the node row
(locked) and why its current content is leaving (replaced, merged away, deleted). If
`history_change_id` is NULL: drop the content (an object goes to the queue). If it names a
version: copy the node's inline bytes into that version's `content`, or move `object_key` to it,
set its `superseded_at = now()` unless already set, and set `nodes.history_change_id = NULL`.
The same function hands content back when a version expires or is purged (6, 9).

| Change | In a folder versioned now | Not versioned now, `history_change_id` set |
|---|---|---|
| save (`write`, `edit`, append) with a new hash | merge (below), or hand over, then a new version that borrows the new content | hand over; no version |
| save with the same hash as the live file | no version, no merge; node and audit as today | as today |
| `create` | a new version that borrows | – |
| `restore` | a new version that borrows (never a merge target) | – (see 8) |
| `delete` | hand over, then a delete version (no content, `superseded_at` = its start) | hand over |
| move within versioned folders | a move version, no content; nothing handed over | – |
| move in (from a folder not versioned) | a move version that borrows; `history_change_id` is set to it (an ended version it named reads from this one) | – |
| move out (to a folder not versioned) | a move version, no content, `superseded_at` = its start; `history_change_id` stays until the next content change | – |
| `metadata`, `acl`, `link` | no version | no version |

A new version sets `superseded_at = now()` on the node's previous newest version (if not set) and
takes `window_days` and `policy_node_id` from the policy at its path. "Move in" and "move out"
are decided per file by the policy at the source and at the destination. A folder move records
one version per moved file (decision 8), in one statement, inside the existing
`limits.max_subtree_nodes` cap.

**The merge.** A save merges when the node's `history_change_id` names a version whose starting
change has op `write` or `edit`, by the same actor, with
`date_trunc('minute', updated_at) = date_trunc('minute', now())` (database clock, transaction
start), and the folder is versioned now. A merge drops the node's old content (inline: gone;
object: queue row), then sets the version's `updated_at`, `content_sha256` and `size_bytes`. No
versions row is added. The `changes` row is written as today, so the audit log keeps every save
(who, when, size, hash); merged-away saves have no content to restore.

**Batch.** Each `/v1/batch` item follows the same rules as a single save or delete. The bulk path
adds at most three statements, only when an item needs them: one `UPDATE` of versions for the
hand-overs and merges, one `INSERT` of new versions, one `INSERT` into `object_deletes`. A batch
in an unversioned folder whose files have no `history_change_id` runs none of them.

**Read rule for a version.** Its `content` if set, else its object, else the next version's
content by the same rule, else the live node's content.

### 6. Expiry

The `maintenance` job, per tenant, in batches of 1,000 with `FOR UPDATE SKIP LOCKED`, removes
versions with `superseded_at < now() - make_interval(days => window_days)` (database clock),
oldest first. For each removed version:

- its own content: if the version before it (same node) still exists and has no own content,
  the content is handed to it (it reads from this one); otherwise an object goes to the queue
  and inline bytes go with the row;
- if `nodes.history_change_id` names it (a moved-out file whose window passed), it moves to the
  version before it if that one has no own content, else NULL.

The pass also prunes idempotency keys, as today, and sets the gauges
`mindmount_history_versions{tenant}` and `mindmount_history_bytes{tenant}`.

This keeps every version from the window plus each file's version as of the window start
(decision 3): the version current at the window start has `superseded_at` inside the window.

### 7. Access

- New scopes: `fs:history` (the log and version lists: who, when, what, path, size, hash, no
  content) and `fs:versions` (old content: `?at=` reads, diffs, point-in-time listings), which
  implies `fs:history`. `fs:admin` implies both. `fs:read` alone shows no history.
- `GET /v1/changes` moves to `fs:history` and keeps its row visibility rule (recorded carrier and
  current carrier) and its redaction of moves.
- `GET /v1/versions` needs `fs:history`. A request with `at` needs `fs:versions`; without `at`
  it is unchanged.
- Restore needs `fs:versions` and `fs:write`; the policy, `GET /v1/anchors` and purge need
  `fs:admin`.
- **Path ACLs on top, by the current ACL of the path** (decision 10): the carrier of the deepest
  existing node on the path's chain, as the resolver computes it; for a deleted file, the folder
  it was in. In `list?at=`, each entry is checked by its own path's current carrier, computed in
  the query (the deepest existing node on the entry's path) and filtered by the caller's
  readable carriers there, as `store/history.rs` binds `readable.sql_filter()` today, so a page
  never comes back short because of a filter after the query. Not found and forbidden both answer
  `not_found`, as today. Token `paths` apply to every path a history answer shows, for admins
  too.

### 8. Reading the past

`at` is a change id or an RFC 3339 timestamp. A timestamp means "the last change whose
`created_at` is at or before it"; from there, change ids order everything. The rule everywhere
is **what was at this path at this moment**. A path reused by another file reads the file that
was there at `at`; `history <path>` follows the file now at `path` through its own past.

- **Which version answers for a moment** (one function; `files`, `stat`, `list` and restore
  call it). For a node, the version that answers for moment T is its newest version started at
  or before T, and only while its state still held at T: its `superseded_at` is NULL or later
  than T (for a change id, that change's `created_at`). An ended state (a delete, a move out of
  versioned folders, a policy turned off and a save since) answers nothing: the path has no
  history at that moment. Never an older state shown as current.
- **A file at a moment.** Among nodes whose `changes` rows name `path` with `id <= at`
  (`changes_path` index), take each node's answering version; the answer is the one whose start
  change's path is `path` and is not a delete version. None: `not_found` ("no history for
  <path> at that moment"). A file read needs no `history_since` check: versions from an earlier
  on-period stay readable (decision 7).
- `GET /v1/files/{path}?at=` serves that version's content (read rule above), with
  `ETag "{node_id}:c{change_id}"` as today's snapshot tag. `Range` and `redirect=presigned` work
  as for live files.
- `GET /v1/stat?path=&at=` answers the entry as it was: path, size, hash, the version's start
  change, its `updated_at`, actor and op.
- `GET /v1/list?path=&at=&cursor=&limit=` is the **point-in-time view** of a folder, one level:
  the files and implicit folders under `path` at that moment, each with its version's start
  change, size and hash. It is refused with "history starts at <time> under <folder>" if `at`
  is earlier than the `history_since` of any anchor at or below `path` whose history is on now.
  Links and anchors are not shown (they have no versions).
- `GET /v1/versions?path=` (the file now at `path`) or `?node_id=` (a deleted file): one file's
  versions, newest first, following renames: start change, start time, `updated_at`, actor, op,
  path then, size, hash, and whether it has content (a delete version has none). Paged as today.

### 9. Restore

`POST /v1/restore {path, at, to?, overwrite?, if_match? | if_unchanged_since?}`. A file or a
folder, by what was at `path` at `at`. A restore writes new versions; it never rewrites history,
so it can be undone. Write access is checked up front on every touched path.

**File.** The content of the file at `path` at `at` is written to `to` (default `path`), as a
`restore` change through the write path (so the version rules apply). A deleted file returns to
its path. A taken path is a `conflict` unless `to` names another path or `overwrite` is set.
`if_match` makes it conditional on the live file at the destination. Content in S3 is copied to
a new object (server-side copy, registered as a pending upload first), because the version keeps
its own; inline content is copied in the transaction. A restore with the live file's hash makes
no version.

**Folder.** One transaction, all or nothing, under an exclusive path lock on the folder and
shared locks on its ancestors (as a folder move). The restore compares the view at `at` with
the folder now:

- Inside folders versioned now: changed files are written back, deleted and moved-out files
  return, files that did not exist at `at` are deleted (delete versions, so recoverable).
- In a folder not versioned now: a file returns only where the path is free; no file is
  deleted or overwritten. If a file, a link or an anchor now takes a path the view needs, the
  whole restore refuses as a `conflict` naming the paths, and suggests
  `restore <file> --at … --to <path>` or a restore per subfolder. There is no `overwrite`.
- Links and anchors are never touched. A view refused for "history starts at" refuses the
  restore.
- At most `limits.history.max_restore_files` (1,000) files written, returned and deleted; over
  it, `too_large` with a hint to restore subfolders.
- `if_unchanged_since: <change id>` refuses with `version_conflict` if any change under the
  folder is newer than that id.
- The answer lists the paths written, returned and deleted.

Content in S3 for a folder restore is copied before the transaction (each copy registered as a
pending upload), so no S3 call runs under the locks.

### 10. Purge

`POST /v1/history/purge {path, before?, dry_run?}` (`fs:admin`). It removes every version of
every file whose current path is at or below `path`, or whose last path was there if the file is
deleted, that started before `before` (a change id or a timestamp; default: all). It never
removes a version that a live file's content is borrowed by (`nodes.history_change_id`): a purge
removes the past, never the present. Removed versions' own objects go to the queue in the same
transaction. Over `limits.max_subtree_nodes` versions it refuses with `too_large`. One `purge`
audit row on `path`, its context with the count and the bytes. `dry_run: true` answers the count
and bytes without removing anything.

### 11. Client and CLI

`mindmount-client` gets `at` on `get_file`, `stat` and `list`, the new versions, restore,
anchors and purge calls. CLI (`<rev>` is a change id or an RFC 3339 timestamp):

| Command | Route | Notes |
|---|---|---|
| `history [-r] [-n N] <path>` | `GET /v1/versions`, or `GET /v1/changes` for a folder or `-r` | A file's versions following renames; a folder's change log. |
| `show <path> --at <rev>` | `GET /v1/files?at=` or `GET /v1/list?at=` | A file's content to stdout; a folder's listing in `ls` columns. |
| `diff <path> --at <rev> [--to <rev>]` | two reads | Unified line diff for text, "binary files differ" otherwise; exit 0 same, 1 differ, 2 error. Uses the `similar` crate. |
| `restore <path> --at <rev> [--to <path>] [--overwrite] [--if-match <etag> \| --if-unchanged-since <change>]` | `POST /v1/restore` | Prints what was written, returned and deleted. `--overwrite` is for a file only. |
| `anchor set <path> --history on\|off\|inherit [--window-days N]` | `PUT /v1/anchors` | `--snapshots` goes. |
| `anchor ls <path>` | `GET /v1/anchors` | Policy, window, start, versions, bytes. |
| `anchor purge <path> [--before <rev>] [--yes]` | `POST /v1/history/purge` | Shows the `dry_run` count and asks `y/N`; `--yes` skips; a non-terminal stdin without `--yes` refuses. |

`log`, `versions` and `cat --at` go.

### 12. Benchmark harness

`docker/mount-bench/run.sh --versioned` (new, small, early task): before the suite, the runner
turns history on (30 days) at the folder the suite works in, and the header records it. It
combines with `--profile`. The speed check is one `run.sh --profile cloud-like` (unversioned) and
one `run.sh --profile cloud-like --versioned`, each under a hard timeout, at the end of the
work. The unversioned "before" is the speed-fast run above; it is not rerun. No remote-mount run.

### 13. Docs

- Server spec (`docs/specs/2026-10-23-mindmount-server-design.md`): data model (`versions`,
  `object_uploads`, `object_deletes`, `nodes` columns; `blobs` and `snapshots` gone), "Blob
  lifecycle" rewritten as "Content ownership", "History access", the API tables, "Background
  jobs", invariants 5 and 7.
- README: history, the CLI commands, the scopes, the config keys.
- CLI spec command tables.
- Mount spec and mount README: remove any "snapshot" wording.
- Glossary: the terms of decision 14, each in the task that introduces its code; "Snapshot",
  "Sweep", "Retention" and the snapshot parts of "Admin", "Anchor", "Change", "Blob", "Restore",
  "Tenant settings" and "Upload rule" are rewritten or removed there.

## Error handling

- `too_large`: turn-on over `max_subtree_nodes` files; a folder restore over its cap; a purge
  over `max_subtree_nodes` versions.
- `conflict`: a file restore onto a taken path without `to`/`overwrite`; a folder restore that
  would replace an unversioned file, link or anchor (the message names the paths).
- `version_conflict` (412): `if_match` or `if_unchanged_since` fails.
- `not_found`: nothing at that path at that moment, or the caller may not see it.
- `invalid_request`: `at` is neither a change id nor a timestamp; `window_days` out of range or
  given without `"on"`; a folder view or folder restore at a moment before a `history_since`
  under it (message "history starts at <time> under <folder>").
- A failed object delete is retried with backoff and never surfaces to a client.

## Testing

All server tests are modules of `crates/mindmount-server/tests/it/`.

- **The invariant checker** (`tests/it/history/invariant.rs`), written with the first version
  code: for every version in its window, its content resolves (inline bytes, or an object that
  exists in RustFS); no `object_deletes` key and no deleted object is resolved by any version
  or live file; every key has exactly one owner row; every read `?at=` that the test's model
  knows returns the model's bytes. Every hand-written history test calls it after each step.
- **The random driver** (`tests/it/history/random.rs`), seeded with `rand`: sequences of save,
  same-minute save by the same and another actor, move in, out and within (versioned and
  unversioned), folder move, delete,
  file and folder restore, policy on, off and window change, expiry pass, purge, and delete-worker
  pass, against a model; the checker after every step. A fixed list of seeds runs on every
  `cargo test` (about one existing module's cost); `MINDMOUNT_HISTORY_SEEDS=<n>` runs more by
  hand. A failure prints the seed and its steps. Time moves by a test-only SQL helper that
  shifts stored timestamps back, run in the test crate as the container's owner role; nothing
  test-only goes into the server.
- **One or two hand-written tests per rule**, each covering its rule fully: the hand-over
  (replace, delete, move out then save); the merge (same actor and minute; another actor; next
  minute; into a create or restore: never; after the policy is turned off: never); identical
  content; baseline at turn-on and its cap; a moved-out file whose new folder is turned on
  (resumed, and with a change since: baseline); a read at a moment after a state ended (no
  history, never the older content); window change; expiry including the hand-back of a
  moved file with a shorter window; pending upload heartbeat and stale upload; the delete
  worker (grace, backoff, not found); scopes and path ACLs on every history route; file and
  folder restore (conflicts, cap, `if_unchanged_since`, unversioned subfolder); purge (keeps the
  present, `dry_run`); batch items in versioned folders.
- `query_plans`: the expiry pass, the point-in-time file lookup, `list?at=`, the version list
  and the delete worker's claim, on the large data set.
- CLI tests: the new commands' output and the `diff` exit codes; the purge confirmation.
- Unit tests: `at` parsing, the merge condition, the policy resolution.
- Mount: no behaviour change; `cargo test --workspace` covers it, and no mount e2e run is
  needed unless mount code changes.

## Out of scope

- Search (`grep`, `glob`) over old versions; a trash for unversioned folders (note 4 defaults).
- A history view in the mount (a possible follow-up on the same API).
- `at` on `/v1/tree`, folder diffs.
- Large-file writes (initiative 14 builds on this storage).
- Any upgrade path for existing databases (clean break).

## Left to the plan

- The exact SQL of the point-in-time lookups and their indexes, proven by `query_plans`.
- How the bulk path shapes its three history statements.
- The test-only clock helper's SQL.
