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
  PR**: it ships with its numbers, each miss gets an issue, and the owner decides. The
  speed-fast run already misses five of these seven gates in unversioned folders, so the PR also
  reports each versioned step against the unversioned step of the same run (the cost of history
  itself).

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
2. **A version's key is the change that started it** (proxy, Q2). A merge never moves it. Op,
   actor, carrier and start time come from that `changes` row by a join. The path is copied
   onto the version (it never changes: a move makes a new version), so a point-in-time view
   scans only versions that still exist, not the whole change log under a folder (spec review).
3. **The window is copied onto each version** (`window_days`, with `policy_node_id`) when it is
   made (proxy, Q2). A policy change on an anchor updates the versions it made.
4. **One expiry rule:** a version goes once `expires_at` (the time its state ended plus its
   window) has passed (proxy, Q2; `expires_at` stored so the pass reads an index, spec review).
5. **Every new version becomes the file's newest owner**: `nodes.history_change_id` is set to
   it, whatever its kind (spec review).
6. **A save merges only into the newest version, when a save started it**, by the same actor in
   the same clock minute, and only while the file's folder is versioned now (proxy, Q3).
7. **Old content is addressed by path at a moment** (proxy, Q4): `?at=<change id | timestamp>`
   on `GET /v1/files`, `GET /v1/stat` and `GET /v1/list`. `at_change` goes. A version answers
   for a moment only while its state still held (proxy pre-review).
8. **Every file that becomes versioned gets a version at once** (proxy, Q5, and spec review): a
   policy change that turns history on for files (on, or `inherit`/removal of an `off` anchor
   under an `on` one) writes a baseline for them in the same transaction, capped by
   `limits.max_subtree_nodes`; moves in write a move version. A folder view or restore earlier
   than the history start is refused.
9. **A folder restore never replaces or deletes content that has no version** (proxy, Q6). It
   has no `overwrite`.
10. **Old content is shown only to callers who may read both the path now and the version's
    recorded carrier** (tech lead, spec review). Decision 10 of the scope says "by the path's
    current ACL"; checking the recorded carrier as well keeps today's rule (`visible_snapshot`)
    and never shows content that its own ACL hid when it was written. Listed under "Needs your
    call".
11. **Deletes wait a grace period** (proxy, Q7): the larger of 1 h and `limits.upload.presign_ttl_secs`.
12. **Purge removes the past, never the present version** (proxy, Q8).
13. **History size per versioned folder is on `GET /v1/anchors?path=`** (proxy, Q8). The two
    gauges are labelled by tenant only (team lead: per-folder labels give unbounded series).
14. **CLI** `history`, `show`, `diff`, `restore`, `anchor set --history`, `anchor ls`,
    `anchor purge` (proxy, Q9). `log`, `versions` and `cat --at` go.
15. **A seeded random test checks the invariant after every step** (team lead, proxy Q10); the
    checker is written with the first version code, the random driver once restore and purge
    exist.
16. **Words.** "Version" today means the version number in the ETag, and "read rule" means a
    live file's columns. From this work, a **version** is a stored state of a file in its
    history, and the counter is the **version number**. "Snapshot" goes. New glossary terms are
    written with the code that introduces them (owner, 2026-11-12): version, version number,
    history policy, history window, history start, point-in-time view, baseline, hand-over (and
    "borrow"), delete queue, pending upload.

## Design

### 1. The content invariant

Every stored content (an inline value or an S3 object) has exactly one owner at any moment: one
`nodes` row, or one `versions` row, or, for an object only, one `object_uploads` or
`object_deletes` row.

> **Invariant.** Every version inside its window resolves to content that exists, and no content
> is deleted while any version or the live file resolves to it.

A version **resolves** to: its own content; else the content the next version of the same node
(by start) resolves to; else, if it is its node's newest version and the node is live, the live
file's content. A delete version has no content and resolves to nothing. Because a version
reads only from newer versions and the live file, removing versions oldest first never breaks
the rest; the one exception (a moved file's versions can carry different windows, so a newer
version can expire first) is handled by the hand-over (section 6).

A second rule follows from decision 8: **every live file in a folder versioned now has a version
that is not ended**, and `nodes.history_change_id` names it.

Both are checked by one test function (see "Testing") after every step of every history test.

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
  - `history_change_id BIGINT`: the file's newest version, which borrows its content, or NULL.
    Not a foreign key.
  - replaces `snapshots BOOLEAN` with `history BOOLEAN` (anchor only; NULL inherit, true on,
    false off), `history_window_days INTEGER`, `history_since TIMESTAMPTZ` and `history_until TIMESTAMPTZ` (see
    4). The shape
    checks name `history` where they named `snapshots`, and add
    `CHECK (history IS NOT TRUE OR (history_window_days BETWEEN 1 AND 365 AND history_since IS NOT NULL))`.
- adds `purge` to the `changes.op` check;
- creates three tenant tables, hash-partitioned by `tenant_id` (32 partitions), with row-level
  security and grants like `idempotency_keys`:

```sql
CREATE TABLE versions (
    tenant_id       UUID NOT NULL,
    change_id       BIGINT NOT NULL,        -- the change that started it; stable
    node_id         UUID NOT NULL,          -- not a foreign key: versions outlive nodes
    path            TEXT COLLATE "C" NOT NULL,   -- the start change's path; never changes
    kind            TEXT NOT NULL CHECK (kind IN ('save', 'create', 'restore', 'move',
                                                  'delete', 'baseline')),
    content         BYTEA COMPRESSION lz4,  -- own inline bytes, text or binary
    object_key      TEXT,                   -- own object
    content_sha256  BYTEA,                  -- after merges; NULL on a delete version
    size_bytes      BIGINT,                 -- after merges; NULL on a delete version
    window_days     INTEGER NOT NULL CHECK (window_days BETWEEN 1 AND 365),
    policy_node_id  UUID NOT NULL,          -- the anchor whose policy made it
    updated_at      TIMESTAMPTZ NOT NULL,   -- its last merged save (a baseline: its start)
    superseded_by   BIGINT,                 -- the change that ended its state (its time: a join)
    expires_at      TIMESTAMPTZ,            -- that change's time + window_days
    PRIMARY KEY (tenant_id, change_id),
    CHECK (content IS NULL OR object_key IS NULL),
    CHECK (kind <> 'delete' OR (content IS NULL AND object_key IS NULL AND content_sha256 IS NULL)),
    CHECK ((superseded_by IS NULL) = (expires_at IS NULL))
) PARTITION BY HASH (tenant_id);
CREATE INDEX versions_node ON versions (tenant_id, node_id, change_id DESC);
CREATE INDEX versions_path ON versions (tenant_id, path, change_id DESC);
CREATE INDEX versions_policy ON versions (tenant_id, policy_node_id);
CREATE INDEX versions_expiry ON versions (tenant_id, expires_at) WHERE expires_at IS NOT NULL;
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

A version's op, actor, carrier and start time are those of its `changes` row (`change_id`);
`changes` is never pruned, so the join always finds it. `path` is copied from that row.

`object_key` of a new object stays `{prefix}/tenants/{tenant}/blobs/{uuid}`
(`BlobKey::for_new_blob`); `tenant_blob_prefix` and `list_older_than` go with the orphan sweep.
`BlobStore` gains `copy(from, to)` (one S3 CopyObject; `max_file_bytes` is 5 GiB, the
CopyObject limit) and `delete_many` (S3 DeleteObjects, up to 1,000 keys).

### 3. Content ownership without history

This part works in every folder, with history on or off.

- **Pending upload.** Before the first byte of a large body (or a server-side copy) goes to S3,
  an `object_uploads` row is inserted for the new key in its own short transaction, on a
  connection taken before any locked transaction of the request. From then until the request's
  write transaction ends, a task refreshes `heartbeat_at` every minute (`UPLOAD_HEARTBEAT`),
  including the wait for locks and the commit. The write transaction that stores the key runs
  `DELETE FROM object_uploads ... RETURNING`: no row returned means the worker already queued
  the key, and the write fails with `unavailable` (retry), so a live file never names a queued
  key. A refused or failed write moves the key from `object_uploads` to `object_deletes` in one
  small transaction (the multipart abort stays as today). The worker moves rows whose
  `heartbeat_at` is older than 15 minutes (`UPLOAD_STALE_AFTER`) to the queue. This replaces the
  orphan sweep; nothing lists the bucket. Cost: two more round trips per S3-sized upload only
  (in `npm ci`, 32 of 10,145 files).
- **Edit** today uploads a large result inside its locked transaction (`store/edit.rs`). It
  changes to the `commit_buffered_write` pattern: the locked transaction computes the result;
  if it is over the inline limit, it rolls back, the result is registered and uploaded with no
  transaction open, and it is committed with the version read first as an `If-Match`
  precondition (a lost race answers `version_conflict`, as a concurrent edit does today). So no
  edit holds a connection while it uploads, and every attempt's upload is registered.
- **Overwrite and delete.** Writing new content to a file, or deleting it, calls the hand-over
  (5) for its old content. With no borrowing version, inline content is simply overwritten or
  deleted with the row, and an old object gets an `object_deletes` row in the same transaction.
  A save with the live file's hash is no exception: its old object is queued (see 5). The write path reads `object_key` and `history_change_id` in the `FOR UPDATE`
  statement it already runs (`locked_version`), so an unversioned save of an inline file runs no
  extra statement, and a delete or overwrite of an S3 file runs one insert. In a batch, the
  deletes and updates add their queue rows in one insert.
- **Identical uploads** are no longer deduplicated: each upload is its own object, owned by the
  node that stores it. `claim_blob`, `blob_object_key`, `touch_snapshot_blob` and
  `delete_orphaned_upload` go.
- **Delete worker.** A new job `object_deletes` in `job_runs` (interval
  `jobs.object_delete_interval_secs`, default 60). Per tenant, in batches of 1,000: a short
  transaction claims due rows (`next_attempt_at <= now()`, `FOR UPDATE SKIP LOCKED`) by moving
  their `next_attempt_at` 5 minutes ahead (`DELETE_CLAIM_LEASE`) and commits; the objects are
  deleted with `delete_many`; a second transaction deletes the rows done. No transaction stays
  open across S3 calls. "Not found" counts as done, so a crash between the S3 delete and the row
  delete is harmless and the job is safe to run twice. A failed key increments `attempts` and
  moves `next_attempt_at` by exponential backoff (doubling from 1 min, capped at 1 h); the error
  is logged with the tenant and the attempt count and counted in
  `mindmount_object_delete_failures_total`. The same job moves stale pending uploads to the
  queue.
- **Grace.** A queued row's first `next_attempt_at` is `now()` plus the larger of 1 h
  (`OBJECT_DELETE_GRACE`) and `limits.upload.presign_ttl_secs`. A read that started, or a presigned URL
  handed out, before the drop works until it ends or expires.
- **Config.** `jobs.unreferenced_grace`, `jobs.orphan_grace` and
  `jobs.orphan_sweep_interval_secs` go; `jobs.object_delete_interval_secs` is new (it follows
  the existing per-job interval pattern); the heartbeat, the stale time, the lease and the grace
  are named constants. Tenant settings `snapshot_retention_days` and `snapshot_keep_last` go,
  with their operator defaults.
- `migrate --s3-lifecycle` keeps its abort-incomplete-multipart rule.

### 4. History policy

- `PUT /v1/anchors {path, history: "on" | "off" | null, window_days?}` (`fs:admin`) replaces
  `{path, snapshots}`. `window_days` is 1–365, default 30, allowed only with `"on"`. `null`
  inherits. Inherited from the nearest anchor that sets it; a subfolder can override. The root
  sets nothing by default.
- The resolver's `keeps_snapshots` becomes `history: Option<HistoryPolicy>`: the nearest anchor
  with a set policy, when it is on, with its node id, window and `history_since`; `None` when
  off or unset.
- **History start** (`history_since`). When an anchor is set to on and the path's effective
  policy was not on, `history_since = now()`. When it was already on through an ancestor (an
  override, say to change the window), the anchor copies the inherited `history_since`. Turning
  off keeps the value until the next start.
- **Files that become versioned** get a version in the same transaction as the policy change
  that makes them versioned: `PUT /v1/anchors` with on, and also `null` or `DELETE /v1/anchors`
  on an `off` anchor under an `on` one. The affected files are the files below the anchor
  whose effective policy goes from not on to on (nested anchors that set their own policy keep
  theirs). For each such file:
  - if `history_change_id` names an ended version and the node's newest `changes` row is that
    version's start, nothing happened to the file since: the version is **resumed** (its
    `superseded_by` and `expires_at` cleared, its window and policy set);
  - otherwise a **baseline** is inserted: keyed by the node's newest `changes` row (which
    carries its current path: any later move would have a newer row), with that row's path,
    kind `baseline` (never a merge target, like a create or a restore), borrowing the node's
    content, with the
    anchor's window. `nodes.history_change_id` is set to it. An ended version the pointer named
    before has no own content (no content change happened since, or the pointer would be NULL)
    and now reads from the baseline, which has the same content.
  One statement each for the resumes, the inserts and the pointer update. Over
  `limits.max_subtree_nodes` files the request is `too_large`, and the message says to turn
  history on per subfolder.
- **Changing the window** runs one `UPDATE versions SET window_days = $new, expires_at =
  <the superseding change's created_at> + $new days WHERE policy_node_id = $anchor` (an admin
  action; its size is the
  anchor's version count). Shrinking takes effect at the next expiry pass; growing keeps what is
  still there.
- **Turning off** means any change that moves a path's effective policy from on to not on: `off`,
  and also `null` (inherit) under a parent that is off or unset. One function compares the
  effective policy before and after each policy change and sets `history_since` (not on → on)
  and `history_until = now()` (on → not on) on the anchor that changed; `history_until` is
  cleared at the next start. A folder view after it is refused, since files changed while off
  have no versions. A folder whose governing anchor is not on now and has no `history_until`
  (for example, its anchor was removed) has no folder view at all; file reads and `history`
  still work. Turning off
  (or removing the anchor) changes no version: versions age out under their own
  window and stay readable meanwhile.
- Each change writes one `policy` audit row as today; its context records `history` and
  `window_days`.
- An anchor set to inherit keeps its `history_until` (and `history_since`) columns, so the
  folder-view refusal still finds them.
- `GET /v1/anchors?path=` (`fs:admin`, new): each anchor at or below `path` with its policy,
  window, `history_since`, and, for an anchor that made versions, its version count and
  own-content bytes in Postgres and in S3 (computed by query when asked). Paged with `cursor`
  and `limit` like `list`.

### 5. Versions on the write path

Every committed change of a file whose folder is versioned now (the resolver's `history` is set
for its path) makes a version, except as listed. All of it runs in the write's transaction,
under the path locks and the node row lock the write path already holds. A file in a folder not
versioned now never gets a new version.

**The hand-over** (`store/versions.rs`, one function, every caller uses it). Input: the node row
(locked, with its `object_key` and `history_change_id`), why its current content is leaving
(replaced, merged away, deleted) and the change that ends it. If `history_change_id` is NULL:
drop the content (an object goes to the queue). If it names a version: copy the node's inline
bytes into that version's `content`, or move `object_key` to it, set its `superseded_by` (the
ending change) and `expires_at` (now plus its window) unless already set, and set
`nodes.history_change_id = NULL`. Because it needs the ending change's id, a write that hands
over records its `changes` row before it changes the node's content (for an existing file the
node id, carrier, hash and size are all known up front); a batch records the change rows of the
items that hand over in a first statement, only when it has such items.
The hand-over checks that it updated one versions row; if none (the version is gone), the
content is dropped as with NULL. The same function hands content back when a version expires
(section 6).

**Every new version** (any kind) sets `superseded_by` (its own change) and
`expires_at` on the node's previous newest version if not set, and sets
`nodes.history_change_id` to itself (for a delete, the node row is gone). It takes `window_days`
and `policy_node_id` from the policy at its own path; a move-out version takes the source's
policy.

| Change | In a folder versioned now | Not versioned now, `history_change_id` set |
|---|---|---|
| save (`write`, `edit`, append) | merge (below), or hand over, then a new version that borrows the new content | hand over; no version |
| `create` | a new version that borrows | – |
| `restore` | a new version that borrows (never a merge target) | – |
| `delete` | hand over, then a delete version (kind `delete`; ended by its own change) | hand over |
| move within versioned folders | a move version, no own content; nothing handed over | – |
| move in (from a folder not versioned) | a move version that borrows | – |
| move out (to a folder not versioned) | a move version, no own content, ended by its own change; it stays the newest and borrows until the next content change hands over | – |
| move within unversioned folders | – | nothing; the ended version keeps its path then |
| `metadata`, `acl`, `link` | no version | no version |

A save whose hash equals the live file's makes no version and merges nothing. Its old content is
dropped, never handed over (an object goes to the queue): the borrowing version, if any, keeps
borrowing the new content, which is the same.

"Move in" and "move out" are decided per file by the policy at the source and at the
destination; for a folder move the destination policy is evaluated with the anchors that move
inside the subtree. A folder move records one version per moved file (scope decision 8), in one
statement, inside the existing `limits.max_subtree_nodes` cap.

**The merge.** A save merges when the node's `history_change_id` names a version that is not
ended, of kind `save` (a `write` or `edit` made under history; never a create, restore, move
or baseline), by the same actor, with
`date_trunc('minute', updated_at) = date_trunc('minute', now())` (database clock, transaction
start), and the folder is versioned now. A merge drops the node's old content (inline: gone;
object: queue row), then sets the version's `updated_at`, `content_sha256` and `size_bytes`. No
versions row is added. The `changes` row is written as today, so the audit log keeps every save
(who, when, size, hash); merged-away saves have no content to restore.

**Statements and their order.** For an existing file, a write that hands over or merges
records its `changes` row first (node id, carrier, hash and size are known up front), then runs
the hand-over or merge `UPDATE versions` while the node still holds its old content (so the old
bytes or key move, and `superseded_by` gets the change id), then updates the node. A versioned
single write thus adds one hand-over or merge `UPDATE versions`, one `INSERT versions` (with the previous version's supersede in the same
statement through a CTE), and one `UPDATE nodes SET history_change_id`. **Batch:** each
`/v1/batch` item follows the same rules as a single save or delete; the bulk path adds, only
when an item needs them, the change rows of the items that hand over or merge in a first
statement, one `UPDATE versions` for the hand-overs and merges (before the node writes), one `INSERT versions`, one `UPDATE nodes` for the pointers and one `INSERT` into
`object_deletes`. A batch in an unversioned folder whose files have no `history_change_id`
runs none of them.

### 6. Expiry

The `maintenance` job, per tenant, in batches of 1,000, removes versions with
`expires_at < now()` (database clock), oldest first. **Lock order**, the same as writers: it
first locks the node rows of the batch (`SELECT ... FROM nodes ... FOR UPDATE SKIP LOCKED`; a
skipped node's versions wait for the next pass), then the versions rows. For each removed
version:

- its own content: if the version before it (same node) still exists and has no own content,
  the content is handed to it (it reads from this one); otherwise an object goes to the queue
  and inline bytes go with the row;
- if `nodes.history_change_id` names it (a moved-out file whose window passed), the pointer
  moves to the version before it if that one has no own content, else NULL.

The pass also prunes idempotency keys, as today, and sets the gauges
`mindmount_history_versions{tenant}` and `mindmount_history_bytes{tenant}`.

This keeps every version from the window plus each file's version as of the window start
(scope decision 3): the version current at the window start ends inside the window.

### 7. Access

- New scopes: `fs:history` (the log and version lists: who, when, what, path, size, hash, no
  content) and `fs:versions` (old content: `?at=` reads, diffs, point-in-time listings), which
  implies `fs:history`. `fs:admin` implies both. `fs:read` alone shows no history. `Scopes`
  gains two flags. Open mode's default identity scope stays `fs:read fs:write` (history needs
  the scope header or no headers, which is root); the `token` command, the playground and the
  README examples name the new scopes where they show history.
- `GET /v1/changes` moves to `fs:history` and keeps its row visibility rule (recorded carrier
  and current carrier), its redaction of moves, and admin-only `acl`, `policy` and now `purge`
  rows.
- `GET /v1/versions` needs `fs:history`. On `GET /v1/files`, `GET /v1/stat` and `GET /v1/list`,
  a request with `at` needs `fs:versions`; without `at` it is unchanged.
- Restore needs `fs:versions` and `fs:write`; the policy, `GET /v1/anchors` and purge need
  `fs:admin`.
- **Path ACLs on top.** A version is shown when the caller can read the **current carrier of its
  path** (the carrier of the deepest existing node on the path's chain, as the resolver computes
  it; for a deleted file, the folder it was in), **and** the carrier recorded on its start
  change (decision 10). In `list?at=` and the version list, both are computed and filtered in
  the query against the caller's readable carriers, as `store/history.rs` binds
  `readable.sql_filter()` today, so a page never comes back short because of a filter after
  the query. A version list shows each version's path then; a version whose path the caller may
  not see is left out, as `/v1/versions` leaves out hidden snapshots today. A file restore also
  checks this read access on the source. Not found and forbidden both answer `not_found`. Token
  `paths` apply to every path a history answer shows, for admins too.
- A "history starts at <time> under <folder>" message names the folder only when the caller can
  read it, and is given only after the access check.

### 8. Reading the past

`at` is a change id or an RFC 3339 timestamp. A timestamp means "the last change whose
`created_at` is at or before it"; from there, change ids order everything. The rule everywhere
is **what was at this path at this moment**. A path reused by another file reads the file that
was there at `at`; `history <path>` follows the file now at `path` through its own past.

- **The version that answers for a moment** (one function; `files`, `stat`, `list` and restore
  call it). For a node and moment N (a change id), it is the node's newest version started at or
  before N, and only while its state still held at N: `superseded_by` is NULL or greater than
  N. An ended state (a delete, a move out of versioned folders, a save after the policy was
  turned off or after a move out) answers nothing: the path has no history at that moment.
  Never an older state shown as current.
- **A file at a moment.** Among versions whose `path` is the path and that started at or before
  N (`versions_path`), take each node's answering version; the answer is the one whose `path` is
  the path and that is not a delete version. None: `not_found` ("no history for <path> at that
  moment"). A file read needs no `history_since` check: versions from an earlier on-period stay
  readable (scope decision 7).
- `GET /v1/files/{path}?at=` serves that version's content (it resolves as in section 1), with
  `ETag "{node_id}:c{change_id}:{first 8 hex of content_sha256}"`, so a merge into the version
  changes its tag and a `Range` read with `If-Range` never joins two contents. `Range` and
  `redirect=presigned` work as for live files.
- `GET /v1/stat?path=&at=` answers the entry as it was: path, size, hash, the version's start
  change, its `updated_at`, actor and op.
- `GET /v1/list?path=&at=&cursor=&limit=` is the **point-in-time view** of a folder, one level:
  the files and implicit folders under `path` at that moment (from `versions_path` over the
  folder's range), each with its version's start change, size and hash. It is refused with
  "history starts at <time> under <folder>" if N is earlier than the `history_since` of the
  anchor that governs `path` now, or of any anchor below `path` whose history is on now, and
  with "history was off from <time>" if N is later than the `history_until` of the anchor that
  governs `path` (history is off there now), or if the governing anchor is not on now and has
  no `history_until`. So a view is never partial. Links
  and anchors are not shown (they have no versions).
- `GET /v1/versions?path=` (the file now at `path`) or `?node_id=` (a deleted file): one file's
  versions, newest first, following renames: start change, start time, `updated_at`, actor, op,
  path then, size, hash, and whether it has content. Paged as today.

### 9. Restore

`POST /v1/restore {path, at, to?, overwrite?, if_match? | if_unchanged_since?}`. A file or a
folder, by what was at `path` at `at`. A restore writes new versions; it never rewrites history,
so it can be undone. Read access to the source (section 7) and write access on every touched
path are checked up front.

**File.** The content of the file at `path` at `at` is written to `to` (default `path`), as a
`restore` change through the write path (so the version rules apply). Nothing there at `at`:
`not_found`. A deleted file restored to a free path comes back as itself: the node row is
inserted again with its old id, so its versions continue and `history` follows it through the
undelete. Its own ACL entries are not revived (they went with the row); it inherits its folder's
carrier. A restore to `to` while the source file is live is a copy and gets a new node, whose
`restore` change's context names its source. A taken path is a `conflict` unless `to` names another path or `overwrite` is set. `if_match`
makes it conditional on the live file at the destination. Content in S3 is copied to a new
object first (`BlobStore::copy`, registered as a pending upload), because the version keeps
its own; inline content is copied in the transaction. A restore with the live file's hash makes
no version.

**Folder.** One transaction, all or nothing, under an exclusive path lock on the folder and
shared locks on its ancestors (as a folder move). The restore compares the view at `at` with
the folder now:

- Inside folders versioned now: changed files are written back, deleted and moved-out files
  return, files that did not exist at `at` are deleted (delete versions, so recoverable). Every
  file there has a live version (section 1), so nothing without a version is deleted.
- In a folder not versioned now: a file returns only where the path is free; no file is deleted
  or overwritten.
- Anywhere: if a link, an anchor, a folder (nodes below the path), or, in a folder not versioned
  now, a file takes a path the view needs, the whole restore refuses as a `conflict` naming the
  paths (only those the caller may see), and suggests `restore <file> --at … --to <path>` or a
  restore per subfolder. There is no `overwrite`.
- Links and anchors are never touched. A view refused for "history starts at" refuses the
  restore.
- At most `limits.history.max_restore_files` (1,000) files written, returned and deleted; over
  it, `too_large` with a hint to restore subfolders.
- `if_unchanged_since: <change id>` refuses with `version_conflict` if any change under the
  folder has a larger id. Change ids are taken at insert, not at commit, so a change with a
  smaller id can still commit after the caller read N; the check is a guard against plain
  races, not a serial order (stated in the API docs).
- The answer lists the paths written, returned and deleted.

S3 content for a folder restore is copied before the transaction, each copy registered as a
pending upload, from the view computed in a read-only transaction. Under the locks the view and
the folder are computed again; if what needs copying differs, the transaction rolls back, the
copies are queued, and the answer is `version_conflict` ("the folder changed while restoring;
run it again"). Copies not used by the commit are queued. So no S3 call runs under the
locks.

### 10. Purge

`POST /v1/history/purge {path, before?, dry_run?}` (`fs:admin`). It removes the versions whose
`path` is at or below `path`, or whose node's current path is (so a file's own past follows it),
that started before `before` (a change id or a timestamp; default: all). It never removes the
version a live file's content is borrowed by (`nodes.history_change_id`): a purge removes the
past, never the present. It locks node rows before version rows, as expiry does. A path filter
can remove versions from the middle of a file's history (a file that moved through the folder),
so a removed version's own content goes through the same hand-back as expiry: to the nearest
earlier kept version of the node if that one has no own content and so resolved to it;
otherwise its object goes to the queue (from `DELETE ... RETURNING`, in the same transaction). Over
`limits.max_subtree_nodes` versions it refuses with `too_large`, and the message suggests a
subfolder or `before`. One `purge` audit row on `path` (admin-only), its context with the count
and the bytes; its `node_id` is the node at `path` if there is one, else the nearest anchor
above it, and its carrier is the path's current carrier. `dry_run: true` answers the count and bytes without removing anything.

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
- AGENTS.md crate table ("snapshots" → "history").
- Mount spec and mount README: remove any "snapshot" wording.
- Glossary: the terms of decision 16, each in the task that introduces its code; "Snapshot",
  "Sweep", "Retention" and the snapshot parts of "Admin", "Anchor", "Change", "Blob", "Read
  rule", "Restore", "Tenant settings" and "Upload rule" are rewritten or removed there.

## Error handling

- `too_large`: a policy change over `max_subtree_nodes` newly versioned files; a folder restore
  over its cap; a purge over `max_subtree_nodes` versions.
- `conflict`: a file restore onto a taken path without `to`/`overwrite`; a folder restore that
  needs a path a link, an anchor, a folder or an unversioned file takes (the message names the
  visible paths).
- `version_conflict` (412): `if_match` or `if_unchanged_since` fails; a folder changed under a
  folder restore between its copies and its commit.
- `not_found`: nothing at that path at that moment, or the caller may not see it.
- `invalid_request`: `at` is neither a change id nor a timestamp; `window_days` out of range or
  given without `"on"`; a folder view or folder restore at a moment before a history start
  under it (message "history starts at <time> under <folder>").
- `unavailable`: a write whose pending upload was already queued (retry).
- A failed object delete is retried with backoff and never surfaces to a client.

## Testing

All server tests are modules of `crates/mindmount-server/tests/it/`.

- **The invariant checker** (`tests/it/history/invariant.rs`), written with the first version
  code: every version in its window resolves (inline bytes, or an object that exists in
  RustFS); no `object_deletes` key and no deleted object is resolved by any version or live
  file; every key has exactly one owner row; every live file in a versioned folder has a
  version that is not ended and that `history_change_id` names; every read `?at=` that the
  test's model knows returns the model's bytes, and a moment the model marks as ended answers
  `not_found`. Every hand-written history test calls it after each step.
- **The random driver** (`tests/it/history/random.rs`), seeded with `rand`: sequences of save,
  same-minute save by the same and another actor, move in, out and within (versioned and
  unversioned), folder move, delete, file and folder restore, policy on, off, inherit, removal
  and window change (nested anchors included), expiry pass, purge, and delete-worker pass,
  against a model; the checker after every step. A fixed list of seeds runs on every
  `cargo test` (about one existing module's cost); `MINDMOUNT_HISTORY_SEEDS=<n>` runs more by
  hand. A failure prints the seed and its steps. Time moves by a test-only SQL helper that
  shifts stored timestamps back, run in the test crate as the container's owner role; nothing
  test-only goes into the server.
- **One or two hand-written tests per rule**, each covering its rule fully: the hand-over
  (replace, delete, move out then save, a version gone before the hand-over); every new version
  takes the pointer (save, rename, save: a read after the rename returns the content then); the
  merge (same actor and minute; another actor; next minute; into a create, a restore or a
  baseline from an earlier minute: never; after the policy is turned off: never); same-hash
  save; baseline at turn-on and its cap; newly versioned files from `inherit` or removal of an
  `off` anchor; history start of an override under an `on` ancestor; a moved-out file whose new
  folder is turned on (resumed, and with a change since: baseline); a read at a moment after a
  state ended (no history, never the older content); window change; expiry including the
  hand-back of a moved file with a shorter window, and a writer holding the node during the
  pass; the pending upload (heartbeat until commit; a row the worker queued before the commit
  makes the write fail); edit of a large text file; the delete worker (grace, lease, backoff,
  not found); scopes and both carrier checks on every history route; file and folder restore
  (conflicts, cap, `if_unchanged_since`, unversioned subfolder, a race that changes the copies);
  purge (keeps the present, `dry_run`, objects queued, a file that moved through the purged
  folder keeps its earlier content); batch items in versioned folders.
- `query_plans`: the expiry pass, the point-in-time file lookup, `list?at=` with its carrier
  filter, the version list and the delete worker's claim, on the large data set.
- CLI tests: the new commands' output and the `diff` exit codes; the purge confirmation.
- Unit tests: `at` parsing, the merge condition, the policy resolution, and the function that
  sets history start and history end (on, off, inherit under an off or unset parent, removal).
- Mount: no behaviour change; `cargo test --workspace` covers it, and no mount e2e run is
  needed unless mount code changes.

## Out of scope

- Search (`grep`, `glob`) over old versions; a trash for unversioned folders (note 4 defaults).
- A history view in the mount (a possible follow-up on the same API).
- `at` on `/v1/tree`, folder diffs.
- Large-file writes (initiative 14 builds on this storage).
- Any upgrade path for existing databases (clean break).

## Left to the plan

- The exact SQL of the point-in-time lookups, proven by `query_plans`.
- The test-only clock helper's SQL.
